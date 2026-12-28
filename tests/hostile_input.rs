// SPDX-License-Identifier: AGPL-3.0-only
//! Hostile and malformed input for every parser the bridge runs on bytes it
//! did not produce: the MAVLink frame scanner (serial, TCP and UDP
//! endpoints), the batch codec (what arrives from the mesh), the receive
//! side ordering state (headers from a peer), the outbound scheduler, the
//! duplicate filter, and the configuration loader.
//!
//! The cases are generated from a fixed seed, so a failure reproduces. Set
//! `OP_FUZZ_CASES` to a larger number to run longer (the CI default is the
//! number in each test).

use std::time::{Duration, Instant};

use mavlink::dialects::ardupilotmega::MavMessage;
use mavlink::{MavHeader, MavlinkVersion, Message};

use op_mavlink::config::Config;
use op_mavlink::frame::{
    checksum, crc_extra, parse_one, Frame, Scanner, UnknownPolicy, Version, IFLAG_SIGNED,
    MAX_FRAME_LEN, SIGNATURE_LEN, STX_V1, STX_V2,
};
use op_mavlink::policy::{LatestKey, Policy};
use op_mavlink::reorder::{Reorder, MAX_HELD};
use op_mavlink::router::{Dedup, Origin, Router, Source};
use op_mavlink::scheduler::{Limits, PeerQueue};
use op_mavlink::wire::{self, Header, Kind};

/// xorshift64*: small, deterministic, good enough to drive test cases.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    /// A byte biased toward the values parsers care about.
    fn hostile_byte(&mut self) -> u8 {
        match self.below(10) {
            0 => STX_V2,
            1 => STX_V1,
            2 => 0x00,
            3 => 0xFF,
            4 => 0x01,
            _ => self.byte(),
        }
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.hostile_byte()).collect()
    }
}

fn cases(default: usize) -> usize {
    std::env::var("OP_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn encode(msg: &MavMessage, sysid: u8, compid: u8, seq: u8, v: MavlinkVersion) -> Vec<u8> {
    let mut out = Vec::new();
    let header = MavHeader {
        system_id: sysid.into(),
        component_id: compid,
        sequence: seq,
    };
    match v {
        MavlinkVersion::V2 => mavlink::write_v2_msg(&mut out, header, msg).unwrap(),
        MavlinkVersion::V1 => mavlink::write_v1_msg(&mut out, header, msg).unwrap(),
    };
    out
}

/// Every message id in the bundled dialect, encoded as a valid frame (v2,
/// and v1 for ids below 256), with a signed variant of some.
fn corpus() -> Vec<Vec<u8>> {
    let mut rng = Rng::new(7);
    let mut out = Vec::new();
    for id in 0..=u16::MAX as u32 {
        let Some(msg) = MavMessage::default_message_from_id(id) else {
            continue;
        };
        out.push(encode(
            &msg,
            rng.byte(),
            rng.byte(),
            rng.byte(),
            MavlinkVersion::V2,
        ));
        if id < 256 {
            out.push(encode(
                &msg,
                rng.byte(),
                rng.byte(),
                rng.byte(),
                MavlinkVersion::V1,
            ));
        }
        if id % 3 == 0 {
            out.push(sign(encode(
                &msg,
                rng.byte(),
                rng.byte(),
                rng.byte(),
                MavlinkVersion::V2,
            )));
        }
    }
    assert!(out.len() > 300, "the dialect has hundreds of messages");
    out
}

/// Sets the signed flag on a v2 frame, fixes its CRC and appends a
/// signature block (not a valid signature: the bridge never checks them).
fn sign(mut f: Vec<u8>) -> Vec<u8> {
    f[2] |= IFLAG_SIGNED;
    let len = f[1] as usize;
    let msgid = f[7] as u32 | (f[8] as u32) << 8 | (f[9] as u32) << 16;
    let crc = checksum(&f[1..10 + len], crc_extra(msgid).unwrap());
    f[10 + len..12 + len].copy_from_slice(&crc.to_le_bytes());
    f.extend_from_slice(&[7u8; SIGNATURE_LEN]);
    f
}

/// What must hold for every frame any scanner returns.
fn check_frame(f: &Frame, policy: &Policy) {
    let header = match f.version {
        Version::V1 => 6,
        Version::V2 => 10,
    };
    assert!(f.bytes.len() <= MAX_FRAME_LEN);
    assert_eq!(
        f.bytes[0],
        if f.version == Version::V1 {
            STX_V1
        } else {
            STX_V2
        }
    );
    let sig = if f.signed { SIGNATURE_LEN } else { 0 };
    assert_eq!(f.bytes.len(), header + f.bytes[1] as usize + 2 + sig);
    // The forwarding path re-parses what crossed the mesh: it must accept
    // exactly what the scanner produced, and the same way.
    let again = parse_one(&f.bytes).expect("a scanned frame parses again");
    assert_eq!(&again, f);
    if f.known {
        let extra = crc_extra(f.msgid).expect("known ids have a CRC_EXTRA");
        let len = f.bytes[1] as usize;
        let crc = u16::from_le_bytes([f.bytes[header + len], f.bytes[header + len + 1]]);
        assert_eq!(checksum(&f.bytes[1..header + len], extra), crc);
    }
    // Everything the bridge does with a frame on the way through.
    let _ = f.target();
    let _ = f.payload();
    let _ = LatestKey::of(f);
    let _ = policy.class_of(f);
}

fn feed_chunked(rng: &mut Rng, s: &mut Scanner, data: &[u8]) -> Vec<Frame> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let cap = if rng.chance(20) { 4 } else { 600 };
        let n = 1 + rng.below(cap);
        let end = (i + n).min(data.len());
        out.extend(s.push(&data[i..end]));
        i = end;
    }
    out
}

