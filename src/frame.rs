// SPDX-License-Identifier: AGPL-3.0-only
//! MAVLink frame scanning.
//!
//! The bridge forwards frames as the exact bytes it received. It never
//! decodes and re-encodes a frame on the forwarding path, so MAVLink 2
//! signatures, extension fields and messages from dialects it does not know
//! arrive unchanged. Decoding happens only on a copy, to read the target
//! system and component for routing.

use mavlink::dialects::ardupilotmega::MavMessage;
use mavlink::{MavlinkVersion, Message};

/// Start byte of a MAVLink 1 frame.
pub const STX_V1: u8 = 0xFE;
/// Start byte of a MAVLink 2 frame.
pub const STX_V2: u8 = 0xFD;
/// MAVLink 2 incompatibility flag: the frame carries a 13-byte signature.
pub const IFLAG_SIGNED: u8 = 0x01;
/// Length of a MAVLink 2 signature block.
pub const SIGNATURE_LEN: usize = 13;
/// Largest possible frame: v2 header (10) + payload (255) + CRC (2) + signature (13).
pub const MAX_FRAME_LEN: usize = 10 + 255 + 2 + SIGNATURE_LEN;

/// Protocol version of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Version {
    /// MAVLink 1.
    V1,
    /// MAVLink 2.
    V2,
}

/// One complete MAVLink frame and the header fields the bridge routes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The frame exactly as it arrived, start byte through CRC (and signature).
    pub bytes: Vec<u8>,
    /// Protocol version.
    pub version: Version,
    /// Message id.
    pub msgid: u32,
    /// Sender system id.
    pub sysid: u8,
    /// Sender component id.
    pub compid: u8,
    /// Sequence number.
    pub seq: u8,
    /// Whether a MAVLink 2 signature is attached.
    pub signed: bool,
    /// Whether the message id is in the bundled dialect and the CRC verified.
    pub known: bool,
}

impl Frame {
    fn header_len(&self) -> usize {
        match self.version {
            Version::V1 => 6,
            Version::V2 => 10,
        }
    }

    /// The payload bytes (possibly truncated, as MAVLink 2 allows).
    pub fn payload(&self) -> &[u8] {
        let start = self.header_len();
        let len = self.bytes[1] as usize;
        &self.bytes[start..start + len]
    }

    /// Target system and component, when the message has them.
    ///
    /// Returns `(0, 0)` (broadcast) for messages without target fields and for
    /// message ids outside the bundled dialect.
    pub fn target(&self) -> (u8, u8) {
        if !self.known {
            return (0, 0);
        }
        let version = match self.version {
            Version::V1 => MavlinkVersion::V1,
            Version::V2 => MavlinkVersion::V2,
        };
        match MavMessage::parse(version, self.msgid, self.payload()) {
            Ok(msg) => (
                msg.target_system_id().unwrap_or(0),
                msg.target_component_id().unwrap_or(0),
            ),
            Err(_) => (0, 0),
        }
    }
}

/// CRC-16/MCRF4XX as MAVLink uses it.
pub fn crc_accumulate(mut crc: u16, byte: u8) -> u16 {
    let mut tmp = byte ^ (crc as u8);
    tmp ^= tmp << 4;
    crc = (crc >> 8) ^ ((tmp as u16) << 8) ^ ((tmp as u16) << 3) ^ ((tmp as u16) >> 4);
    crc
}

/// Computes the MAVLink checksum over `data` (everything after the start
/// byte, through the payload) followed by `crc_extra`.
pub fn checksum(data: &[u8], crc_extra: u8) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for b in data {
        crc = crc_accumulate(crc, *b);
    }
    crc_accumulate(crc, crc_extra)
}

/// CRC_EXTRA for a message id in the bundled dialect, or `None` if unknown.
pub fn crc_extra(msgid: u32) -> Option<u8> {
    MavMessage::default_message_from_id(msgid).map(|_| MavMessage::extra_crc(msgid))
}

/// Looks up a message id by its MAVLink name (for configuration).
pub fn message_id_from_name(name: &str) -> Option<u32> {
    MavMessage::message_id_from_name(name)
}

/// What the scanner does with frames whose message id it does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownPolicy {
    /// Forward them without a CRC check (the CRC needs the message definition).
    Forward,
    /// Drop them.
    Drop,
}

/// Counters a scanner keeps.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanStats {
    /// Complete frames returned.
    pub frames: u64,
    /// Frames whose CRC did not verify.
    pub crc_errors: u64,
    /// Bytes skipped while looking for a start byte.
    pub skipped_bytes: u64,
    /// Frames dropped because their message id is unknown and policy says drop.
    pub unknown_dropped: u64,
}

