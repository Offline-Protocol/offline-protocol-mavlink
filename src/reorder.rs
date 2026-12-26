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
//!   after it was skipped is still delivered: a late command is better than a
//!   lost one.
//! - A latest batch is delivered only if every reliable batch sent before it
//!   has been delivered and no newer batch has been. Otherwise it is stale
//!   and dropped. Latest-class traffic is replaced by the next value anyway.
//! - A new sender session (the sender restarted) resets the state. Batches
//!   from an older session are treated as late.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use crate::wire::{Header, Kind};

/// Most reliable batches held per peer while waiting for a gap to fill.
pub const MAX_HELD: usize = 256;

/// Most skipped reliable indices remembered per peer, so that a batch that
/// turns up late is delivered once and its copies are recognised.
pub const MAX_SKIPPED: usize = 1024;

/// Sender side: stamps ordering counters on outgoing batches for one peer.
#[derive(Debug, Clone)]
pub struct Sequencer {
    session: u64,
    next_batch: u64,
    next_reliable: u64,
}

impl Sequencer {
    /// A sequencer for a bridge that started at `session` (ms since epoch).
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
    /// Reliable batches delivered after their place was skipped.
    pub late: u64,
    /// Latest batches dropped because something newer was already delivered
    /// or an earlier reliable batch was still missing.
    pub stale: u64,
    /// Batches that had already been delivered.
    pub repeated: u64,
}

struct Held {
    batch: u64,
    frames: Vec<Vec<u8>>,
}

/// Receiver side: orders batches from one peer.
pub struct Reorder {
    hold: Duration,
    session: Option<u64>,
    next_reliable: u64,
    last_batch: Option<u64>,
    held: BTreeMap<u64, Held>,
    skipped: BTreeSet<u64>,
    gap_since: Option<Instant>,
    /// Counters.
    pub stats: ReorderStats,
}

impl Reorder {
    /// A receiver that waits at most `hold` for a missing reliable batch.
    pub fn new(hold: Duration) -> Self {
        Self {
            hold,
            session: None,
            next_reliable: 0,
            last_batch: None,
            held: BTreeMap::new(),
            skipped: BTreeSet::new(),
            gap_since: None,
            stats: ReorderStats::default(),
        }
    }

    /// Number of reliable batches waiting for an earlier one.
    pub fn held_len(&self) -> usize {
        self.held.len()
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
        match self.session {
            Some(s) if h.session < s => {
                // From before the sender restarted.
                if kind == Kind::Reliable {
                    self.stats.late += 1;
                    out.push(frames);
                } else {
                    self.stats.stale += 1;
                }
                return out;
            }
            Some(s) if h.session == s => {}
            _ => {
                // First batch from this peer, or the peer restarted: start
                // from wherever this batch says the sender is.
                self.session = Some(h.session);
                self.next_reliable = h.reliable;
                self.last_batch = None;
                self.held.clear();
                self.skipped.clear();
                self.gap_since = None;
            }
        }
        match kind {
            Kind::Reliable => {
                if h.reliable < self.next_reliable {
                    if self.skipped.remove(&h.reliable) {
                        self.stats.late += 1;
                        self.note_batch(h.batch);
                        out.push(frames);
                    } else {
                        self.stats.repeated += 1;
                    }
                } else if self.held.contains_key(&h.reliable) {
                    self.stats.repeated += 1;
                } else if h.reliable == self.next_reliable {
                    self.note_batch(h.batch);
                    self.next_reliable += 1;
                    out.push(frames);
                    self.drain(&mut out);
                    self.gap_since = if self.held.is_empty() {
                        None
                    } else {
                        Some(now)
                    };
                } else {
                    self.stats.held += 1;
                    self.held.insert(
                        h.reliable,
                        Held {
                            batch: h.batch,
                            frames,
                        },
                    );
                    self.gap_since.get_or_insert(now);
                    if self.held.len() > MAX_HELD {
                        self.skip(&mut out, now);
                    }
                }
            }
            Kind::Latest => {
                if self.last_batch == Some(h.batch) {
                    self.stats.repeated += 1;
                    return out;
                }
                let newer_seen = self.last_batch.is_some_and(|b| h.batch < b);
                if h.reliable > self.next_reliable || newer_seen {
                    self.stats.stale += 1;
                } else {
                    self.note_batch(h.batch);
                    out.push(frames);
                }
            }
        }
        out
    }

    /// Gives up on a gap that has been open longer than the hold time;
    /// returns batches now ready.
    pub fn tick(&mut self, now: Instant) -> Vec<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        if self
            .gap_since
            .is_some_and(|t| now.duration_since(t) >= self.hold)
        {
            self.skip(&mut out, now);
        }
        out
    }

    fn skip(&mut self, out: &mut Vec<Vec<Vec<u8>>>, now: Instant) {
        if let Some((&first, _)) = self.held.iter().next() {
            self.stats.skipped += 1;
            let from = self
                .next_reliable
                .max(first.saturating_sub(MAX_SKIPPED as u64));
            self.skipped.extend(from..first);
            while self.skipped.len() > MAX_SKIPPED {
                self.skipped.pop_first();
            }
            self.next_reliable = first;
            self.drain(out);
        }
        self.gap_since = if self.held.is_empty() {
            None
        } else {
            Some(now)
        };
    }

    fn drain(&mut self, out: &mut Vec<Vec<Vec<u8>>>) {
        while let Some(h) = self.held.remove(&self.next_reliable) {
            self.note_batch(h.batch);
            self.next_reliable += 1;
            out.push(h.frames);
        }
    }

    fn note_batch(&mut self, batch: u64) {
        self.last_batch = Some(self.last_batch.map_or(batch, |b| b.max(batch)));
    }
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
}