#[test]
fn scanner_survives_random_bytes() {
    let mut rng = Rng::new(0x5eed_0001);
    let policy = Policy::new(2.0, 1.0, true);
    let mut total = 0usize;
    for _ in 0..cases(20_000) {
        let len = rng.below(1500);
        let data = rng.bytes(len);
        let unknown = if rng.chance(50) {
            UnknownPolicy::Forward
        } else {
            UnknownPolicy::Drop
        };
        let mut stream = Scanner::new(unknown);
        for f in feed_chunked(&mut rng, &mut stream, &data) {
            check_frame(&f, &policy);
            total += 1;
        }
        let mut dgram = Scanner::new(unknown);
        for f in dgram.push_datagram(&data) {
            check_frame(&f, &policy);
        }
        let _ = parse_one(&data);
    }
    // Random bytes do produce frames now and then (unknown ids need no CRC).
    assert!(total > 0);
}

/// Valid frames of every message in the dialect, mutated: bit flips, bytes
/// inserted, deleted or overwritten, truncation, frames spliced together.
#[test]
fn scanner_survives_mutated_frames() {
    let corpus = corpus();
    let mut rng = Rng::new(0x5eed_0002);
    let policy = Policy::new(2.0, 1.0, true);
    for _ in 0..cases(30_000) {
        let mut data = Vec::new();
        for _ in 0..1 + rng.below(4) {
            data.extend_from_slice(&corpus[rng.below(corpus.len())]);
        }
        for _ in 0..1 + rng.below(6) {
            if data.is_empty() {
                break;
            }
            let at = rng.below(data.len());
            match rng.below(6) {
                0 => data[at] ^= 1 << rng.below(8),
                1 => data.insert(at, rng.hostile_byte()),
                2 => {
                    data.remove(at);
                }
                3 => data[at] = rng.hostile_byte(),
                4 => data.truncate(at),
                _ => {
                    let other = &corpus[rng.below(corpus.len())];
                    let cut = rng.below(other.len());
                    data.splice(at..at, other[..cut].iter().copied());
                }
            }
        }
        let mut s = Scanner::new(UnknownPolicy::Forward);
        for f in feed_chunked(&mut rng, &mut s, &data) {
            check_frame(&f, &policy);
        }
        for f in Scanner::new(UnknownPolicy::Drop).push_datagram(&data) {
            check_frame(&f, &policy);
            assert!(f.known);
        }
    }
}

/// Valid frames separated by noise that contains no start byte come out
/// complete, unchanged and in order, however the stream is cut into reads.
#[test]
fn scanner_recovers_every_frame_from_clean_noise() {
    let corpus = corpus();
    let mut rng = Rng::new(0x5eed_0003);
    for _ in 0..cases(3_000) {
        let mut data = Vec::new();
        let mut want = Vec::new();
        for _ in 0..1 + rng.below(8) {
            for _ in 0..rng.below(40) {
                let b = rng.byte();
                if b != STX_V1 && b != STX_V2 {
                    data.push(b);
                }
            }
            let f = corpus[rng.below(corpus.len())].clone();
            data.extend_from_slice(&f);
            want.push(f);
        }
        let mut s = Scanner::new(UnknownPolicy::Forward);
        let got: Vec<Vec<u8>> = feed_chunked(&mut rng, &mut s, &data)
            .into_iter()
            .map(|f| f.bytes)
            .collect();
        assert_eq!(got, want);
    }
}

