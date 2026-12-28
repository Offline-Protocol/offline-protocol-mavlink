// SPDX-License-Identifier: AGPL-3.0-only
//! Putting batches back in the order they were sent.
//!
//! The SDK delivers each message on its own: a reliable batch can be resent,
//! and messages of different priorities can overtake each other, most of all
//! across relays. MAVLink signing does not tolerate that. A receiver rejects
//! a signed frame whose timestamp is older than one it has already accepted
//! from the same sender, so a command acknowledgement that arrives after a
//! newer telemetry frame would be thrown away by the ground station.
//!
//! Every batch carries three counters (see [`crate::wire::Header`]). The
//! sender side, [`Sequencer`], stamps them. The receiver side, [`Reorder`],
//! uses them so that what reaches the local endpoints is in send order:
//!
//! - Reliable batches are delivered in index order. One that arrives early is
//!   held until the batches before it arrive, or until `hold` has passed, at
//!   which point the missing ones are skipped. A reliable batch that arrives
//!   after it was skipped is still delivered, out of order: a late command is
//!   better than a lost one.
//! - A latest batch is delivered only if every reliable batch sent before it
//!   has been delivered and no newer batch has been. Otherwise it is stale
//!   and dropped. Latest-class traffic is replaced by the next value anyway.
//! - The first batch seen from a sender sets the starting point. Reliable
//!   batches sent before it (up to [`MAX_SKIPPED`] of them) may still be on
//!   their way, for example ones the SDK stored while this bridge was
//!   restarting, so they are delivered once if they arrive.
//! - Each bridge run has a session id (see [`next_session`]). A batch with a
//!   higher session id than the current one means the sender restarted, and
//!   the receiver starts again from it. Batches from sessions it has moved
//!   away from are old: reliable ones are still delivered once, latest ones
//!   are dropped.
//! - Session ids only go up if the sender could keep its session file. If it
//!   could not and its clock went back, its new session looks older than the
//!   last one. So when one other session has kept sending telemetry for
//!   [`restart_after`] and nothing from the current session was delivered
//!   meanwhile, the receiver treats it as a restart and starts again from
//!   it. Commands from the new run are delivered all along (as late ones);
//!   telemetry resumes after that wait. A single straggler from an old run
//!   never takes over.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::wire::{Header, Kind};

/// Most reliable batches held per peer while waiting for a gap to fill.
pub const MAX_HELD: usize = 256;

/// Most skipped reliable indices remembered per session, so that a batch
/// that turns up late is delivered once and its copies are recognised.
pub const MAX_SKIPPED: usize = 1024;

/// Earlier sessions of one peer remembered, so that their late batches are
/// recognised as old.
pub const MAX_RETIRED: usize = 4;

/// How long another session has to keep sending telemetry, with nothing from
/// the current session delivered, before a receiver treats the sender as
/// restarted: the longer of 5 s and twice the hold time.
pub fn restart_after(hold: Duration) -> Duration {
    Duration::from_secs(5).max(hold * 2)
}

/// The session id for a bridge starting now.
///
/// The id is the current time in milliseconds shifted left by 16 bits, with
/// 16 random bits below it, but never less than one more than the id stored
/// in `path` by the previous run. So it goes up across restarts even when
/// the clock went back (a Raspberry Pi has no clock that keeps time while it
/// is off), and two runs that start in the same millisecond without the file
/// still get different ids. The new id is written back to `path`. Returns
/// the id and, if the file could not be written, the error; the id is still
/// usable, and receivers recover on their own (see the module
/// documentation).
pub fn next_session(path: &Path, now_ms: u64) -> (u64, Option<std::io::Error>) {
    let mut r = [0u8; 2];
    let _ = getrandom::getrandom(&mut r);
    let fresh = (now_ms.min(u64::MAX >> 16) << 16) | u64::from(u16::from_le_bytes(r));
    let last = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    let id = match last {
        Some(l) => fresh.max(l.saturating_add(1)),
        None => fresh,
    };
    (id, write_atomic(path, &format!("{id}\n")).err())
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

/// Sender side: stamps ordering counters on outgoing batches for one peer.
#[derive(Debug, Clone)]
pub struct Sequencer {
    session: u64,
    next_batch: u64,
    next_reliable: u64,
}

impl Sequencer {
    /// A sequencer for a bridge run with this session id.
    pub fn new(session: u64) -> Self {
        Self {
            session,
            next_batch: 0,
            next_reliable: 0,
        }
    }

    /// Counters for the next batch of this kind.
    pub fn stamp(&mut self, kind: Kind) -> Header {
        let h = Header {
            session: self.session,
            batch: self.next_batch,
            reliable: self.next_reliable,
            sent_ms: 0,
        };
        self.next_batch += 1;
        if kind == Kind::Reliable {
            self.next_reliable += 1;
        }
        h
    }
}

/// Receiver-side counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReorderStats {
    /// Reliable batches held at least once for an earlier one.
    pub held: u64,
    /// Gaps given up on after the hold time (or a full hold buffer).
    pub skipped: u64,
    /// Reliable batches delivered out of order: after their place was
    /// skipped, sent before the first batch this receiver saw, or from an
    /// earlier sender session.
    pub late: u64,
    /// Latest batches dropped because something newer was already delivered,
    /// an earlier reliable batch was still missing, or they came from an
    /// earlier sender session.
    pub stale: u64,
    /// Batches that had already been delivered.
    pub repeated: u64,
    /// Times the sender was found to have restarted (a new session id, or
    /// the recovery described in the module documentation).
    pub restarts: u64,
}

