// SPDX-License-Identifier: AGPL-3.0-only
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

/// Longest a reliable send waits for a newly linked peer's clock.
pub const CLOCK_WAIT: Duration = Duration::from_secs(3);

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

    /// Moves every sample by `delta_ms`: when this bridge's own wall clock
    /// jumps by `d`, every peer's lead over it changes by `-d` at once, long
    /// before the peer's next batch shows it.
    pub fn shift(&mut self, delta_ms: i64) {
        for (_, v) in self.buckets.iter_mut() {
            *v = v.saturating_add(delta_ms);
        }
        if let Some(v) = self.last.as_mut() {
            *v = v.saturating_add(delta_ms);
        }
    }

    /// What to add to an expiry for this peer: its lead, if it is ahead.
    pub fn expiry_allowance_ms(&mut self, now: Instant) -> u64 {
        self.ahead_ms(now)
            .map_or(0, |v| (v.max(0) as u64).min(MAX_AHEAD_MS))
    }
}

/// A wall clock change at least this large between two checks is a jump.
pub const JUMP_MS: i64 = 1_000;

/// Watches this bridge's own wall clock against the monotonic clock, so a
/// clock that is set (by hand, by NTP or GPS arriving late, by an RTC with
/// a flat battery) is noticed at once.
#[derive(Debug, Default)]
pub struct WallWatch {
    anchor: Option<(Instant, u64)>,
}

impl WallWatch {
    /// Returns how far the wall clock jumped since the last call, if it moved
    /// by at least [`JUMP_MS`] more or less than the monotonic clock did.
    pub fn check(&mut self, now: Instant, wall_ms: u64) -> Option<i64> {
        let jump = self.anchor.and_then(|(at, wall)| {
            let expected = wall as i64 + now.saturating_duration_since(at).as_millis() as i64;
            let d = wall_ms as i64 - expected;
            (d.abs() >= JUMP_MS).then_some(d)
        });
        self.anchor = Some((now, wall_ms));
        jump
    }
}

/// Whether reliable sends to a peer should wait for its clock: it is linked,
/// no batch from it has shown its clock yet, and it linked less than
/// [`CLOCK_WAIT`] ago. Without this, the first commands and status texts to
/// a peer whose clock is ahead by more than their expiry are dropped by the
/// peer's SDK on arrival.
pub fn wait_for_clock(linked_at: Option<Instant>, known: bool, now: Instant) -> bool {
    !known && linked_at.is_some_and(|t| now.saturating_duration_since(t) < CLOCK_WAIT)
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

    #[test]
    fn a_jump_of_our_own_clock_is_seen_and_moves_every_estimate() {
        let t0 = Instant::now();
        let mut w = WallWatch::default();
        assert_eq!(w.check(t0, 1_000_000), None);
        // Ordinary drift and scheduling noise is not a jump.
        assert_eq!(w.check(t0 + Duration::from_secs(1), 1_001_150), None);
        assert_eq!(w.check(t0 + Duration::from_secs(2), 1_002_000), None);
        // The wall clock is set back 30 s.
        let j = w.check(t0 + Duration::from_secs(3), 1_003_000 - 30_000);
        assert!(j.is_some_and(|d| (d + 30_000).abs() < 100), "{j:?}");
        // Then 10 minutes forward.
        let j = w.check(t0 + Duration::from_secs(4), 1_004_000 - 30_000 + 600_000);
        assert!(j.is_some_and(|d| (d - 600_000).abs() < 100), "{j:?}");
        assert_eq!(
            w.check(t0 + Duration::from_secs(5), 1_005_000 - 30_000 + 600_000),
            None
        );

        // A peer level with us; then our clock goes back 30 s, so the peer is
        // now 30 s ahead of us. Its next batch may be a second away, and
        // anything sent meanwhile needs the 30 s allowance already.
        let mut c = PeerClock::default();
        c.sample(1, 1_000_000, 1_000_000, t0);
        c.shift(30_000);
        assert_eq!(c.ahead_ms(t0), Some(30_000));
        assert_eq!(c.expiry_allowance_ms(t0), 30_000);
        // And the kept estimate moves too.
        let mut c = PeerClock::default();
        c.sample(1, 1_000_000, 1_000_000, t0);
        let later = t0 + WINDOW * 2;
        assert_eq!(c.ahead_ms(later), Some(0));
        c.shift(-5_000);
        assert_eq!(c.ahead_ms(later), Some(-5_000));
    }

    #[test]
    fn reliable_sends_wait_briefly_for_a_new_peers_clock() {
        let t0 = Instant::now();
        // Not linked yet: nothing to wait for (the SDK holds the message).
        assert!(!wait_for_clock(None, false, t0));
        // Linked, clock not seen yet: wait, but only for CLOCK_WAIT.
        assert!(wait_for_clock(
            Some(t0),
            false,
            t0 + Duration::from_millis(100)
        ));
        assert!(wait_for_clock(
            Some(t0),
            false,
            t0 + CLOCK_WAIT - Duration::from_millis(1)
        ));
        assert!(!wait_for_clock(Some(t0), false, t0 + CLOCK_WAIT));
        // Clock seen: never wait.
        assert!(!wait_for_clock(Some(t0), true, t0));
    }
}