/// Line noise on a serial link (a flight controller booting, a loose
/// connector) can contain a byte that looks like a start byte followed by a
/// message id the dialect does not know. Such a frame cannot be checked (its
/// CRC needs the message definition), but it must not swallow the real,
/// checkable frames that follow it.
#[test]
fn a_false_start_in_noise_does_not_swallow_the_next_frames() {
    let ack = MavMessage::COMMAND_ACK(mavlink::dialects::ardupilotmega::COMMAND_ACK_DATA {
        command: mavlink::dialects::ardupilotmega::MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
        result: mavlink::dialects::ardupilotmega::MavResult::MAV_RESULT_ACCEPTED,
    });
    let hb = MavMessage::HEARTBEAT(Default::default());
    let unknown_v1 = (0u8..=255)
        .find(|id| crc_extra(*id as u32).is_none())
        .expect("some v1 message id is not in the dialect");
    let mut rng = Rng::new(0x5eed_0004);
    let mut lost = 0;
    let trials = cases(2_000);
    for i in 0..trials {
        let real = [
            encode(&ack, 1, 1, i as u8, MavlinkVersion::V2),
            encode(&hb, 1, 1, (i as u8).wrapping_add(1), MavlinkVersion::V2),
        ];
        // Noise: a v1 start byte, a length long enough to cover the real
        // frames, then an unknown message id; or the v2 equivalent.
        let mut noise = if rng.chance(50) {
            vec![
                STX_V1,
                40 + rng.below(200) as u8,
                rng.byte(),
                rng.byte(),
                rng.byte(),
                unknown_v1,
            ]
        } else {
            vec![
                STX_V2,
                40 + rng.below(200) as u8,
                0,
                0,
                rng.byte(),
                rng.byte(),
                rng.byte(),
                0x10,
                0x27,
                0x0F,
            ]
        };
        noise.extend((0..rng.below(8)).map(|_| rng.byte() & 0x7F));
        let mut data = noise;
        for f in &real {
            data.extend_from_slice(f);
        }
        // More traffic after, as on a live link.
        data.extend_from_slice(&encode(&hb, 1, 1, 200, MavlinkVersion::V2));
        let mut s = Scanner::new(UnknownPolicy::Forward);
        let got: Vec<Vec<u8>> = s.push(&data).into_iter().map(|f| f.bytes).collect();
        for f in &real {
            if !got.contains(f) {
                lost += 1;
            }
        }
    }
    assert_eq!(
        lost, 0,
        "{lost} valid frames swallowed by a false start in {trials} trials"
    );
}

/// The same with plain random noise, as a serial line produces: bursts of
/// random bytes between valid frames. Almost every valid frame must come
/// through (a frame can still be lost when noise happens to form a frame
/// whose CRC checks out, or when the noise is not complete in the buffer).
#[test]
fn random_line_noise_loses_almost_no_frames() {
    let corpus = corpus();
    let mut rng = Rng::new(0x5eed_000b);
    let (mut sent, mut lost) = (0usize, 0usize);
    for _ in 0..cases(4_000) {
        let mut data = Vec::new();
        let mut want = Vec::new();
        for _ in 0..8 {
            let n = rng.below(64);
            data.extend((0..n).map(|_| rng.byte()));
            // Checkable frames only: unknown ids cannot be told from noise.
            let f = corpus[rng.below(corpus.len())].clone();
            data.extend_from_slice(&f);
            want.push(f);
        }
        // The link carries on afterwards (a frame's worth of bytes and more),
        // which settles any frame still waiting for bytes.
        for _ in 0..20 {
            data.extend_from_slice(&corpus[0]);
        }
        let mut s = Scanner::new(UnknownPolicy::Forward);
        let got: Vec<Vec<u8>> = feed_chunked(&mut rng, &mut s, &data)
            .into_iter()
            .map(|f| f.bytes)
            .collect();
        for f in &want {
            sent += 1;
            if !got.contains(f) {
                lost += 1;
            }
        }
    }
    let rate = lost as f64 / sent as f64;
    eprintln!(
        "line noise: {lost} of {sent} valid frames lost ({:.3}%)",
        rate * 100.0
    );
    assert!(
        rate < 0.002,
        "{lost} of {sent} valid frames lost to line noise"
    );
}