/// Cuts a byte stream (serial, TCP) or a datagram into MAVLink frames.
#[derive(Debug)]
pub struct Scanner {
    buf: Vec<u8>,
    unknown: UnknownPolicy,
    /// Counters.
    pub stats: ScanStats,
}

enum Inner {
    /// A frame that checks out starts at this offset.
    Verified(usize),
    /// One might, once more bytes arrive.
    Pending,
    /// None does.
    None,
}

enum Step {
    NeedMore,
    Skip(usize),
    BadCrc,
    Frame(Frame, usize),
}

impl Scanner {
    /// A scanner with an empty buffer.
    pub fn new(unknown: UnknownPolicy) -> Self {
        Self {
            buf: Vec::with_capacity(2 * MAX_FRAME_LEN),
            unknown,
            stats: ScanStats::default(),
        }
    }

    /// Feeds bytes and returns every frame they complete, in order.
    pub fn push(&mut self, data: &[u8]) -> Vec<Frame> {
        self.scan(data, false)
    }

    fn scan(&mut self, data: &[u8], last: bool) -> Vec<Frame> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < self.buf.len() {
            match Self::step(&self.buf[pos..], last) {
                // Nothing more will come, so a frame cut short is noise:
                // look for the next start byte after it.
                Step::NeedMore if last => {
                    pos += 1;
                    self.stats.skipped_bytes += 1;
                }
                Step::NeedMore => break,
                Step::Skip(n) => {
                    pos += n;
                    self.stats.skipped_bytes += n as u64;
                }
                Step::BadCrc => {
                    pos += 1;
                    self.stats.crc_errors += 1;
                }
                Step::Frame(frame, n) => {
                    pos += n;
                    if frame.known || self.unknown == UnknownPolicy::Forward {
                        self.stats.frames += 1;
                        out.push(frame);
                    } else {
                        self.stats.unknown_dropped += 1;
                    }
                }
            }
        }
        self.buf.drain(..pos);
        // Never hold more than one maximal frame of unparsed bytes.
        if self.buf.len() > 4 * MAX_FRAME_LEN {
            let excess = self.buf.len() - MAX_FRAME_LEN;
            self.buf.drain(..excess);
            self.stats.skipped_bytes += excess as u64;
        }
        out
    }

    /// Like [`Scanner::push`] for a datagram: anything left over is discarded,
    /// because a frame never spans two datagrams.
    pub fn push_datagram(&mut self, data: &[u8]) -> Vec<Frame> {
        let frames = self.scan(data, true);
        self.stats.skipped_bytes += self.buf.len() as u64;
        self.buf.clear();
        frames
    }

    /// One step of scanning at the start of `buf`. `last` says no more
    /// bytes will follow (a datagram, or one frame from the mesh).
    fn step(buf: &[u8], last: bool) -> Step {
        // A frame whose message id the dialect does not know has no CRC to
        // check, so a start byte in line noise followed by such an id looks
        // like one and would swallow up to 280 bytes, real frames included.
        // If a frame that does check out starts inside it, the "unknown
        // frame" was noise: resume at the real one. If one may start inside
        // it but is not complete yet, wait for more bytes (at most one more
        // frame's worth) before deciding.
        match Self::candidate(buf) {
            Step::Frame(frame, n) if !frame.known => match Self::inner(buf, n, last) {
                Inner::Verified(k) => Step::Skip(k),
                Inner::Pending if !last => Step::NeedMore,
                _ => Step::Frame(frame, n),
            },
            Step::NeedMore if !last && Self::unknown_header(buf) => {
                match Self::inner(buf, buf.len(), last) {
                    Inner::Verified(k) => Step::Skip(k),
                    _ => Step::NeedMore,
                }
            }
            other => other,
        }
    }

    /// Whether `buf` starts with a complete header naming a message id the
    /// dialect does not know.
    fn unknown_header(buf: &[u8]) -> bool {
        let msgid = match buf.first() {
            Some(&STX_V2) if buf.len() >= 10 => {
                buf[7] as u32 | (buf[8] as u32) << 8 | (buf[9] as u32) << 16
            }
            Some(&STX_V1) if buf.len() >= 6 => buf[5] as u32,
            _ => return false,
        };
        crc_extra(msgid).is_none()
    }

    /// Looks for a frame that checks out starting at offsets 1 to `end` - 1.
    fn inner(buf: &[u8], end: usize, last: bool) -> Inner {
        let mut pending = false;
        for k in 1..end.min(buf.len()) {
            if buf[k] != STX_V1 && buf[k] != STX_V2 {
                continue;
            }
            match Self::candidate(&buf[k..]) {
                Step::Frame(f, _) if f.known => return Inner::Verified(k),
                Step::NeedMore if !last && !Self::unknown_header(&buf[k..]) => pending = true,
                _ => {}
            }
        }
        if pending {
            Inner::Pending
        } else {
            Inner::None
        }
    }

    fn candidate(buf: &[u8]) -> Step {
        let Some(start) = buf.iter().position(|b| *b == STX_V1 || *b == STX_V2) else {
            return if buf.is_empty() {
                Step::NeedMore
            } else {
                Step::Skip(buf.len())
            };
        };
        if start > 0 {
            return Step::Skip(start);
        }
        match buf[0] {
            STX_V2 => {
                if buf.len() < 10 {
                    return Step::NeedMore;
                }
                let len = buf[1] as usize;
                let iflags = buf[2];
                if iflags & !IFLAG_SIGNED != 0 {
                    // An incompatibility flag this implementation does not
                    // know: the frame must not be processed (MAVLink spec).
                    return Step::Skip(1);
                }
                let signed = iflags & IFLAG_SIGNED != 0;
                let total = 10 + len + 2 + if signed { SIGNATURE_LEN } else { 0 };
                if buf.len() < total {
                    return Step::NeedMore;
                }
                let msgid = buf[7] as u32 | (buf[8] as u32) << 8 | (buf[9] as u32) << 16;
                let crc_rx = u16::from_le_bytes([buf[10 + len], buf[11 + len]]);
                let known = match crc_extra(msgid) {
                    Some(extra) => {
                        if checksum(&buf[1..10 + len], extra) != crc_rx {
                            return Step::BadCrc;
                        }
                        true
                    }
                    None => false,
                };
                Step::Frame(
                    Frame {
                        bytes: buf[..total].to_vec(),
                        version: Version::V2,
                        msgid,
                        sysid: buf[5],
                        compid: buf[6],
                        seq: buf[4],
                        signed,
                        known,
                    },
                    total,
                )
            }
            _ => {
                if buf.len() < 6 {
                    return Step::NeedMore;
                }
                let len = buf[1] as usize;
                let total = 6 + len + 2;
                if buf.len() < total {
                    return Step::NeedMore;
                }
                let msgid = buf[5] as u32;
                let crc_rx = u16::from_le_bytes([buf[6 + len], buf[7 + len]]);
                let known = match crc_extra(msgid) {
                    Some(extra) => {
                        if checksum(&buf[1..6 + len], extra) != crc_rx {
                            return Step::BadCrc;
                        }
                        true
                    }
                    None => false,
                };
                Step::Frame(
                    Frame {
                        bytes: buf[..total].to_vec(),
                        version: Version::V1,
                        msgid,
                        sysid: buf[3],
                        compid: buf[4],
                        seq: buf[2],
                        signed: false,
                        known,
                    },
                    total,
                )
            }
        }
    }
}

