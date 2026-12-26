//! How far a peer's clock is ahead of this bridge's.
//!
//! The SDK puts the expiry of a message (`expires_at_ms`) on the frame as a
//! wall-clock time from the sender's clock, and the recipient drops the
//! frame on arrival if that time has passed by its own clock, with no
//! allowance for skew. So if the receiving bridge's clock is ahead of the
//! sender's by more than the expiry (15 s for commands, 3 s for relayed
//! telemetry), every reliable message is dropped as soon as it arrives. That
//! is easy to hit on a companion computer with no real-time clock and no
//! network time.
//!
//! A receiver that is behind is not a problem (it keeps the message a little
//! longer, and the sender stops resending at the expiry by its own clock).
//! So the sender estimates how far ahead each peer's clock is and adds that
//! to the expiry it stamps. The estimate comes from the `sent_ms` stamp on
//! the batches the peer sends: `sent_ms - now` is the peer's lead minus the
//! time the batch took, so the largest value seen recently is the closest to
//! the true lead (a delayed or stored batch only gives a smaller one).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Samples older than this are forgotten.
pub const WINDOW: Duration = Duration::from_secs(60);

/// Largest correction applied, so a peer with a wildly wrong clock cannot
/// make this bridge keep resending a message for days.
pub const MAX_AHEAD_MS: u64 = 24 * 3600 * 1000;

/// Offsets smaller than this are not worth a warning.
pub const WARN_MS: i64 = 2_000;

/// How long after the first sample from a peer's run the estimate is
/// trusted enough to warn about. Right after a restart the first batches are
/// often ones the SDK held, which make the peer look further behind than it
/// is.
pub const SETTLE: Duration = Duration::from_secs(5);

/// Per-peer clock estimate.
#[derive(Debug, Default)]
pub struct PeerClock {
    /// One entry per second: when, and the largest `sent - now` in it.
    buckets: VecDeque<(Instant, i64)>,
    /// The estimate when the samples ran out, kept until new ones arrive.
    last: Option<i64>,
    session: Option<u64>,
    since: Option<Instant>,
}

impl PeerClock {
    /// Records a batch from the peer's current run (`session`) stamped
    /// `peer_sent_ms`, received at `my_now_ms` by this bridge's clock.
    pub fn sample(&mut self, session: u64, peer_sent_ms: u64, my_now_ms: u64, now: Instant) {
        if peer_sent_ms == 0 {
            return;
        }
        if self.session != Some(session) {
            // A restarted peer may have a different clock.
            self.buckets.clear();
            self.last = None;
            self.session = Some(session);
            self.since = Some(now);
        }
        let v = peer_sent_ms as i64 - my_now_ms as i64;
        match self.buckets.back_mut() {
            Some((t, m)) if now.duration_since(*t) < Duration::from_secs(1) => *m = (*m).max(v),
            _ => self.buckets.push_back((now, v)),
        }
        self.prune(now);
    }

    fn prune(&mut self, now: Instant) {
        let before = self.buckets.iter().map(|(_, v)| *v).max();
        while self
            .buckets
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > WINDOW)
        {
            self.buckets.pop_front();
        }
        if self.buckets.is_empty() && before.is_some() {
            self.last = before;
        }
    }

    /// The peer's estimated lead over this bridge's clock in ms (negative
    /// if it is behind), if any batch carried a clock.
    pub fn ahead_ms(&mut self, now: Instant) -> Option<i64> {
        self.prune(now);
        self.buckets.iter().map(|(_, v)| *v).max().or(self.last)
    }

    /// Whether samples have been arriving from the peer's current run for
    /// at least [`SETTLE`].
    pub fn settled(&self, now: Instant) -> bool {
        self.since.is_some_and(|t| now.duration_since(t) >= SETTLE)
    }

    /// What to add to an expiry for this peer: its lead, if it is ahead.
    pub fn expiry_allowance_ms(&mut self, now: Instant) -> u64 {
        self.ahead_ms(now)
            .map_or(0, |v| (v.max(0) as u64).min(MAX_AHEAD_MS))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_largest_recent_lead_is_the_estimate() {
        let t0 = Instant::now();
        let mut c = PeerClock::default();
        assert_eq!(c.ahead_ms(t0), None);
        assert!(!c.settled(t0));
        assert_eq!(c.expiry_allowance_ms(t0), 0);
        // Peer 120 s ahead; batches take 5 to 50 ms.
        for (i, delay) in [50u64, 5, 20, 3000, 10].iter().enumerate() {
            let my_now = 1_000_000 + i as u64 * 1000;
            c.sample(
                1,
                my_now + 120_000 - delay,
                my_now,
                t0 + Duration::from_secs(i as u64),
            );
        }
        assert_eq!(c.ahead_ms(t0 + Duration::from_secs(5)), Some(120_000 - 5));
        assert!(!c.settled(t0 + Duration::from_secs(4)));
        assert!(c.settled(t0 + SETTLE));
        assert_eq!(
            c.expiry_allowance_ms(t0 + Duration::from_secs(5)),
            120_000 - 5
        );
    }

    #[test]
    fn a_peer_behind_needs_no_allowance() {
        let t0 = Instant::now();
        let mut c = PeerClock::default();
        c.sample(1, 1_000_000 - 90_000, 1_000_000, t0);
        assert_eq!(c.ahead_ms(t0), Some(-90_000));
        assert_eq!(c.expiry_allowance_ms(t0), 0);
    }

    #[test]
    fn old_samples_age_out_and_a_restart_resets() {
        let t0 = Instant::now();
        let mut c = PeerClock::default();
        c.sample(1, 1_100_000, 1_000_000, t0);
        c.sample(1, 1_000_500, 1_000_000, t0 + Duration::from_secs(30));
        // The 100 s lead is older than the window now; the newer one wins.
        assert_eq!(c.ahead_ms(t0 + WINDOW + Duration::from_secs(1)), Some(500));
        // With no samples at all, the last estimate is kept.
        assert_eq!(c.ahead_ms(t0 + WINDOW * 3), Some(500));
        // A stored batch from long ago gives a small value and changes
        // nothing while a larger recent one exists.
        let t1 = t0 + WINDOW * 3;
        c.sample(1, 1_000_400, 1_000_000, t1);
        c.sample(
            1,
            1_000_000 - 600_000,
            1_000_000,
            t1 + Duration::from_secs(2),
        );
        assert_eq!(c.ahead_ms(t1 + Duration::from_secs(2)), Some(400));
        // A new run of the peer starts over.
        c.sample(2, 1_000_000 - 5_000, 1_000_000, t1 + Duration::from_secs(3));
        assert_eq!(c.ahead_ms(t1 + Duration::from_secs(3)), Some(-5_000));
        // Version 1 batches carry no clock.
        c.sample(2, 0, 1_000_000, t1 + Duration::from_secs(4));
        assert_eq!(c.ahead_ms(t1 + Duration::from_secs(4)), Some(-5_000));
    }

    #[test]
    fn the_allowance_is_capped() {
        let t0 = Instant::now();
        let mut c = PeerClock::default();
        c.sample(1, u64::MAX / 4, 1_000, t0);
        assert_eq!(c.expiry_allowance_ms(t0), MAX_AHEAD_MS);
    }
}