#[test]
fn wire_codec_survives_hostile_batches() {
    let corpus = corpus();
    let mut rng = Rng::new(0x5eed_0005);
    let b64 = |raw: &[u8]| {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(raw)
    };
    for _ in 0..cases(30_000) {
        let frames: Vec<Vec<u8>> = (0..rng.below(6))
            .map(|_| corpus[rng.below(corpus.len())].clone())
            .collect();
        let header = Header {
            session: rng.next(),
            batch: rng.next(),
            reliable: rng.next(),
            sent_ms: rng.next(),
        };
        let kind = if rng.chance(50) {
            Kind::Reliable
        } else {
            Kind::Latest
        };
        let good = wire::encode(kind, header, &frames);
        assert_eq!(wire::decode(&good).unwrap(), (kind, header, frames.clone()));
        // Mutate the text, or the bytes under the base64.
        let content = match rng.below(4) {
            0 => {
                let mut s = good.into_bytes();
                for _ in 0..1 + rng.below(4) {
                    let at = rng.below(s.len());
                    let alphabet = b"ABCxyz019+/=:!\0\xC3";
                    s[at] = alphabet[rng.below(alphabet.len())];
                }
                String::from_utf8_lossy(&s).into_owned()
            }
            1 => {
                let mut raw = vec![rng.below(4) as u8];
                let n = rng.below(200);
                raw.extend(rng.bytes(n));
                format!("{}{}", wire::PREFIX, b64(&raw))
            }
            2 => {
                let mut raw = vec![kind as u8];
                raw.extend(rng.bytes(32));
                for f in &frames {
                    let len = if rng.chance(30) {
                        rng.next() as u16
                    } else {
                        f.len() as u16
                    };
                    raw.extend_from_slice(&len.to_be_bytes());
                    raw.extend_from_slice(f);
                }
                raw.truncate(rng.below(raw.len() + 1));
                let prefix = if rng.chance(50) {
                    wire::PREFIX
                } else {
                    wire::PREFIX_V1
                };
                format!("{prefix}{}", b64(&raw))
            }
            _ => {
                let n = rng.below(300);
                String::from_utf8_lossy(&rng.bytes(n)).into_owned()
            }
        };
        if let Ok((_, _, frames)) = wire::decode(&content) {
            for f in frames {
                assert!(!f.is_empty());
                // What the receiving bridge does next.
                if let Some(frame) = parse_one(&f) {
                    let _ = frame.target();
                }
            }
        }
    }
}

/// A peer (a bug in another version, or a peer that holds an allowed
/// identity) sends batches with arbitrary counters. The receiver must not
/// panic or grow without bound, and every batch it delivers must be one it
/// was given.
#[test]
fn reorder_survives_hostile_headers() {
    let mut rng = Rng::new(0x5eed_0006);
    let edge = [0u64, 1, 2, u64::MAX, u64::MAX - 1, u64::MAX / 2, 1 << 32];
    for _ in 0..cases(3_000) {
        let mut r = Reorder::new(Duration::from_millis(rng.below(3000) as u64));
        let mut now = Instant::now();
        let mut given = 0u64;
        let mut delivered = 0u64;
        for _ in 0..rng.below(300) {
            let pick = |rng: &mut Rng| {
                if rng.chance(25) {
                    edge[rng.below(edge.len())]
                } else {
                    rng.below(64) as u64
                }
            };
            let h = Header {
                session: pick(&mut rng),
                batch: pick(&mut rng),
                reliable: pick(&mut rng),
                sent_ms: rng.next(),
            };
            let kind = if rng.chance(50) {
                Kind::Reliable
            } else {
                Kind::Latest
            };
            given += 1;
            let tag = given.to_be_bytes().to_vec();
            for b in r.accept(kind, h, vec![tag], now) {
                assert_eq!(b.len(), 1);
                let n = u64::from_be_bytes(b[0].clone().try_into().unwrap());
                assert!(n >= 1 && n <= given, "delivered a batch it was never given");
                delivered += 1;
            }
            now += Duration::from_millis(rng.below(1500) as u64);
            delivered += r.tick(now).len() as u64;
            assert!(r.held_len() <= MAX_HELD + 1);
        }
        assert!(delivered <= given);
    }
}

/// A batch far ahead of the others is held; then the sender restarts. The
/// receiver must move on at once, not walk every index in between.
#[test]
fn a_restart_with_a_batch_held_far_ahead_is_quick() {
    let mut r = Reorder::new(Duration::from_secs(2));
    let now = Instant::now();
    let h = |session, batch, reliable| Header {
        session,
        batch,
        reliable,
        sent_ms: 0,
    };
    assert_eq!(
        r.accept(Kind::Reliable, h(10, 0, 0), vec![vec![1]], now)
            .len(),
        1
    );
    // Held: index 1 has not arrived.
    assert!(r
        .accept(Kind::Reliable, h(10, 5, 1 << 40), vec![vec![2]], now)
        .is_empty());
    let started = std::time::Instant::now();
    let out = r.accept(Kind::Reliable, h(11, 0, 0), vec![vec![3]], now);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(out, vec![vec![vec![2]], vec![vec![3]]]);
    // The held batch is not delivered again if it turns up once more.
    assert!(r
        .accept(Kind::Reliable, h(10, 5, 1 << 40), vec![vec![2]], now)
        .is_empty());
}