/// Parses exactly one frame from `bytes` (as carried inside a mesh batch).
/// Returns `None` if `bytes` is not exactly one well-formed frame.
pub fn parse_one(bytes: &[u8]) -> Option<Frame> {
    match Scanner::step(bytes, true) {
        Step::Frame(frame, n) if n == bytes.len() => Some(frame),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mavlink::dialects::ardupilotmega as apm;
    use mavlink::MavHeader;

    pub fn encode(msg: &MavMessage, sysid: u8, compid: u8, seq: u8, v: MavlinkVersion) -> Vec<u8> {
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

    pub fn heartbeat() -> MavMessage {
        MavMessage::HEARTBEAT(apm::HEARTBEAT_DATA::default())
    }

    pub fn command_long(target_system: u8, target_component: u8) -> MavMessage {
        MavMessage::COMMAND_LONG(apm::COMMAND_LONG_DATA {
            target_system,
            target_component,
            command: apm::MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
            param1: 1.0,
            ..Default::default()
        })
    }

    #[test]
    fn v2_round_trip_and_fields() {
        let bytes = encode(&command_long(1, 1), 255, 190, 7, MavlinkVersion::V2);
        let mut s = Scanner::new(UnknownPolicy::Forward);
        let frames = s.push(&bytes);
        assert_eq!(frames.len(), 1);
        let f = &frames[0];
        assert_eq!(f.bytes, bytes);
        assert_eq!(f.version, Version::V2);
        assert_eq!(f.msgid, 76);
        assert_eq!((f.sysid, f.compid, f.seq), (255, 190, 7));
        assert!(f.known);
        assert_eq!(f.target(), (1, 1));
    }

    #[test]
    fn v1_round_trip() {
        let bytes = encode(&heartbeat(), 1, 1, 3, MavlinkVersion::V1);
        let frames = Scanner::new(UnknownPolicy::Forward).push(&bytes);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].version, Version::V1);
        assert_eq!(frames[0].bytes, bytes);
        assert_eq!(frames[0].target(), (0, 0));
    }

    #[test]
    fn split_reads_and_garbage_resync() {
        let a = encode(&heartbeat(), 1, 1, 0, MavlinkVersion::V2);
        let b = encode(&command_long(2, 0), 255, 0, 1, MavlinkVersion::V2);
        let mut stream = vec![0x00, 0x11, 0xFD, 0x03]; // garbage, including a fake start byte
        stream.extend_from_slice(&a);
        stream.extend_from_slice(&[0x55; 5]);
        stream.extend_from_slice(&b);
        let mut s = Scanner::new(UnknownPolicy::Forward);
        let mut got = Vec::new();
        for chunk in stream.chunks(3) {
            got.extend(s.push(chunk));
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].bytes, a);
        assert_eq!(got[1].bytes, b);
        assert!(s.stats.skipped_bytes > 0);
    }

    #[test]
    fn corrupt_crc_is_dropped() {
        let mut a = encode(&heartbeat(), 1, 1, 0, MavlinkVersion::V2);
        let n = a.len();
        a[n - 1] ^= 0xFF;
        let mut s = Scanner::new(UnknownPolicy::Forward);
        assert!(s.push_datagram(&a).is_empty());
        assert_eq!(s.stats.crc_errors, 1);
    }

    #[test]
    fn signed_frame_passes_through_unchanged() {
        // Build a v2 frame, set the signed flag, recompute the CRC and append
        // a 13-byte signature. The scanner must return identical bytes; it
        // does not verify signatures (that is the endpoints' job) and must
        // never strip them.
        let mut a = encode(&heartbeat(), 1, 1, 9, MavlinkVersion::V2);
        a[2] |= IFLAG_SIGNED;
        let len = a[1] as usize;
        let crc = checksum(&a[1..10 + len], crc_extra(0).unwrap());
        a[10 + len..12 + len].copy_from_slice(&crc.to_le_bytes());
        a.extend_from_slice(&[0x01, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 1, 2, 3, 4, 5, 6]);
        let frames = Scanner::new(UnknownPolicy::Forward).push(&a);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].signed);
        assert_eq!(frames[0].bytes, a);
        assert_eq!(parse_one(&a).unwrap().bytes, a);
    }

    #[test]
    fn unknown_message_policy() {
        // msgid 0xABCDE is not in the dialect.
        let mut f = vec![STX_V2, 2, 0, 0, 0, 1, 1, 0xDE, 0xBC, 0x0A, 9, 9, 0x12, 0x34];
        let fwd = Scanner::new(UnknownPolicy::Forward).push(&f);
        assert_eq!(fwd.len(), 1);
        assert!(!fwd[0].known);
        assert_eq!(fwd[0].target(), (0, 0));
        let mut drop = Scanner::new(UnknownPolicy::Drop);
        assert!(drop.push(&f).is_empty());
        assert_eq!(drop.stats.unknown_dropped, 1);
        f.push(0);
        assert!(
            parse_one(&f).is_none(),
            "trailing byte is not exactly one frame"
        );
    }

    #[test]
    fn truncated_v2_payload_still_yields_target() {
        // MAVLink 2 trims trailing zero bytes; target fields must still decode.
        let bytes = encode(&command_long(3, 0), 255, 0, 0, MavlinkVersion::V2);
        let f = parse_one(&bytes).unwrap();
        assert!(f.payload().len() < 33);
        assert_eq!(f.target(), (3, 0));
    }

    #[test]
    fn unknown_incompat_flag_is_refused() {
        let mut a = encode(&heartbeat(), 1, 1, 0, MavlinkVersion::V2);
        a[2] = 0x02;
        assert!(Scanner::new(UnknownPolicy::Forward)
            .push_datagram(&a)
            .is_empty());
    }

    #[test]
    fn name_lookup() {
        assert_eq!(message_id_from_name("ATTITUDE"), Some(30));
        assert_eq!(message_id_from_name("NOT_A_MESSAGE"), None);
    }
}