struct Candidate {
    id: u64,
    since: Instant,
    latest: u32,
}

struct Held {
    batch: u64,
    frames: Vec<Vec<u8>>,
}

/// Ordering state for the session a peer is sending in now.
struct Current {
    id: u64,
    next_reliable: u64,
    /// Reliable batches the sender says it sent (from latest batches).
    promised: u64,
    last_batch: Option<u64>,
    held: BTreeMap<u64, Held>,
    skipped: BTreeSet<u64>,
    gap_since: Option<Instant>,
}

/// What is remembered of a session the peer has moved away from.
struct Retired {
    id: u64,
    next_reliable: u64,
    /// Indices below `next_reliable` that were never delivered.
    skipped: BTreeSet<u64>,
    /// Indices at or above `next_reliable` delivered since it was retired.
    beyond: BTreeSet<u64>,
}

impl Retired {
    /// Whether reliable batch `r` is known not to have been delivered.
    fn undelivered(&self, r: u64) -> bool {
        if r < self.next_reliable {
            self.skipped.contains(&r)
        } else {
            !self.beyond.contains(&r)
        }
    }

    /// Whether reliable batch `r` should be delivered (it has not been yet).
    fn take(&mut self, r: u64) -> bool {
        if r < self.next_reliable {
            self.skipped.remove(&r)
        } else if self.beyond.insert(r) {
            while self.beyond.len() > MAX_SKIPPED {
                self.beyond.pop_first();
            }
            true
        } else {
            false
        }
    }
}

/// Receiver side: orders batches from one peer.
pub struct Reorder {
    hold: Duration,
    restart_after: Duration,
    cur: Option<Current>,
    retired: VecDeque<Retired>,
    /// A session other than the current one that keeps sending telemetry
    /// while nothing from the current session is delivered.
    candidate: Option<Candidate>,
    /// Counters.
    pub stats: ReorderStats,
}

/// Reliable indices just before `r` that may still be on their way.
fn before(r: u64) -> BTreeSet<u64> {
    (r.saturating_sub(MAX_SKIPPED as u64)..r).collect()
}

impl Reorder {
    /// A receiver that waits at most `hold` for a missing reliable batch.
    pub fn new(hold: Duration) -> Self {
        Self {
            hold,
            restart_after: restart_after(hold),
            cur: None,
            retired: VecDeque::new(),
            candidate: None,
            stats: ReorderStats::default(),
        }
    }

    /// Number of reliable batches waiting for an earlier one.
    pub fn held_len(&self) -> usize {
        self.cur.as_ref().map_or(0, |c| c.held.len())
    }

    /// The session id batches are ordered in now.
    pub fn session(&self) -> Option<u64> {
        self.cur.as_ref().map(|c| c.id)
    }

    /// Starts ordering from batch `h`.
    fn begin(&mut self, h: Header) {
        self.cur = Some(Current {
            id: h.session,
            next_reliable: h.reliable,
            promised: h.reliable,
            last_batch: None,
            held: BTreeMap::new(),
            skipped: before(h.reliable),
            gap_since: None,
        });
        self.candidate = None;
    }

    /// Moves away from the current session. Reliable batches it was holding
    /// are delivered now, in order, rather than lost.
    fn retire(&mut self, out: &mut Vec<Vec<Vec<u8>>>) {
        let Some(mut c) = self.cur.take() else { return };
        let mut beyond = BTreeSet::new();
        // Indices at or above `next_reliable` are looked up in `beyond`, so
        // the gaps between held batches need no entries in `skipped`.
        for (r, held) in std::mem::take(&mut c.held) {
            beyond.insert(r);
            out.push(held.frames);
        }
        self.retired.retain(|r| r.id != c.id);
        self.retired.push_back(Retired {
            id: c.id,
            next_reliable: c.next_reliable,
            skipped: c.skipped,
            beyond,
        });
        while self.retired.len() > MAX_RETIRED {
            self.retired.pop_front();
        }
    }

    fn restart(&mut self, h: Header, out: &mut Vec<Vec<Vec<u8>>>) {
        self.stats.restarts += 1;
        // Reliable batches of the new session may already have been
        // delivered (as late ones) while it was not the current session.
        let prior = self
            .retired
            .iter()
            .position(|r| r.id == h.session)
            .and_then(|p| self.retired.remove(p));
        self.retire(out);
        self.begin(h);
        if let (Some(r), Some(c)) = (prior, self.cur.as_mut()) {
            let past = r.beyond.last().map_or(0, |b| b.saturating_add(1));
            c.next_reliable = c.next_reliable.max(r.next_reliable).max(past);
            c.promised = c.promised.max(c.next_reliable);
            c.skipped = before(c.next_reliable)
                .into_iter()
                .filter(|i| r.undelivered(*i))
                .collect();
        }
    }