/// Random traffic through the outbound scheduler: nothing is invented,
/// reliable frames leave once each and in order, whatever the budget.
#[test]
fn scheduler_survives_random_traffic() {
    let corpus = corpus();
    let mut rng = Rng::new(0x5eed_0007);
    let policy = Policy::new(2.0, 1.0, true);
    for _ in 0..cases(400) {
        let limits = Limits {
            bytes_per_sec: 256 + rng.below(40_000) as u64,
            max_batch_bytes: MAX_FRAME_LEN + rng.below(4000),
            reliable_cap: 1 + rng.below(64),
            max_age: Duration::from_millis(rng.below(5000) as u64),
        };
        let mut now = Instant::now();
        let mut q = PeerQueue::new(limits, now);
        let mut reliable_sent: Vec<Vec<u8>> = Vec::new();
        let mut reliable_out: Vec<Vec<u8>> = Vec::new();
        let mut serial = 0u32;
        for _ in 0..200 {
            for _ in 0..rng.below(30) {
                let mut f = corpus[rng.below(corpus.len())].clone();
                if rng.chance(20) {
                    serial += 1;
                    // Tag reliable frames so order can be checked.
                    f.extend_from_slice(&serial.to_be_bytes());
                    q.push_reliable(f.clone(), rng.chance(50));
                    reliable_sent.push(f);
                } else if let Some(frame) = parse_one(&f) {
                    q.push_latest(LatestKey::of(&frame), f, now);
                }
            }
            now += Duration::from_millis(rng.below(200) as u64);
            for b in q.poll(now, &policy) {
                let size: usize = b.frames.iter().map(|f| f.len() + 2).sum();
                assert!(size <= limits.max_batch_bytes || b.frames.len() == 1);
                assert!(!b.frames.is_empty());
                if b.kind == Kind::Reliable {
                    reliable_out.extend(b.frames);
                }
            }
            assert_eq!(q.reliable_len(), 0, "reliable frames are always taken");
        }
        // Overflow drops the oldest, so what left is an in-order subsequence.
        let mut it = reliable_sent.iter();
        for f in &reliable_out {
            assert!(
                it.any(|s| s == f),
                "a reliable frame left out of order or twice"
            );
        }
    }
}

/// With the budget used up by a flood of telemetry, a command still leaves
/// on the very next flush.
#[test]
fn a_command_leaves_on_the_next_flush_during_a_telemetry_flood() {
    let mut rng = Rng::new(0x5eed_0008);
    let policy = Policy::new(50.0, 1.0, true);
    let t0 = Instant::now();
    let mut q = PeerQueue::new(
        Limits {
            bytes_per_sec: 2_000,
            max_batch_bytes: 2048,
            reliable_cap: 1024,
            max_age: Duration::from_secs(3),
        },
        t0,
    );
    let attitude = MavMessage::default_message_from_id(30).unwrap();
    let cmd = MavMessage::default_message_from_id(76).unwrap();
    let mut now = t0;
    for step in 0..400u32 {
        // 2,000 telemetry frames per 50 ms flush from 250 senders.
        for _ in 0..2000 {
            let f = encode(
                &attitude,
                rng.byte(),
                rng.byte(),
                rng.byte(),
                MavlinkVersion::V2,
            );
            let frame = parse_one(&f).unwrap();
            q.push_latest(LatestKey::of(&frame), f, now);
        }
        let c = encode(&cmd, 255, 190, step as u8, MavlinkVersion::V2);
        q.push_reliable(c.clone(), true);
        now += Duration::from_millis(50);
        let out = q.poll(now, &policy);
        let reliable: Vec<&Vec<u8>> = out
            .iter()
            .filter(|b| b.kind == Kind::Reliable)
            .flat_map(|b| b.frames.iter())
            .collect();
        assert_eq!(
            reliable,
            vec![&c],
            "flush {step}: the command did not leave"
        );
        assert!(q.tokens() >= -2_000.0);
        // Telemetry waiting is bounded by what can arrive within max_age.
        assert!(q.latest_len() <= 65_536);
    }
}

