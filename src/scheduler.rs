// SPDX-License-Identifier: AGPL-3.0-only
//! Per-peer outbound scheduling: priority, latest-value coalescing, rate
//! limits and a byte budget.
//!
//! Each peer has a reliable queue and a latest-value table. On every flush:
//!
//! 1. Every unexpired reliable frame is taken, whatever the budget. It still
//!    spends the budget, so telemetry gives way to it.
//! 2. Latest-class frames whose rate interval has passed are taken while
//!    budget remains, the one waiting longest first. A frame that arrives
//!    before the previous value of the same key was sent replaces it.
//! 3. A latest-class value older than `max_age` is discarded unsent.
//!    At most [`MAX_LATEST_KEYS`] values wait per peer, and frames with
//!    message ids outside the dialect (never CRC-checked; line noise parses
//!    as those) start new keys only while fewer than [`MAX_UNCHECKED_KEYS`]
//!    wait, and go after checked ones when the budget is shared out.
//! 4. A signed latest-class value that a newer frame from the same sender has
//!    overtaken (the newer one is going now, this one still waits for its
//!    rate interval or for budget) is not sent later, because a signing
//!    receiver would reject it as older than the frame it already accepted.
//!    A HEARTBEAT goes along just ahead of the newer frame, budget or not,
//!    once half its interval has passed, so the link stays alive during long
//!    transfers; anything else is dropped and the next value replaces it.
//!    Unsigned frames have no such constraint and keep waiting.
//! 5. What was taken leaves in arrival order, one batch per run of frames
//!    of the same class.

use std::collections::{HashMap, VecDeque};

/// Sender (system id, component id) from the header of a MAVLink frame.
fn sender_of(bytes: &[u8]) -> Option<(u8, u8)> {
    match bytes.first()? {
        0xFD if bytes.len() > 6 => Some((bytes[5], bytes[6])),
        0xFE if bytes.len() > 4 => Some((bytes[3], bytes[4])),
        _ => None,
    }
}

/// Whether a frame carries a MAVLink 2 signature.
fn is_signed(bytes: &[u8]) -> bool {
    bytes.len() > 2 && bytes[0] == 0xFD && bytes[2] & 0x01 != 0
}
use std::time::{Duration, Instant};

use crate::policy::{LatestKey, Policy};
use crate::wire::Kind;

/// Estimated bytes the SDK adds to each message (envelope, MLS, framing),
/// charged against the budget so small batches are not undercounted.
pub const MESSAGE_OVERHEAD: u64 = 160;

/// Limits for one peer.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Budget in bytes per second.
    pub bytes_per_sec: u64,
    /// Largest batch, in frame bytes.
    pub max_batch_bytes: usize,
    /// Reliable frames held before the oldest are dropped.
    pub reliable_cap: usize,
    /// Oldest latest-class value still worth sending.
    pub max_age: Duration,
}

/// One batch ready for the SDK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    /// Reliable or latest.
    pub kind: Kind,
    /// Whole frames.
    pub frames: Vec<Vec<u8>>,
    /// Whether any frame is a command-family message.
    pub critical: bool,
    /// Time the oldest reliable frame spent in the outbound queue.
    pub reliable_age: Duration,
}

/// Counters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct QueueStats {
    /// Reliable frames queued.
    pub reliable_in: u64,
    /// Reliable frames dropped because the queue was full.
    pub reliable_overflow: u64,
    /// Reliable frames that expired before reaching the SDK.
    pub reliable_expired: u64,
    /// Latest-class frames offered.
    pub latest_in: u64,
    /// Latest-class frames replaced by a newer value before sending.
    pub coalesced: u64,
    /// Latest-class frames discarded for age.
    pub expired: u64,
    /// Latest-class frames dropped because a reliable frame from the same
    /// sender overtook them.
    pub overtaken: u64,
    /// Frames handed to the SDK.
    pub frames_out: u64,
    /// Bytes of frames handed to the SDK.
    pub bytes_out: u64,
    /// Latest-class frames refused because the table was full.
    pub keys_refused: u64,
    /// Flushes that held telemetry back because the peer stream was
    /// backlogged (see [`backlog_hold_bytes`]).
    pub backlogged: u64,
}