    /// Notes a batch from a session that is not the current one; returns
    /// whether that session has now sent telemetry for `restart_after` with
    /// nothing from the current session delivered meanwhile.
    fn takes_over(&mut self, kind: Kind, session: u64, now: Instant) -> bool {
        let c = match self.candidate.as_mut() {
            Some(c) if c.id == session => c,
            _ => self.candidate.insert(Candidate {
                id: session,
                since: now,
                latest: 0,
            }),
        };
        if kind == Kind::Latest {
            c.latest += 1;
        }
        kind == Kind::Latest && c.latest >= 3 && now.duration_since(c.since) >= self.restart_after
    }

    /// A batch from a session other than the current one, not a restart.
    fn old_session_batch(
        &mut self,
        kind: Kind,
        h: Header,
        frames: Vec<Vec<u8>>,
        out: &mut Vec<Vec<Vec<u8>>>,
    ) {
        if kind == Kind::Latest {
            self.stats.stale += 1;
            return;
        }
        let pos = match self.retired.iter().position(|r| r.id == h.session) {
            Some(p) => p,
            None => {
                // A session we never saw, older than the current one.
                self.retired.push_back(Retired {
                    id: h.session,
                    next_reliable: 0,
                    skipped: BTreeSet::new(),
                    beyond: BTreeSet::new(),
                });
                while self.retired.len() > MAX_RETIRED {
                    self.retired.pop_front();
                }
                self.retired.len() - 1
            }
        };
        if self.retired[pos].take(h.reliable) {
            self.stats.late += 1;
            out.push(frames);
        } else {
            self.stats.repeated += 1;
        }
    }

    /// Takes one batch; returns the batches (frame lists) now ready to
    /// deliver, in order.
    pub fn accept(
        &mut self,
        kind: Kind,
        h: Header,
        frames: Vec<Vec<u8>>,
        now: Instant,
    ) -> Vec<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        if kind == Kind::Reliable && h.reliable == u64::MAX {
            // No sender gets this far (it would take 584 million years at
            // 1,000 batches a second); only a broken or hostile peer sends
            // it, and there is no index after it to move on to.
            self.stats.repeated += 1;
            return out;
        }
        match self.session() {
            None => self.begin(h),
            Some(id) if id == h.session => {}
            Some(id) => {
                let known_old = self.retired.iter().any(|r| r.id == h.session);
                if h.session > id && !known_old {
                    // The sender restarted.
                    self.restart(h, &mut out);
                } else {
                    if self.takes_over(kind, h.session, now) {
                        // This session has kept sending telemetry while the
                        // current one went quiet: the sender restarted with
                        // a session id that went backwards.
                        self.restart(h, &mut out);
                    } else {
                        self.old_session_batch(kind, h, frames, &mut out);
                        return out;
                    }
                }
            }
        }
        let mut frames = Some(frames);
        {
            let c = self.cur.as_mut().expect("a current session");
            match kind {
                Kind::Reliable => {
                    if h.reliable < c.next_reliable {
                        if c.skipped.remove(&h.reliable) {
                            self.stats.late += 1;
                            note_batch(c, h.batch);
                            out.extend(frames.take());
                        } else {
                            self.stats.repeated += 1;
                        }
                    } else if c.held.contains_key(&h.reliable) {
                        self.stats.repeated += 1;
                    } else if h.reliable == c.next_reliable {
                        note_batch(c, h.batch);
                        c.next_reliable += 1;
                        out.extend(frames.take());
                        drain(c, &mut out);
                        c.gap_since = if open_gap(c) { Some(now) } else { None };
                    } else {
                        self.stats.held += 1;
                        c.held.insert(
                            h.reliable,
                            Held {
                                batch: h.batch,
                                frames: frames.take().unwrap_or_default(),
                            },
                        );
                        c.gap_since.get_or_insert(now);
                        if c.held.len() > MAX_HELD {
                            self.stats.skipped += 1;
                            skip(c, &mut out, now);
                        }
                    }
                }
                Kind::Latest => {
                    if c.last_batch == Some(h.batch) {
                        self.stats.repeated += 1;
                    } else if h.reliable > c.next_reliable {
                        // An earlier reliable batch is still missing. If it
                        // never comes (the SDK dropped it), the gap is given
                        // up on after the hold time like any other.
                        self.stats.stale += 1;
                        c.promised = c.promised.max(h.reliable);
                        c.gap_since.get_or_insert(now);
                    } else if c.last_batch.is_some_and(|b| h.batch < b) {
                        // Overtaken by a newer batch.
                        self.stats.stale += 1;
                    } else {
                        note_batch(c, h.batch);
                        out.extend(frames.take());
                    }
                }
            }
        }
        if !out.is_empty() {
            self.candidate = None;
        }
        out
    }

    /// Gives up on a gap that has been open longer than the hold time;
    /// returns batches now ready.
    pub fn tick(&mut self, now: Instant) -> Vec<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        let hold = self.hold;
        if let Some(c) = self.cur.as_mut() {
            if c.gap_since.is_some_and(|t| now.duration_since(t) >= hold) {
                self.stats.skipped += 1;
                skip(c, &mut out, now);
            }
        }
        if !out.is_empty() {
            self.candidate = None;
        }
        out
    }
}