/// The duplicate and echo filter sees every frame a local endpoint sends.
/// Its cost per frame must not grow with the number of frames in its
/// window, or a fast local link (thousands of frames a second) stalls the
/// bridge.
#[test]
fn dedup_cost_does_not_grow_with_the_window() {
    let window = Duration::from_millis(1_000);
    let mut d = Dedup::new(window);
    let t0 = Instant::now();
    let n = 200_000u64;
    let started = std::time::Instant::now();
    for i in 0..n {
        // 50,000 distinct frames a second of simulated time.
        let now = t0 + Duration::from_micros(i * 20);
        let bytes = i.to_le_bytes();
        assert_eq!(d.check(&bytes, now), None);
        d.remember(&bytes, Origin::SentToMesh, now);
    }
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(10),
        "200,000 frames at 50,000/s took {took:?} in the duplicate filter"
    );
}

/// The filter's answers are unchanged: a frame is a duplicate within the
/// window of its latest sighting, and is forgotten after it.
#[test]
fn dedup_remembers_the_latest_sighting() {
    let w = Duration::from_millis(1_000);
    let mut d = Dedup::new(w);
    let t0 = Instant::now();
    d.remember(b"a", Origin::SentToMesh, t0);
    d.remember(b"b", Origin::FromMesh, t0 + Duration::from_millis(100));
    // "a" seen again later: it lives until a full window after that.
    d.remember(b"a", Origin::FromMesh, t0 + Duration::from_millis(900));
    let t = t0 + Duration::from_millis(1_500);
    assert_eq!(d.check(b"a", t), Some(Origin::FromMesh));
    assert_eq!(d.check(b"b", t), None);
    assert_eq!(d.check(b"a", t0 + Duration::from_millis(1_950)), None);
    // Random sightings against a simple model.
    let mut rng = Rng::new(0x5eed_0009);
    let mut d = Dedup::new(w);
    let mut model: std::collections::HashMap<u8, (Instant, Origin)> = Default::default();
    let mut now = t0;
    for _ in 0..cases(50_000) {
        now += Duration::from_millis(rng.below(40) as u64);
        let k = rng.byte() % 64;
        let want = model
            .get(&k)
            .filter(|(at, _)| now.saturating_duration_since(*at) <= w)
            .map(|(_, o)| *o);
        assert_eq!(d.check(&[k], now), want);
        if rng.chance(50) {
            let o = if rng.chance(50) {
                Origin::SentToMesh
            } else {
                Origin::FromMesh
            };
            d.remember(&[k], o, now);
            model.insert(k, (now, o));
        }
    }
}

const GOOD_CONFIG: &str = r#"
[node]
name = "air"
data_dir = "/tmp/x"

[mesh]
listen = "0.0.0.0:14600"
allow = ["off1abc"]

[[mesh.peers]]
host = "10.0.0.2:14600"
address = "off1def"

[[endpoint]]
type = "udp-server"
listen = "127.0.0.1:14550"

[[endpoint]]
type = "serial"
device = "/dev/ttyAMA0"
baud = 921600

[traffic]
max_bytes_per_sec = 8000
rates = { ATTITUDE = 4, "33" = 1 }
classes = { PARAM_VALUE = "latest", MANUAL_CONTROL = "reliable" }
"#;

/// Mutated configuration text is refused with an error, never a panic.
#[test]
fn config_parser_survives_mutated_text() {
    assert!(Config::parse(GOOD_CONFIG).is_ok());
    let mut rng = Rng::new(0x5eed_000a);
    let tokens: &[&str] = &[
        "=",
        "[",
        "]",
        "[[",
        "]]",
        "\"",
        "\n",
        "-1",
        "0",
        "1e400",
        "nan",
        "inf",
        "-inf",
        "18446744073709551615",
        "99999999999999999999",
        "true",
        "\"\"",
        "{",
        "}",
        ",",
        "\u{0}",
        "é",
        "[traffic]",
        "[mesh]",
        "type = \"tcp-client\"",
        "listen = \"::1:0\"",
    ];
    for _ in 0..cases(20_000) {
        let mut s: Vec<char> = GOOD_CONFIG.chars().collect();
        for _ in 0..1 + rng.below(4) {
            let at = rng.below(s.len() + 1);
            match rng.below(3) {
                0 => {
                    let t = tokens[rng.below(tokens.len())];
                    for (i, c) in t.chars().enumerate() {
                        s.insert(at + i, c);
                    }
                }
                1 => {
                    if at < s.len() {
                        s.remove(at);
                    }
                }
                _ => {
                    let end = (at + rng.below(30)).min(s.len());
                    s.drain(at..end);
                }
            }
        }
        let text: String = s.into_iter().collect();
        if let Ok(c) = Config::parse(&text) {
            let _ = c.policy();
            let _ = c.allowed_addresses();
            let _ = c.relay_addresses();
        }
    }
}

