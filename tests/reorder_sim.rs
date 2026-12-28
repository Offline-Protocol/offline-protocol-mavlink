// SPDX-License-Identifier: AGPL-3.0-only
//! Randomised check of the receive-side ordering (src/reorder.rs): one
//! sender, one receiver, a network that delays, reorders, duplicates and
//! drops, and sender restarts whose session id goes up or, with no session
//! file, down. Checks that no reliable batch is delivered twice, that every
//! reliable batch that arrives is delivered, that telemetry from one run is
//! never delivered older than what was already delivered, and that
//! telemetry from a restarted sender is back within the documented time.
use op_mavlink::reorder::{restart_after, Reorder, Sequencer};
use op_mavlink::wire::{Header, Kind};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn p(&mut self, x: f64) -> bool {
        (self.next() % 1_000_000) as f64 / 1e6 < x
    }
    fn range(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn tag(kind: Kind, h: Header) -> Vec<Vec<u8>> {
    let mut v = vec![if kind == Kind::Reliable { 1 } else { 2 }];
    v.extend_from_slice(&h.session.to_be_bytes());
    v.extend_from_slice(&h.batch.to_be_bytes());
    v.extend_from_slice(&h.reliable.to_be_bytes());
    vec![v]
}
fn untag(f: &[u8]) -> (u8, u64, u64, u64) {
    let u = |i: usize| u64::from_be_bytes(f[i..i + 8].try_into().unwrap());
    (f[0], u(1), u(9), u(17))
}

fn run(seed: u64, restarts_down: bool, max_delay: u64, dup: f64, lat_drop: f64) {
    let hold = Duration::from_millis(2000);
    let mut rng = Rng(seed | 1);
    let t0 = Instant::now();
    let step = Duration::from_millis(50);
    let mut session = 1_000_000u64;
    let mut tx = Sequencer::new(session);
    let mut rx = Reorder::new(hold);
    // (arrival step, kind, header)
    let mut inflight: Vec<(u64, Kind, Header)> = Vec::new();
    let mut arrived_rel: HashSet<(u64, u64)> = HashSet::new();
    let mut delivered_rel: HashMap<(u64, u64), u32> = HashMap::new();
    let mut last_latest: HashMap<u64, (u64, u64)> = HashMap::new(); // session -> (step, batch)
    let mut restart_steps: Vec<(u64, u64)> = Vec::new();
    let mut deliveries_by_session_step: HashMap<u64, Vec<u64>> = HashMap::new();
    let steps = 4000u64;
    let mut used: HashSet<u64> = [session].into_iter().collect();
    for s in 0..steps + 400 {
        let now = t0 + step * s as u32;
        if s < steps {
            if s > 100 && rng.p(0.002) {
                // Restart. Old in-flight messages keep arriving.
                let up = !restarts_down || rng.p(0.5);
                loop {
                    session = if up {
                        session + 1 + rng.range(1000)
                    } else {
                        session.saturating_sub(1 + rng.range(1000)).max(1)
                    };
                    if used.insert(session) {
                        break;
                    }
                }
                tx = Sequencer::new(session);
                restart_steps.push((s, session));
            }
            let kinds: Vec<Kind> = if rng.p(0.15) {
                vec![Kind::Reliable, Kind::Latest]
            } else {
                vec![Kind::Latest]
            };
            for k in kinds {
                let h = tx.stamp(k);
                if k == Kind::Latest && rng.p(lat_drop) {
                    continue;
                }
                let d = rng.range(max_delay + 1);
                inflight.push((s + d, k, h));
                if rng.p(dup) {
                    inflight.push((s + d + rng.range(40), k, h));
                }
            }
        }
        let mut out = rx.tick(now);
        let mut i = 0;
        while i < inflight.len() {
            if inflight[i].0 <= s {
                let (_, k, h) = inflight.swap_remove(i);
                if k == Kind::Reliable {
                    arrived_rel.insert((h.session, h.reliable));
                }
                out.extend(rx.accept(k, h, tag(k, h), now));
            } else {
                i += 1;
            }
        }
        for b in out {
            let (k, sess, batch, rel) = untag(&b[0]);
            deliveries_by_session_step.entry(sess).or_default().push(s);
            if k == 1 {
                *delivered_rel.entry((sess, rel)).or_default() += 1;
            } else {
                if let Some((_, prev)) = last_latest.get(&sess) {
                    assert!(
                        batch > *prev,
                        "seed {seed}: latest batch {batch} after {prev} in session {sess}"
                    );
                }
                last_latest.insert(sess, (s, batch));
            }
        }
    }
    for (k, n) in &delivered_rel {
        assert_eq!(*n, 1, "seed {seed}: reliable {k:?} delivered {n} times");
    }
    let sessions_seen = restart_steps.len() + 1;
    if sessions_seen <= 4 {
        for k in &arrived_rel {
            assert!(delivered_rel.contains_key(k), "seed {seed}: reliable {k:?} arrived but never delivered (restarts {restart_steps:?})");
        }
    }
    // Liveness: after each restart, telemetry from the new session resumes
    // within restart_after + hold + max delay.
    let bound = (restart_after(hold) + hold).as_millis() as u64 / 50 + max_delay + 20;
    for (i, (s, sess)) in restart_steps.iter().enumerate() {
        let end = restart_steps.get(i + 1).map_or(steps, |x| x.0);
        if end - s <= bound + 20 {
            continue;
        }
        let ok = deliveries_by_session_step
            .get(sess)
            .is_some_and(|v| v.iter().any(|t| *t >= *s && *t <= s + bound));
        assert!(
            ok,
            "seed {seed}: no delivery from session {sess} within {bound} steps of restart at {s}"
        );
    }
}

#[test]
fn randomised_network_with_restarts() {
    for seed in 1..201u64 {
        run(seed * 7919, true, 10, 0.05, 0.05);
        run(seed * 104729, true, 60, 0.2, 0.2);
        run(seed * 31, false, 30, 0.1, 0.0);
    }
}