/// Whether reliable batches are known to be missing.
fn open_gap(c: &Current) -> bool {
    !c.held.is_empty() || c.promised > c.next_reliable
}

fn skip(c: &mut Current, out: &mut Vec<Vec<Vec<u8>>>, now: Instant) {
    // Up to the first held batch, or, with none held, up to what latest
    // batches said had been sent.
    let to = c.held.keys().next().copied().unwrap_or(c.promised);
    if to > c.next_reliable {
        let from = c.next_reliable.max(to.saturating_sub(MAX_SKIPPED as u64));
        c.skipped.extend(from..to);
        while c.skipped.len() > MAX_SKIPPED {
            c.skipped.pop_first();
        }
        c.next_reliable = to;
        drain(c, out);
    }
    c.gap_since = if open_gap(c) { Some(now) } else { None };
}

fn drain(c: &mut Current, out: &mut Vec<Vec<Vec<u8>>>) {
    while let Some(h) = c.held.remove(&c.next_reliable) {
        note_batch(c, h.batch);
        c.next_reliable += 1;
        out.push(h.frames);
    }
    c.promised = c.promised.max(c.next_reliable);
}

fn note_batch(c: &mut Current, batch: u64) {
    c.last_batch = Some(c.last_batch.map_or(batch, |b| b.max(batch)));
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLD: Duration = Duration::from_millis(2000);

    fn f(tag: u8) -> Vec<Vec<u8>> {
        vec![vec![tag]]
    }

    fn tags(out: Vec<Vec<Vec<u8>>>) -> Vec<u8> {
        out.into_iter().map(|b| b[0][0]).collect()
    }

    struct Pair {
        tx: Sequencer,
        rx: Reorder,
        t0: Instant,
    }

    impl Pair {
        fn new() -> Self {
            Self {
                tx: Sequencer::new(1000),
                rx: Reorder::new(HOLD),
                t0: Instant::now(),
            }
        }
    }

    #[test]
    fn in_order_passes_straight_through() {
        let mut p = Pair::new();
        let mut got = Vec::new();
        for (i, k) in [Kind::Latest, Kind::Reliable, Kind::Latest, Kind::Reliable]
            .into_iter()
            .enumerate()
        {
            let h = p.tx.stamp(k);
            got.extend(tags(p.rx.accept(k, h, f(i as u8), p.t0)));
        }
        assert_eq!(got, vec![0, 1, 2, 3]);
        assert_eq!(p.rx.stats, ReorderStats::default());
    }

    /// The clock beacon a bridge sends while it waits for a new peer's
    /// clock is an empty latest batch. It delivers nothing, starts the
    /// sender's session like any first batch, and changes nothing for the
    /// batches after it, which is also what a 0.1.1 bridge does with it.
    #[test]
    fn an_empty_latest_batch_delivers_nothing_and_changes_nothing() {
        let mut p = Pair::new();
        let b = p.tx.stamp(Kind::Latest);
        let out = p.rx.accept(Kind::Latest, b, Vec::new(), p.t0);
        assert!(out.iter().all(|batch| batch.is_empty()), "{out:?}");
        assert_eq!(p.rx.session(), Some(1000));
        let mut got = Vec::new();
        for (i, k) in [Kind::Reliable, Kind::Latest, Kind::Reliable]
            .into_iter()
            .enumerate()
        {
            let h = p.tx.stamp(k);
            got.extend(tags(p.rx.accept(k, h, f(i as u8), p.t0)));
        }
        assert_eq!(got, vec![0, 1, 2]);
        assert_eq!(p.rx.stats, ReorderStats::default());
        let e = crate::wire::encode(Kind::Latest, b, &[]);
        let (k, h, frames) = crate::wire::decode(&e).expect("decodes");
        assert_eq!((k, h, frames.len()), (Kind::Latest, b, 0));
    }

    #[test]
    fn early_reliable_waits_for_the_one_before() {
        let mut p = Pair::new();
        let a = p.tx.stamp(Kind::Reliable);
        let b = p.tx.stamp(Kind::Reliable);
        let c = p.tx.stamp(Kind::Reliable);
        assert_eq!(tags(p.rx.accept(Kind::Reliable, a, f(1), p.t0)), vec![1]);
        assert!(p.rx.accept(Kind::Reliable, c, f(3), p.t0).is_empty());
        assert_eq!(p.rx.held_len(), 1);
        assert_eq!(tags(p.rx.accept(Kind::Reliable, b, f(2), p.t0)), vec![2, 3]);
        assert_eq!(p.rx.held_len(), 0);
        assert_eq!(p.rx.stats.held, 1);
    }

    #[test]
    fn telemetry_that_overtook_a_command_is_dropped() {
        // Sent: ack (reliable) then attitude (latest). Attitude arrives
        // first: delivering it would make the ground station reject the
        // signed ack that follows.
        let mut p = Pair::new();
        let first = p.tx.stamp(Kind::Latest);
        let ack = p.tx.stamp(Kind::Reliable);
        let att = p.tx.stamp(Kind::Latest);
        assert_eq!(tags(p.rx.accept(Kind::Latest, first, f(0), p.t0)), vec![0]);
        assert!(p.rx.accept(Kind::Latest, att, f(2), p.t0).is_empty());
        assert_eq!(tags(p.rx.accept(Kind::Reliable, ack, f(1), p.t0)), vec![1]);
        assert_eq!(p.rx.stats.stale, 1);
    }

    #[test]
    fn constrained_relay_waits_for_ack_before_resuming_telemetry() {
        let mut p = Pair::new();
        p.rx = Reorder::new(Duration::from_secs(5));
        let first = p.tx.stamp(Kind::Latest);
        let ack = p.tx.stamp(Kind::Reliable);
        let early = p.tx.stamp(Kind::Latest);
        let later = p.tx.stamp(Kind::Latest);
        let after = p.tx.stamp(Kind::Latest);
        let t = p.t0 + Duration::from_secs(3);
        assert_eq!(tags(p.rx.accept(Kind::Latest, first, f(0), p.t0)), vec![0]);
        assert!(p.rx.accept(Kind::Latest, early, f(2), p.t0).is_empty());
        assert!(p.rx.tick(t).is_empty());
        assert!(p.rx.accept(Kind::Latest, later, f(3), t).is_empty());
        assert_eq!(tags(p.rx.accept(Kind::Reliable, ack, f(1), t)), vec![1]);
        assert_eq!(tags(p.rx.accept(Kind::Latest, after, f(4), t)), vec![4]);
        assert_eq!(p.rx.stats.skipped, 0);
        assert_eq!(p.rx.stats.late, 0);
    }

    #[test]
    fn old_telemetry_after_newer_traffic_is_dropped() {
        let mut p = Pair::new();
        let att = p.tx.stamp(Kind::Latest);
        let st = p.tx.stamp(Kind::Reliable);
        assert_eq!(tags(p.rx.accept(Kind::Reliable, st, f(1), p.t0)), vec![1]);
        assert!(p.rx.accept(Kind::Latest, att, f(0), p.t0).is_empty());
        assert_eq!(p.rx.stats.stale, 1);
    }

    #[test]
    fn a_lost_batch_is_skipped_after_the_hold_time() {
        let mut p = Pair::new();
        let a = p.tx.stamp(Kind::Reliable);
        let _lost = p.tx.stamp(Kind::Reliable);
        let c = p.tx.stamp(Kind::Reliable);
        let d = p.tx.stamp(Kind::Latest);
        p.rx.accept(Kind::Reliable, a, f(1), p.t0);
        assert!(p.rx.accept(Kind::Reliable, c, f(3), p.t0).is_empty());
        assert!(p.rx.tick(p.t0 + HOLD / 2).is_empty());
        assert_eq!(tags(p.rx.tick(p.t0 + HOLD)), vec![3]);
        assert_eq!(p.rx.stats.skipped, 1);
        // Telemetry sent after the skipped batch flows again.
        assert_eq!(
            tags(p.rx.accept(Kind::Latest, d, f(4), p.t0 + HOLD)),
            vec![4]
        );
    }

    #[test]
    fn a_skipped_batch_that_turns_up_is_still_delivered() {
        let mut p = Pair::new();
        let a = p.tx.stamp(Kind::Reliable);
        let b = p.tx.stamp(Kind::Reliable);
        let c = p.tx.stamp(Kind::Reliable);
        p.rx.accept(Kind::Reliable, a, f(1), p.t0);
        p.rx.accept(Kind::Reliable, c, f(3), p.t0);
        p.rx.tick(p.t0 + HOLD);
        assert_eq!(
            tags(p.rx.accept(Kind::Reliable, b, f(2), p.t0 + HOLD)),
            vec![2]
        );
        assert_eq!(p.rx.stats.late, 1);
    }

    #[test]
    fn repeated_batches_are_dropped() {
        let mut p = Pair::new();
        let a = p.tx.stamp(Kind::Reliable);
        let t = p.tx.stamp(Kind::Latest);
        let c = p.tx.stamp(Kind::Reliable);
        let d = p.tx.stamp(Kind::Reliable);
        assert_eq!(tags(p.rx.accept(Kind::Reliable, a, f(1), p.t0)), vec![1]);
        assert!(p.rx.accept(Kind::Reliable, a, f(1), p.t0).is_empty());
        assert_eq!(tags(p.rx.accept(Kind::Latest, t, f(2), p.t0)), vec![2]);
        assert!(p.rx.accept(Kind::Latest, t, f(2), p.t0).is_empty());
        // A copy of a held batch.
        assert!(p.rx.accept(Kind::Reliable, d, f(4), p.t0).is_empty());
        assert!(p.rx.accept(Kind::Reliable, d, f(4), p.t0).is_empty());
        assert_eq!(tags(p.rx.accept(Kind::Reliable, c, f(3), p.t0)), vec![3, 4]);
        assert_eq!(p.rx.stats.repeated, 3);
    }

    #[test]
    fn a_late_batch_is_delivered_only_once() {
        let mut p = Pair::new();
        let a = p.tx.stamp(Kind::Reliable);
        let b = p.tx.stamp(Kind::Reliable);
        let c = p.tx.stamp(Kind::Reliable);
        p.rx.accept(Kind::Reliable, a, f(1), p.t0);
        p.rx.accept(Kind::Reliable, c, f(3), p.t0);
        p.rx.tick(p.t0 + HOLD);
        assert_eq!(tags(p.rx.accept(Kind::Reliable, b, f(2), p.t0)), vec![2]);
        assert!(p.rx.accept(Kind::Reliable, b, f(2), p.t0).is_empty());
        assert_eq!(p.rx.stats.late, 1);
        assert_eq!(p.rx.stats.repeated, 1);
    }

    #[test]
    fn the_hold_buffer_is_bounded() {
        let mut p = Pair::new();
        let first = p.tx.stamp(Kind::Reliable);
        p.rx.accept(Kind::Reliable, first, f(0), p.t0);
        let _lost = p.tx.stamp(Kind::Reliable);
        let mut delivered = 0;
        for _ in 0..=MAX_HELD {
            let h = p.tx.stamp(Kind::Reliable);
            delivered += p.rx.accept(Kind::Reliable, h, f(9), p.t0).len();
        }
        assert_eq!(delivered, MAX_HELD + 1);
        assert_eq!(p.rx.held_len(), 0);
        assert_eq!(p.rx.stats.skipped, 1);
    }

    #[test]
    fn a_restarted_sender_starts_fresh() {
        let mut p = Pair::new();
        for _ in 0..5 {
            let h = p.tx.stamp(Kind::Reliable);
            p.rx.accept(Kind::Reliable, h, f(0), p.t0);
        }
        let mut restarted = Sequencer::new(2000);
        let h = restarted.stamp(Kind::Reliable);
        assert_eq!(tags(p.rx.accept(Kind::Reliable, h, f(7), p.t0)), vec![7]);
        let h = restarted.stamp(Kind::Latest);
        assert_eq!(tags(p.rx.accept(Kind::Latest, h, f(8), p.t0)), vec![8]);
        // Something from before the restart: commands still go, telemetry not.
        let old = p.tx.stamp(Kind::Reliable);
        assert_eq!(tags(p.rx.accept(Kind::Reliable, old, f(5), p.t0)), vec![5]);
        let old = p.tx.stamp(Kind::Latest);
        assert!(p.rx.accept(Kind::Latest, old, f(6), p.t0).is_empty());
    }

    #[test]
    fn first_batch_seen_sets_the_starting_point() {
        // The receiver restarted while the sender kept going.
        let mut p = Pair::new();
        for _ in 0..10 {
            p.tx.stamp(Kind::Reliable);
        }
        let h = p.tx.stamp(Kind::Reliable);
        assert_eq!(tags(p.rx.accept(Kind::Reliable, h, f(1), p.t0)), vec![1]);
        assert_eq!(p.rx.held_len(), 0);
    }

    /// Latest batches 50 ms apart from `tx` starting at `t`; returns how
    /// many were delivered and when the first one was.
    fn telemetry_for(
        rx: &mut Reorder,
        tx: &mut Sequencer,
        t: Instant,
        n: u32,
    ) -> (usize, Option<Duration>) {
        let mut delivered = 0;
        let mut first = None;
        for i in 0..n {
            let at = t + Duration::from_millis(50 * i as u64);
            let h = tx.stamp(Kind::Latest);
            if !rx.accept(Kind::Latest, h, f(1), at).is_empty() {
                delivered += 1;
                first.get_or_insert(at.duration_since(t));
            }
        }
        (delivered, first)
    }

    #[test]
    fn a_sender_restarted_with_an_earlier_session_id_recovers() {
        // A Raspberry Pi with no clock and no session file: the second run
        // has a lower id than the first.
        let t0 = Instant::now();
        let mut rx = Reorder::new(HOLD);
        let mut first_run = Sequencer::new(2_000_000);
        let (n, _) = telemetry_for(&mut rx, &mut first_run, t0, 20);
        assert_eq!(n, 20);
        let mut second_run = Sequencer::new(1_000_000);
        let t1 = t0 + Duration::from_secs(10);
        // Commands from the new run are delivered straight away.
        let h = second_run.stamp(Kind::Reliable);
        assert_eq!(tags(rx.accept(Kind::Reliable, h, f(7), t1)), vec![7]);
        // Telemetry resumes once nothing from the old run has been seen for
        // restart_after, and keeps flowing.
        let (n, first) = telemetry_for(&mut rx, &mut second_run, t1, 200);
        let first = first.expect("telemetry resumed");
        assert!(
            first <= restart_after(HOLD) + Duration::from_millis(50),
            "{first:?}"
        );
        assert!(
            n >= 200 - (restart_after(HOLD).as_millis() / 50) as usize - 2,
            "{n}"
        );
        assert_eq!(rx.session(), Some(1_000_000));
        assert_eq!(rx.stats.restarts, 1);
        // Reliable batches from the new run keep their order afterwards.
        let a = second_run.stamp(Kind::Reliable);
        let b = second_run.stamp(Kind::Reliable);
        let t2 = t1 + Duration::from_secs(11);
        assert!(rx.accept(Kind::Reliable, b, f(2), t2).is_empty());
        assert_eq!(tags(rx.accept(Kind::Reliable, a, f(1), t2)), vec![1, 2]);
    }

    #[test]
    fn commands_delivered_before_a_backwards_restart_is_seen_are_not_repeated() {
        // The new run (lower id) sends commands while the receiver is still
        // on the old run: they are delivered as late ones. After the
        // receiver moves to the new run, copies the SDK hands over again
        // are not delivered a second time, and one that never arrived is
        // still delivered once.
        let t0 = Instant::now();
        let mut rx = Reorder::new(HOLD);
        let mut first_run = Sequencer::new(2_000_000);
        telemetry_for(&mut rx, &mut first_run, t0, 20);
        let mut second_run = Sequencer::new(1_000_000);
        let t1 = t0 + Duration::from_secs(5);
        let a = second_run.stamp(Kind::Reliable);
        let missing = second_run.stamp(Kind::Reliable);
        let c = second_run.stamp(Kind::Reliable);
        assert_eq!(tags(rx.accept(Kind::Reliable, a, f(1), t1)), vec![1]);
        assert_eq!(tags(rx.accept(Kind::Reliable, c, f(3), t1)), vec![3]);
        telemetry_for(&mut rx, &mut second_run, t1, 200);
        assert_eq!(rx.session(), Some(1_000_000));
        let t2 = t1 + Duration::from_secs(11);
        assert!(rx.accept(Kind::Reliable, a, f(1), t2).is_empty());
        assert!(rx.accept(Kind::Reliable, c, f(3), t2).is_empty());
        assert_eq!(tags(rx.accept(Kind::Reliable, missing, f(2), t2)), vec![2]);
        assert!(rx.accept(Kind::Reliable, missing, f(2), t2).is_empty());
        // The next one is in order, and telemetry keeps flowing.
        let d = second_run.stamp(Kind::Reliable);
        assert_eq!(tags(rx.accept(Kind::Reliable, d, f(4), t2)), vec![4]);
        assert_eq!(telemetry_for(&mut rx, &mut second_run, t2, 5).0, 5);
    }

    #[test]
    fn old_batches_from_a_run_that_was_taken_over_do_not_flip_back() {
        // The first run had the higher id. After the receiver moved to the
        // second run, the SDK still resends the first run's stored commands:
        // they are delivered once, and telemetry from the second run keeps
        // flowing.
        let t0 = Instant::now();
        let mut rx = Reorder::new(HOLD);
        let mut first_run = Sequencer::new(9_000);
        telemetry_for(&mut rx, &mut first_run, t0, 5);
        let stored = first_run.stamp(Kind::Reliable);
        let mut second_run = Sequencer::new(3_000);
        let t1 = t0 + Duration::from_secs(1);
        telemetry_for(&mut rx, &mut second_run, t1, 200);
        assert_eq!(rx.session(), Some(3_000));
        let t2 = t1 + Duration::from_secs(10);
        assert_eq!(tags(rx.accept(Kind::Reliable, stored, f(5), t2)), vec![5]);
        assert!(rx.accept(Kind::Reliable, stored, f(5), t2).is_empty());
        let (n, _) = telemetry_for(&mut rx, &mut second_run, t2, 10);
        assert_eq!(n, 10);
        assert_eq!(rx.session(), Some(3_000));
    }

    #[test]
    fn overtaken_telemetry_alone_does_not_look_like_a_restart() {
        // Every other latest batch arrives after the next one, for a long
        // time: the late ones are dropped, the rest delivered, no restart.
        let t0 = Instant::now();
        let mut p = Pair::new();
        let mut delivered = 0;
        for i in 0..200u64 {
            let at = t0 + Duration::from_millis(100 * i);
            let a = p.tx.stamp(Kind::Latest);
            let b = p.tx.stamp(Kind::Latest);
            delivered += p.rx.accept(Kind::Latest, b, f(2), at).len();
            delivered += p.rx.accept(Kind::Latest, a, f(1), at).len();
        }
        assert_eq!(delivered, 200);
        assert_eq!(p.rx.stats.restarts, 0);
        assert_eq!(p.rx.stats.stale, 200);
    }

    #[test]
    fn commands_stored_while_the_receiver_restarted_are_delivered() {
        // The ground bridge was down while the vehicle sent three reliable
        // batches; the SDK stored them. After the restart a latest batch
        // arrives first, then the stored ones.
        let mut p = Pair::new();
        let stored: Vec<Header> = (0..3).map(|_| p.tx.stamp(Kind::Reliable)).collect();
        let telemetry = p.tx.stamp(Kind::Latest);
        assert_eq!(
            tags(p.rx.accept(Kind::Latest, telemetry, f(9), p.t0)),
            vec![9]
        );
        for (i, h) in stored.iter().enumerate() {
            assert_eq!(
                tags(p.rx.accept(Kind::Reliable, *h, f(i as u8), p.t0)),
                vec![i as u8]
            );
        }
        // Each once.
        for h in &stored {
            assert!(p.rx.accept(Kind::Reliable, *h, f(0), p.t0).is_empty());
        }
        assert_eq!(p.rx.stats.late, 3);
        // Later reliable batches are in order as usual.
        let next = p.tx.stamp(Kind::Reliable);
        assert_eq!(tags(p.rx.accept(Kind::Reliable, next, f(3), p.t0)), vec![3]);
    }

    #[test]
    fn held_commands_are_delivered_when_the_sender_restarts() {
        let mut p = Pair::new();
        let a = p.tx.stamp(Kind::Reliable);
        let _lost = p.tx.stamp(Kind::Reliable);
        let c = p.tx.stamp(Kind::Reliable);
        p.rx.accept(Kind::Reliable, a, f(1), p.t0);
        assert!(p.rx.accept(Kind::Reliable, c, f(3), p.t0).is_empty());
        let mut restarted = Sequencer::new(2000);
        let h = restarted.stamp(Kind::Reliable);
        assert_eq!(tags(p.rx.accept(Kind::Reliable, h, f(7), p.t0)), vec![3, 7]);
        // The held one is not delivered a second time if the SDK resends it.
        assert!(p.rx.accept(Kind::Reliable, c, f(3), p.t0).is_empty());
    }

    #[test]
    fn the_session_id_goes_up_when_the_clock_goes_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session");
        let ms = 1_800_000_000_000u64;
        let (a, e) = next_session(&path, ms);
        assert!(e.is_none());
        assert_eq!(a >> 16, ms);
        // Clock went back by an hour: still one more than the last id.
        let (b, _) = next_session(&path, ms - 3_600_000);
        assert_eq!(b, a + 1);
        // Same clock reading.
        let (c, _) = next_session(&path, ms);
        assert!(c > b);
        // Clock moved on.
        let (d, _) = next_session(&path, ms + 60_000);
        assert_eq!(d >> 16, ms + 60_000);
        // Unreadable contents are ignored.
        std::fs::write(&path, "garbage").unwrap();
        assert_eq!(next_session(&path, 7).0 >> 16, 7);
        // A directory that cannot be written: the id is still returned.
        let (g, err) = next_session(&dir.path().join("missing/session"), 42);
        assert_eq!(g >> 16, 42);
        assert!(err.is_some());
    }

    #[test]
    fn runs_started_in_the_same_millisecond_without_the_file_differ() {
        let dir = tempfile::tempdir().unwrap();
        let ids: std::collections::HashSet<u64> = (0..4)
            .map(|i| next_session(&dir.path().join(format!("s{i}")), 1_000).0)
            .collect();
        assert!(ids.len() > 1);
    }

    #[test]
    fn a_lone_straggler_from_an_old_run_never_takes_over() {
        // The current run goes quiet (link down) and, much later, a few
        // stored batches from an earlier run turn up: they must not replace
        // the current run.
        let t0 = Instant::now();
        let mut rx = Reorder::new(HOLD);
        let mut old_run = Sequencer::new(1_000);
        telemetry_for(&mut rx, &mut old_run, t0, 3);
        let mut run = Sequencer::new(2_000);
        telemetry_for(&mut rx, &mut run, t0 + Duration::from_secs(1), 3);
        assert_eq!(rx.session(), Some(2_000));
        for i in 0..2u64 {
            let h = old_run.stamp(Kind::Latest);
            let at = t0 + Duration::from_secs(60 + i * 30);
            assert!(rx.accept(Kind::Latest, h, f(1), at).is_empty());
        }
        assert_eq!(rx.session(), Some(2_000));
        let (n, _) = telemetry_for(&mut rx, &mut run, t0 + Duration::from_secs(200), 5);
        assert_eq!(n, 5);
        assert_eq!(rx.stats.restarts, 1);
    }

    #[test]
    fn telemetry_resumes_when_a_reliable_batch_never_arrives() {
        // The SDK dropped a reliable batch (for example it expired) and no
        // later one follows: latest batches name it as sent, so they are
        // held back at first, then flow again after the hold time.
        let mut p = Pair::new();
        let first = p.tx.stamp(Kind::Latest);
        assert_eq!(tags(p.rx.accept(Kind::Latest, first, f(0), p.t0)), vec![0]);
        let _dropped = p.tx.stamp(Kind::Reliable);
        let mut delivered_after = None;
        for i in 1..=60u64 {
            let at = p.t0 + Duration::from_millis(100 * i);
            let mut got = tags(p.rx.tick(at));
            let h = p.tx.stamp(Kind::Latest);
            got.extend(tags(p.rx.accept(Kind::Latest, h, f(1), at)));
            if !got.is_empty() && delivered_after.is_none() {
                delivered_after = Some(at.duration_since(p.t0));
            }
        }
        let after = delivered_after.expect("telemetry resumed");
        assert!(
            after >= HOLD && after <= HOLD + Duration::from_millis(200),
            "{after:?}"
        );
        assert_eq!(p.rx.stats.skipped, 1);
        // If the dropped batch turns up after all, it is still delivered once.
        let mut p2 = Pair::new();
        let t0 = p2.tx.stamp(Kind::Latest);
        assert_eq!(tags(p2.rx.accept(Kind::Latest, t0, f(0), p2.t0)), vec![0]);
        let a = p2.tx.stamp(Kind::Reliable);
        let t = p2.tx.stamp(Kind::Latest);
        assert!(p2.rx.accept(Kind::Latest, t, f(1), p2.t0).is_empty());
        p2.rx.tick(p2.t0 + HOLD);
        assert_eq!(
            tags(p2.rx.accept(Kind::Reliable, a, f(2), p2.t0 + HOLD)),
            vec![2]
        );
    }
}