/// Values that parse but would leave the bridge broken in a way that is hard
/// to see from the outside are refused when the file is loaded, with the
/// option named in the error.
#[test]
fn broken_edge_case_configs_are_refused() {
    let base = |mesh: &str, endpoints: &str, traffic: &str| {
        format!(
            "[node]\nname = \"n\"\ndata_dir = \"/tmp/n\"\n[mesh]\nallow = [\"off1abc\"]\n{mesh}\n{endpoints}\n[traffic]\n{traffic}\n"
        )
    };
    let ep = "[[endpoint]]\ntype = \"udp-server\"\nlisten = \"127.0.0.1:14550\"";
    let big = i64::MAX;
    let cases: Vec<(String, &str)> = vec![
        // 0 keeps only the last command of each flush: the rest vanish.
        (
            base("", ep, "reliable_queue_frames = 0"),
            "reliable_queue_frames",
        ),
        // 0 drops every telemetry value before it can be sent.
        (
            base("", ep, "telemetry_max_age_ms = 0"),
            "telemetry_max_age_ms",
        ),
        // 0 turns off echo suppression, so a router that echoes frames
        // back makes them loop between the bridges.
        (base("", ep, "dedup_window_ms = 0"), "dedup_window_ms"),
        // Expiries past the clock's range wrap to the past: every command
        // is dropped as expired.
        (
            base("", ep, &format!("command_ttl_ms = {big}")),
            "command_ttl_ms",
        ),
        (
            base("", ep, &format!("telemetry_ttl_ms = {big}")),
            "telemetry_ttl_ms",
        ),
        (
            base("", ep, &format!("telemetry_max_age_ms = {big}")),
            "telemetry_max_age_ms",
        ),
        // Gaps never skipped: one lost batch holds every later command.
        (
            base("", ep, &format!("reorder_hold_ms = {big}")),
            "reorder_hold_ms",
        ),
        (
            base("", ep, &format!("dedup_window_ms = {big}")),
            "dedup_window_ms",
        ),
        (
            base("", ep, &format!("stats_interval_s = {big}")),
            "stats_interval_s",
        ),
        // No stream can ever open.
        (base("max_streams = 0", ep, ""), "max_streams"),
        // Rates that are not numbers.
        (base("", ep, "heartbeat_rate_hz = nan"), "heartbeat_rate_hz"),
        (base("", ep, "default_rate_hz = -1.0"), "default_rate_hz"),
        (base("", ep, "default_rate_hz = inf"), "default_rate_hz"),
        (base("", ep, "rates = { ATTITUDE = nan }"), "rates"),
        (base("", ep, "rates = { ATTITUDE = -2 }"), "rates"),
        // MAVLink message ids are 24 bits.
        (base("", ep, "rates = { \"16777216\" = 1 }"), "16777216"),
        (
            base("", ep, "classes = { \"99999999\" = \"drop\" }"),
            "99999999",
        ),
        // A serial port at 0 baud never opens.
        (
            base(
                "",
                "[[endpoint]]\ntype = \"serial\"\ndevice = \"/dev/ttyS0\"\nbaud = 0",
                "",
            ),
            "baud",
        ),
        // Two endpoints on one port: the second retries the bind forever.
        (base("", &format!("{ep}\n{ep}"), ""), "127.0.0.1:14550"),
        (
            base(
                "listen = \"127.0.0.1:14600\"",
                "[[endpoint]]\ntype = \"tcp-server\"\nlisten = \"127.0.0.1:14600\"",
                "",
            ),
            "127.0.0.1:14600",
        ),
    ];
    for (text, want) in &cases {
        match Config::parse(text) {
            Ok(_) => {
                panic!("accepted a broken configuration (expected an error about {want}):\n{text}")
            }
            Err(e) => {
                let msg = format!("{e:#}");
                assert!(
                    msg.contains(want),
                    "error for {want} does not name it: {msg}"
                );
            }
        }
    }
    // Their sensible neighbours are still fine.
    for traffic in [
        "reliable_queue_frames = 1",
        "telemetry_max_age_ms = 100",
        "dedup_window_ms = 100",
        "command_ttl_ms = 86400000",
        "reorder_hold_ms = 0",
        "reorder_hold_ms = 60000",
        "heartbeat_rate_hz = 0",
        "rates = { ATTITUDE = 0, \"16777215\" = 1 }",
        "stats_interval_s = 0",
    ] {
        let text = base("", ep, traffic);
        assert!(
            Config::parse(&text).is_ok(),
            "refused a valid configuration: {traffic}"
        );
    }
    // UDP and TCP may share a port number.
    let both = base(
        "",
        "[[endpoint]]\ntype = \"udp-server\"\nlisten = \"127.0.0.1:5760\"\n[[endpoint]]\ntype = \"tcp-server\"\nlisten = \"127.0.0.1:5760\"",
        "",
    );
    assert!(Config::parse(&both).is_ok());
}