/// While more than this many bytes are on their way to a peer and not yet
/// acknowledged (`crate::mesh::streams::Streams::backlog`), latest-class
/// telemetry stays here, where a newer value still replaces an older one,
/// and only reliable frames (commands, acknowledgements, the mission,
/// parameters, STATUSTEXT) are handed on. On a link slower than the budget
/// this keeps the queue in front of a command short, and the telemetry that
/// does go is the newest.
///
/// About one second of the budget, at least [`MIN_BACKLOG_HOLD_BYTES`]: a
/// link that carries the budget never has that much unacknowledged unless
/// its round trip is over a second or so.
pub fn backlog_hold_bytes(max_bytes_per_sec: u64) -> usize {
    usize::try_from(max_bytes_per_sec)
        .unwrap_or(usize::MAX)
        .clamp(MIN_BACKLOG_HOLD_BYTES, 1 << 20)
}

/// Smallest [`backlog_hold_bytes`].
pub const MIN_BACKLOG_HOLD_BYTES: usize = 4096;

/// While a stream stays backlogged, the newest telemetry still leaves once
/// per [`TRICKLE`], at most [`TRICKLE_BYTES`] of it (longest-waiting keys
/// first), so the ground station keeps a current picture: on a lossy link
/// the backlog may never clear.
pub const TRICKLE: Duration = Duration::from_secs(1);

/// See [`TRICKLE`]: a HEARTBEAT, ATTITUDE, GPS_RAW_INT,
/// GLOBAL_POSITION_INT and SYS_STATUS fit.
pub const TRICKLE_BYTES: usize = 320;

/// Most latest-class values waiting per peer.
pub const MAX_LATEST_KEYS: usize = 4096;

/// A frame with a message id outside the dialect (unchecked, and what line
/// noise parses as) starts a new key only while fewer than this many values
/// wait, so noise never fills the table.
pub const MAX_UNCHECKED_KEYS: usize = 512;

/// Whether a message id is outside the bundled dialect, so its frames were
/// never CRC-checked.
fn unchecked(msgid: u32) -> bool {
    crate::frame::crc_extra(msgid).is_none()
}

struct Pending {
    bytes: Vec<u8>,
    at: Instant,
    seq: u64,
}

/// Outbound state for one peer.
pub struct PeerQueue {
    limits: Limits,
    reliable: VecDeque<(Pending, bool)>,
    seq: u64,
    latest: HashMap<LatestKey, Pending>,
    last_sent: HashMap<LatestKey, Instant>,
    tokens: f64,
    refilled: Instant,
    /// When telemetry last left while the stream was backlogged.
    trickled: Option<Instant>,
    /// Counters.
    pub stats: QueueStats,
}

impl PeerQueue {
    /// An empty queue with a full budget.
    pub fn new(limits: Limits, now: Instant) -> Self {
        Self {
            limits,
            reliable: VecDeque::new(),
            seq: 0,
            latest: HashMap::new(),
            last_sent: HashMap::new(),
            tokens: limits.bytes_per_sec as f64,
            refilled: now,
            trickled: None,
            stats: QueueStats::default(),
        }
    }

    /// Queues a reliable frame.
    pub fn push_reliable(&mut self, bytes: Vec<u8>, critical: bool) {
        self.push_reliable_at(bytes, critical, Instant::now());
    }

    pub(crate) fn push_reliable_at(&mut self, bytes: Vec<u8>, critical: bool, at: Instant) {
        self.stats.reliable_in += 1;
        if self.reliable.len() >= self.limits.reliable_cap {
            self.reliable.pop_front();
            self.stats.reliable_overflow += 1;
        }
        self.seq += 1;
        self.reliable.push_back((
            Pending {
                seq: self.seq,
                at,
                bytes,
            },
            critical,
        ));
    }