/// Line noise on a serial link, or random datagrams, parse as frames with
/// message ids outside the dialect (no CRC can be checked for those) and
/// random system ids. None of them may move a route: if one claiming system
/// 1 taught the ground bridge that the vehicle lives on a local endpoint,
/// every command for the vehicle would stay on the ground side.
#[test]
fn line_noise_does_not_move_routes() {
    let mut rng = Rng::new(0x6e6f_6973_6521);
    let now = Instant::now();
    let mut r = Router::new(Duration::from_secs(60), true);
    let vehicle = Source::Peer("off1air".to_string());
    // The vehicle (1) and the ground station (255) are known.
    r.learn(1, 1, &vehicle, now);
    r.learn(255, 190, &Source::Endpoint(0), now);
    let mut s = Scanner::new(UnknownPolicy::Forward);
    let mut claimed = [0usize; 256];
    for _ in 0..cases(2000) {
        let mut d = vec![0u8; 1 + rng.below(4096)];
        for b in d.iter_mut() {
            *b = rng.byte();
        }
        for f in s.push_datagram(&d) {
            claimed[f.sysid as usize] += 1;
            r.learn_frame(&f, &Source::Endpoint(1), now);
        }
    }
    assert!(
        claimed[1] > 0 && claimed[255] > 0,
        "the noise should claim systems 1 and 255 at least once ({} and {})",
        claimed[1],
        claimed[255]
    );
    // A command from the ground station to the vehicle still crosses the mesh.
    let t = r.route(&Source::Endpoint(0), (1, 1), &[0, 1], now);
    assert!(t.to_mesh, "command for the vehicle kept local: {t:?}");
    assert_eq!(t.peers, Some(vec!["off1air".to_string()]));
    assert!(t.endpoints.is_empty(), "command offered locally: {t:?}");
    // An acknowledgement from the vehicle reaches the ground station only.
    let t = r.route(&vehicle, (255, 190), &[0, 1], now);
    assert_eq!(t.endpoints, vec![0]);
}

/// Line noise and random datagrams parse as frames with message ids outside
/// the dialect and random sender ids, so each one is a new telemetry key. A
/// steady stream of them must neither grow the latest-value table without
/// bound nor take the budget from the real telemetry.
#[test]
fn noise_cannot_crowd_out_real_telemetry() {
    let mut rng = Rng::new(0x6e6f_6973_6522);
    let policy = Policy::new(2.0, 1.0, true);
    let limits = Limits {
        bytes_per_sec: 16_000,
        max_batch_bytes: 4096,
        reliable_cap: 1000,
        max_age: Duration::from_secs(3),
    };
    let attitude = encode(
        &MavMessage::ATTITUDE(Default::default()),
        1,
        1,
        0,
        MavlinkVersion::V2,
    );
    let att_frame = parse_one(&attitude).expect("attitude parses");
    let t0 = Instant::now();
    let mut q = PeerQueue::new(limits, t0);
    let mut attitude_out = 0usize;
    let mut most_waiting = 0usize;
    // 10 s of flushes every 20 ms, 200 noise frames (10,000 a second) and
    // one ATTITUDE per flush.
    for step in 0..500u64 {
        let now = t0 + Duration::from_millis(step * 20);
        for _ in 0..200 {
            let len = rng.below(40);
            let msgid = 0x00F0_0000 + rng.below(0x1_0000) as u32;
            let mut f = vec![STX_V2, len as u8, 0, 0, 0, rng.byte(), rng.byte()];
            f.extend_from_slice(&msgid.to_le_bytes()[..3]);
            for _ in 0..len + 2 {
                f.push(rng.byte());
            }
            let frame = parse_one(&f).expect("noise frame parses");
            assert!(!frame.known);
            q.push_latest(LatestKey::of(&frame), f, now);
        }
        q.push_latest(LatestKey::of(&att_frame), attitude.clone(), now);
        most_waiting = most_waiting.max(q.latest_len());
        for b in q.poll(now, &policy) {
            attitude_out += b.frames.iter().filter(|f| **f == attitude).count();
        }
    }
    assert!(
        most_waiting <= 4096,
        "{most_waiting} telemetry values waiting at once"
    );
    // 2 Hz for 10 s.
    assert!(
        attitude_out >= 18,
        "only {attitude_out} ATTITUDE frames left in 10 s (2 Hz owed)"
    );
}