    /// Offers a latest-class frame, replacing any unsent value for its key.
    pub fn push_latest(&mut self, key: LatestKey, bytes: Vec<u8>, now: Instant) {
        self.stats.latest_in += 1;
        if !self.latest.contains_key(&key) {
            let cap = if unchecked(key.msgid) {
                MAX_UNCHECKED_KEYS
            } else {
                MAX_LATEST_KEYS
            };
            if self.latest.len() >= cap {
                self.stats.keys_refused += 1;
                return;
            }
        }
        self.seq += 1;
        let seq = self.seq;
        if self
            .latest
            .insert(
                key,
                Pending {
                    bytes,
                    at: now,
                    seq,
                },
            )
            .is_some()
        {
            self.stats.coalesced += 1;
        }
    }

    /// Reliable frames waiting.
    pub fn reliable_len(&self) -> usize {
        self.reliable.len()
    }

    /// Latest-class values waiting.
    pub fn latest_len(&self) -> usize {
        self.latest.len()
    }

    /// Current budget in bytes (may be negative after reliable traffic).
    pub fn tokens(&self) -> f64 {
        self.tokens
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.refilled).as_secs_f64();
        self.refilled = now;
        let cap = self.limits.bytes_per_sec as f64;
        self.tokens = (self.tokens + dt * cap).min(cap);
    }

    fn charge(&mut self, frame_bytes: usize, messages: u64) {
        // base64 grows the frames by a third before the SDK sees them.
        let cost = (frame_bytes as u64 * 4).div_ceil(3) + messages * MESSAGE_OVERHEAD;
        let floor = -(self.limits.bytes_per_sec as f64);
        self.tokens = (self.tokens - cost as f64).max(floor);
    }

    /// Takes everything due now.
    ///
    /// Reliable frames are always taken; latest-class frames are taken while
    /// budget remains. The frames taken are then sent in the order they
    /// arrived, cut into batches wherever the class changes, so frames from
    /// one sender leave in their original order. MAVLink 2 signing needs
    /// that: a receiver discards a signed frame whose timestamp is not newer
    /// than the last one it accepted from the same sender.
    pub fn poll(&mut self, now: Instant, policy: &Policy) -> Vec<Batch> {
        self.poll_paced(now, policy, true)
    }

    /// [`poll`](Self::poll), but with `latest_allowed` false only reliable
    /// frames are taken (and a heartbeat overtaken by them, as usual), plus
    /// at most [`TRICKLE_BYTES`] of the newest telemetry once per
    /// [`TRICKLE`]: latest-class values keep waiting, and keep being
    /// replaced by newer ones. The budget does not build up meanwhile, so
    /// telemetry does not leave in a burst once the stream has room again.
    pub fn poll_paced(
        &mut self,
        now: Instant,
        policy: &Policy,
        latest_allowed: bool,
    ) -> Vec<Batch> {
        self.poll_with_ttl(now, policy, latest_allowed, Duration::MAX)
    }

    pub(crate) fn poll_with_ttl(
        &mut self,
        now: Instant,
        policy: &Policy,
        latest_allowed: bool,
        reliable_ttl: Duration,
    ) -> Vec<Batch> {
        self.refill(now);
        if !latest_allowed && !self.latest.is_empty() {
            self.stats.backlogged += 1;
            self.tokens = self.tokens.min(0.0);
        }

        let mut taken: Vec<(Pending, Kind, bool)> = Vec::new();
        let mut reliable_bytes = 0usize;
        while let Some((frame, critical)) = self.reliable.pop_front() {
            if now.saturating_duration_since(frame.at) >= reliable_ttl {
                self.stats.reliable_expired += 1;
                continue;
            }
            reliable_bytes += frame.bytes.len() + 2;
            taken.push((frame, Kind::Reliable, critical));
        }
        if reliable_bytes > 0 {
            let messages = reliable_bytes.div_ceil(self.limits.max_batch_bytes) as u64;
            self.charge(reliable_bytes, messages);
        }

        // Age out values nobody will want.
        let max_age = self.limits.max_age;
        let before = self.latest.len();
        self.latest
            .retain(|_, p| now.saturating_duration_since(p.at) <= max_age);
        self.stats.expired += (before - self.latest.len()) as u64;

        let trickle = !latest_allowed
            && self
                .trickled
                .is_none_or(|t| now.saturating_duration_since(t) >= TRICKLE);
        let select = if latest_allowed {
            self.tokens > 0.0
        } else {
            trickle
        };
        if select && !self.latest.is_empty() {
            // Due keys: checked message ids before unchecked ones (which is
            // what noise parses as), then the one waiting longest first.
            // `None` (never sent) sorts before every time.
            let mut due: Vec<(bool, Option<Instant>, LatestKey)> = self
                .latest
                .keys()
                .filter_map(|k| {
                    let interval = Duration::from_millis(policy.interval_ms(k.msgid)?);
                    match self.last_sent.get(k) {
                        Some(t) if now.saturating_duration_since(*t) < interval => None,
                        last => Some((unchecked(k.msgid), last.copied(), k.clone())),
                    }
                })
                .collect();
            due.sort();

            let mut size = 0usize;
            let mut budget = if latest_allowed {
                self.tokens - MESSAGE_OVERHEAD as f64
            } else {
                TRICKLE_BYTES as f64
            };
            for (_, _, key) in due {
                let len = self.latest[&key].bytes.len() + 2;
                let cost = (len as f64) * 4.0 / 3.0;
                if cost > budget {
                    if budget <= 0.0 {
                        break;
                    }
                    continue;
                }
                let p = self.latest.remove(&key).expect("due key exists");
                budget -= cost;
                size += len;
                taken.push((p, Kind::Latest, false));
                self.last_sent.insert(key, now);
            }
            if size > 0 {
                let messages = size.div_ceil(self.limits.max_batch_bytes) as u64;
                self.charge(size, messages);
                if !latest_allowed {
                    self.trickled = Some(now);
                }
            }
        }
        // Signed values overtaken by a newer frame from the same sender.
        let mut newest: HashMap<(u8, u8), u64> = HashMap::new();
        for (frame, _, _) in &taken {
            if let Some(s) = sender_of(&frame.bytes) {
                let e = newest.entry(s).or_insert(frame.seq);
                *e = (*e).max(frame.seq);
            }
        }
        if !newest.is_empty() && !self.latest.is_empty() {
            let overtaken: Vec<LatestKey> = self
                .latest
                .iter()
                .filter(|(k, p)| {
                    is_signed(&p.bytes)
                        && newest.get(&(k.sysid, k.compid)).is_some_and(|&s| p.seq < s)
                })
                .map(|(k, _)| k.clone())
                .collect();
            let mut size = 0usize;
            for key in overtaken {
                let p = self.latest.remove(&key).expect("overtaken key exists");
                // A heartbeat goes along if at least half its interval has
                // passed, so the link never looks lost for want of one.
                let heartbeat_due = key.msgid == 0
                    && policy.interval_ms(0).is_some_and(|ms| {
                        self.last_sent.get(&key).is_none_or(|t| {
                            now.saturating_duration_since(*t) >= Duration::from_millis(ms / 2)
                        })
                    });
                if heartbeat_due {
                    size += p.bytes.len() + 2;
                    taken.push((p, Kind::Latest, false));
                    self.last_sent.insert(key, now);
                } else {
                    self.stats.overtaken += 1;
                }
            }
            if size > 0 {
                self.charge(size, 0);
            }
        }

        // A key's last-sent time only matters for one interval; forget old ones.
        if self.last_sent.len() > 4096 {
            self.last_sent
                .retain(|_, t| now.saturating_duration_since(*t) < Duration::from_secs(60));
        }

        taken.sort_by_key(|(frame, _, _)| frame.seq);
        let mut out: Vec<Batch> = Vec::new();
        let mut size = 0usize;
        for (frame, kind, critical) in taken {
            let bytes = frame.bytes;
            let reliable_age = if kind == Kind::Reliable {
                now.saturating_duration_since(frame.at)
            } else {
                Duration::ZERO
            };
            let len = bytes.len() + 2;
            self.stats.frames_out += 1;
            self.stats.bytes_out += len as u64;
            match out.last_mut() {
                // One SDK expiry per batch. Cap the time a fresh frame can
                // lose by sharing a batch with an older one at one default flush.
                Some(b)
                    if b.kind == kind
                        && size + len <= self.limits.max_batch_bytes
                        && b.reliable_age.abs_diff(reliable_age) <= Duration::from_millis(50) =>
                {
                    b.reliable_age = b.reliable_age.max(reliable_age);
                    b.frames.push(bytes);
                    b.critical |= critical;
                    size += len;
                }
                _ => {
                    out.push(Batch {
                        kind,
                        frames: vec![bytes],
                        critical,
                        reliable_age,
                    });
                    size = len;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(bps: u64) -> Limits {
        Limits {
            bytes_per_sec: bps,
            max_batch_bytes: 2048,
            reliable_cap: 4,
            max_age: Duration::from_secs(3),
        }
    }

    fn key(msgid: u32) -> LatestKey {
        LatestKey {
            sysid: 1,
            compid: 1,
            msgid,
            instance: 0,
        }
    }

    fn policy() -> Policy {
        Policy::new(2.0, 1.0, true)
    }

    #[test]
    fn the_backlog_hold_is_about_a_second_of_the_budget() {
        assert_eq!(backlog_hold_bytes(16_000), 16_000);
        assert_eq!(backlog_hold_bytes(1_000), MIN_BACKLOG_HOLD_BYTES);
        assert_eq!(backlog_hold_bytes(u64::MAX), 1 << 20);
    }

    #[test]
    fn a_stream_that_stays_backlogged_still_gets_the_newest_telemetry_now_and_then() {
        // Found in CI: on a 20 % loss link the stream stayed backlogged, so
        // no telemetry left at all and the ground station never saw a GPS
        // fix. Ten seconds of a backlogged stream, five keys updated every
        // flush.
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(10_000), t0);
        let step = Duration::from_millis(50);
        let mut now = t0;
        let ids = [0u32, 1, 24, 30, 33];
        let mut sent: HashMap<u32, usize> = HashMap::new();
        let (mut batches, mut bytes) = (0usize, 0usize);
        for i in 0..200u32 {
            now += step;
            for id in ids {
                q.push_latest(key(id), vec![id as u8, i as u8], now);
            }
            for b in q.poll_paced(now, &policy(), false) {
                if b.kind != Kind::Latest {
                    continue;
                }
                batches += 1;
                for f in &b.frames {
                    bytes += f.len();
                    assert_eq!(f[1], i as u8, "not the newest value");
                    *sent.entry(u32::from(f[0])).or_default() += 1;
                }
            }
        }
        assert!(
            (9..=11).contains(&batches),
            "{batches} telemetry batches in 10 s"
        );
        assert!(bytes <= 11 * TRICKLE_BYTES, "{bytes} bytes");
        for id in ids {
            assert!(sent.get(&id).copied().unwrap_or(0) >= 8, "{id}: {sent:?}");
        }
    }

    #[test]
    fn a_backlogged_stream_gets_commands_and_later_only_the_newest_telemetry() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(10_000), t0);
        let step = Duration::from_millis(50);
        let mut now = t0;
        let mut trickled = 0usize;
        // Two seconds of a backlogged stream: ATTITUDE replaced every flush,
        // 20 other telemetry keys, a command every 500 ms.
        for i in 0..40u8 {
            now += step;
            q.push_latest(key(30), vec![30, i], now);
            if i == 0 {
                for k in 0..20u32 {
                    q.push_latest(key(100 + k), vec![1; 100], now);
                }
            }
            if i % 10 == 0 {
                q.push_reliable(vec![76, i], true);
            }
            let out = q.poll_paced(now, &policy(), false);
            // Only the trickle: one small batch a second at most.
            for b in out.iter().filter(|b| b.kind != Kind::Reliable) {
                trickled += 1;
                let size: usize = b.frames.iter().map(|f| f.len() + 2).sum();
                assert!(
                    size <= TRICKLE_BYTES,
                    "{size} bytes of telemetry while backlogged"
                );
            }
            if i % 10 == 0 {
                assert_eq!(
                    out.iter().filter(|b| b.kind == Kind::Reliable).count(),
                    1,
                    "the command waited"
                );
            }
        }
        assert!(q.stats.backlogged >= 36);
        assert!(
            trickled <= 2,
            "{trickled} telemetry batches in 2 s while backlogged"
        );
        // The stream has room again: the newest ATTITUDE goes, not a burst
        // of everything the budget would have saved up meanwhile.
        now += step;
        let out = q.poll_paced(now, &policy(), true);
        let frames: Vec<&Vec<u8>> = out.iter().flat_map(|b| b.frames.iter()).collect();
        assert!(
            frames.iter().any(|f| f[0] == 30 && f[1] == 39),
            "not the newest ATTITUDE: {frames:?}"
        );
        assert!(!frames.iter().any(|f| f[0] == 30 && f[1] < 39));
        let bytes: usize = frames.iter().map(|f| f.len()).sum();
        assert!(
            bytes <= 600,
            "{bytes} bytes in one flush after the backlog cleared"
        );
    }

    #[test]
    fn arrival_order_is_kept_across_classes() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(10_000), t0);
        q.push_latest(key(30), vec![30; 40], t0);
        q.push_reliable(vec![1; 30], true);
        q.push_reliable(vec![2; 30], false);
        q.push_latest(key(0), vec![0; 20], t0);
        let out = q.poll(t0, &policy());
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].kind, Kind::Latest);
        assert_eq!(out[0].frames, vec![vec![30; 40]]);
        assert_eq!(out[1].kind, Kind::Reliable);
        assert_eq!(out[1].frames, vec![vec![1; 30], vec![2; 30]]);
        assert!(out[1].critical);
        assert_eq!(out[2].kind, Kind::Latest);
        assert_eq!(out[2].frames, vec![vec![0; 20]]);
    }

    fn frame(sysid: u8, msgid: u8, tag: u8) -> Vec<u8> {
        // Enough of a signed v2 header for the sender to be read.
        vec![0xFD, 1, 0x01, 0, tag, sysid, 1, msgid, 0, 0, tag]
    }

    fn sent(out: &[Batch]) -> Vec<u8> {
        out.iter()
            .flat_map(|b| b.frames.iter().map(|f| f[4]))
            .collect()
    }

    #[test]
    fn signed_telemetry_overtaken_by_a_command_is_not_sent_later() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(10_000), t0);
        // ATTITUDE was sent just now, so the next one is not due for 500 ms.
        q.push_latest(key(30), frame(1, 30, 1), t0);
        assert_eq!(q.poll(t0, &policy()).len(), 1);
        let t1 = t0 + Duration::from_millis(100);
        q.push_latest(key(30), frame(1, 30, 2), t1);
        // Another sender's value is unaffected.
        let other = LatestKey {
            sysid: 2,
            ..key(30)
        };
        q.push_latest(other, frame(2, 30, 3), t1);
        q.push_reliable(frame(1, 77, 4), true);
        let out = q.poll(t1, &policy());
        assert_eq!(
            sent(&out),
            vec![3, 4],
            "the other sender's value, then the ack"
        );
        assert_eq!(q.stats.overtaken, 1);
        // The overtaken value is gone, not waiting.
        assert!(q
            .poll(t0 + Duration::from_millis(600), &policy())
            .is_empty());
    }

    #[test]
    fn signed_telemetry_overtaken_by_other_telemetry_is_not_sent_later() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(10_000), t0);
        q.push_latest(key(33), frame(1, 33, 1), t0);
        q.poll(t0, &policy());
        let t1 = t0 + Duration::from_millis(100);
        // GLOBAL_POSITION_INT waits for its interval; ATTITUDE is due.
        q.push_latest(key(33), frame(1, 33, 2), t1);
        q.push_latest(key(30), frame(1, 30, 3), t1);
        assert_eq!(sent(&q.poll(t1, &policy())), vec![3]);
        assert_eq!(q.stats.overtaken, 1);
        assert!(q
            .poll(t0 + Duration::from_millis(600), &policy())
            .is_empty());
    }

    #[test]
    fn unsigned_telemetry_keeps_waiting() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(10_000), t0);
        let unsigned = |msgid: u8, tag: u8| vec![0xFD, 1, 0, 0, tag, 1, 1, msgid, 0, 0, tag];
        q.push_latest(key(33), unsigned(33, 1), t0);
        q.poll(t0, &policy());
        let t1 = t0 + Duration::from_millis(100);
        q.push_latest(key(33), unsigned(33, 2), t1);
        q.push_reliable(unsigned(77, 3), true);
        assert_eq!(sent(&q.poll(t1, &policy())), vec![3]);
        assert_eq!(
            sent(&q.poll(t0 + Duration::from_millis(600), &policy())),
            vec![2]
        );
        assert_eq!(q.stats.overtaken, 0);
    }

    #[test]
    fn an_overtaken_heartbeat_goes_ahead_of_the_command() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(1_000), t0);
        // Spend the budget so telemetry would normally wait.
        for _ in 0..4 {
            q.push_reliable(vec![7; 250], false);
        }
        q.poll(t0, &policy());
        assert!(q.tokens() < 0.0);
        q.push_latest(key(0), frame(1, 0, 1), t0);
        q.push_reliable(frame(1, 22, 2), false);
        let out = q.poll(t0, &policy());
        assert_eq!(sent(&out), vec![1, 2]);
        assert_eq!(out[0].kind, Kind::Latest);
        assert_eq!(q.stats.overtaken, 0);
    }

    #[test]
    fn coalesced_value_takes_its_new_position() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(10_000), t0);
        q.push_latest(key(30), vec![1; 10], t0);
        q.push_reliable(vec![9; 10], false);
        q.push_latest(key(30), vec![2; 10], t0); // replaces the first, after the command
        let out = q.poll(t0, &policy());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].kind, Kind::Reliable);
        assert_eq!(out[1].frames, vec![vec![2; 10]]);
    }

    #[test]
    fn latest_value_only() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(10_000), t0);
        for i in 0..10u8 {
            q.push_latest(key(30), vec![i; 20], t0);
        }
        assert_eq!(q.stats.coalesced, 9);
        let out = q.poll(t0, &policy());
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].frames,
            vec![vec![9; 20]],
            "only the newest value is sent"
        );
    }

    #[test]
    fn rate_limit_per_message_id() {
        let t0 = Instant::now();
        let p = policy(); // 2 Hz default, 1 Hz heartbeat
        let mut q = PeerQueue::new(limits(100_000), t0);
        let mut sent_att = 0;
        let mut sent_hb = 0;
        // 50 Hz input of ATTITUDE (30) and HEARTBEAT (0) for 2 seconds.
        for i in 0..100u64 {
            let now = t0 + Duration::from_millis(i * 20);
            q.push_latest(key(30), vec![1; 30], now);
            q.push_latest(key(0), vec![2; 20], now);
            for b in q.poll(now, &p) {
                for f in b.frames {
                    if f[0] == 1 {
                        sent_att += 1
                    } else {
                        sent_hb += 1
                    }
                }
            }
        }
        assert!(
            (4..=5).contains(&sent_att),
            "ATTITUDE at 2 Hz over 2 s, got {sent_att}"
        );
        assert!(
            (2..=3).contains(&sent_hb),
            "HEARTBEAT at 1 Hz over 2 s, got {sent_hb}"
        );
    }

    #[test]
    fn budget_holds_back_telemetry_not_commands() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(1_000), t0);
        // Flood the budget with reliable traffic.
        for _ in 0..4 {
            q.push_reliable(vec![7; 250], false);
        }
        q.push_latest(key(30), vec![1; 30], t0);
        let out = q.poll(t0, &policy());
        assert_eq!(out.len(), 1, "telemetry waits while the budget is spent");
        assert_eq!(out[0].kind, Kind::Reliable);
        assert_eq!(
            out[0].frames.len(),
            4,
            "commands are never held by the budget"
        );
        assert!(q.tokens() < 0.0);
        // A second later the budget has partly recovered but is still
        // negative: telemetry still waits.
        let out = q.poll(t0 + Duration::from_millis(500), &policy());
        assert!(out.is_empty());
        // After enough time it goes.
        let out = q.poll(t0 + Duration::from_millis(2_900), &policy());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, Kind::Latest);
    }

    #[test]
    fn batches_limit_how_much_lifetime_a_newer_frame_gives_up() {
        let start = Instant::now();
        let mut limits = limits(4096);
        limits.reliable_cap = 5;
        let mut q = PeerQueue::new(limits, start);
        for ms in [0, 1, 51, 52, 999] {
            q.push_reliable_at(vec![1], false, start + Duration::from_millis(ms));
        }
        let ttl = Duration::from_secs(1);
        let batches = q.poll_with_ttl(start + ttl, &policy(), true, ttl);
        assert_eq!(q.stats.reliable_expired, 1);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].frames.len(), 2);
        assert_eq!(batches[0].reliable_age, Duration::from_millis(999));
        assert_eq!(batches[1].reliable_age, Duration::from_millis(948));
        assert_eq!(batches[2].reliable_age, Duration::from_millis(1));
    }

    #[test]
    fn reliable_overflow_drops_oldest() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(10_000), t0);
        for i in 0..6u8 {
            q.push_reliable(vec![i; 10], false);
        }
        assert_eq!(q.stats.reliable_overflow, 2);
        let out = q.poll(t0, &policy());
        assert_eq!(out[0].frames.first(), Some(&vec![2u8; 10]));
        assert_eq!(out[0].frames.len(), 4);
    }

    #[test]
    fn stale_values_expire() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(10_000), t0);
        q.push_latest(key(30), vec![1; 30], t0);
        let out = q.poll(t0 + Duration::from_secs(4), &policy());
        assert!(out.is_empty());
        assert_eq!(q.stats.expired, 1);
    }

    #[test]
    fn batches_respect_max_size() {
        let t0 = Instant::now();
        let mut q = PeerQueue::new(limits(1_000_000), t0);
        for _ in 0..4 {
            q.push_reliable(vec![0; 1000], false);
        }
        let out = q.poll(t0, &policy());
        assert_eq!(out.len(), 2);
        assert!(out
            .iter()
            .all(|b| b.frames.iter().map(|f| f.len() + 2).sum::<usize>() <= 2048));
    }

    #[test]
    fn zero_rate_never_sends() {
        let t0 = Instant::now();
        let mut p = policy();
        p.set_rate(30, 0.0);
        let mut q = PeerQueue::new(limits(10_000), t0);
        q.push_latest(key(30), vec![1; 30], t0);
        assert!(q.poll(t0, &p).is_empty());
    }
}
