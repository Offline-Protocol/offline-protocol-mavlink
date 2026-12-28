// SPDX-License-Identifier: AGPL-3.0-only
//! How a batch of MAVLink frames travels inside one SDK message.
//!
//! The SDK's message content is text, so a batch is `opmav2:` followed by
//! standard base64 of:
//!
//! ```text
//! kind      u8      1 = reliable, 2 = latest
//! session   u64 BE  sender's run id; a higher value means it restarted
//!                   (see crate::reorder::next_session)
//! batch     u64 BE  per-peer batch counter, every batch
//! reliable  u64 BE  reliable batches: this batch's index among reliable
//!                   batches; latest batches: how many reliable batches were
//!                   sent before this one
//! sent_ms   u64 BE  sender's wall clock when the batch was handed to the
//!                   SDK, ms since the Unix epoch (see crate::clock)
//! frames    repeated: len u16 BE, then len bytes (one whole MAVLink frame)
//! ```
//!
//! Version 1 (`opmav1:`, op-mavlink 0.1.0) is the same without `sent_ms`.
//! It is still read; it is no longer written, so 0.1.0 bridges ignore what
//! 0.1.1 sends.
//!
//! Frames are the exact bytes read from the local endpoint. The counters let
//! the receiver put batches back in the order they were sent, which signed
//! MAVLink needs (see [`crate::reorder`]).

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

/// Prefix of every batch this bridge sends.
pub const PREFIX: &str = "opmav2:";

/// Prefix of batches from op-mavlink 0.1.0, still read.
pub const PREFIX_V1: &str = "opmav1:";

/// Whether SDK message content is one of this bridge's batches.
pub fn is_ours(content: &str) -> bool {
    content.starts_with(PREFIX) || content.starts_with(PREFIX_V1)
}

/// Batch kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Reliable-class frames.
    Reliable = 1,
    /// Latest-class frames.
    Latest = 2,
}

/// Ordering counters carried by every batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Header {
    /// Sender run id, higher for each run (see [`crate::reorder::next_session`]).
    pub session: u64,
    /// Per-peer batch counter.
    pub batch: u64,
    /// Reliable index (reliable batches) or reliable batches sent before
    /// this one (latest batches).
    pub reliable: u64,
    /// Sender's wall clock at send, ms since the Unix epoch; 0 if unknown
    /// (version 1 batches).
    pub sent_ms: u64,
}

const HEADER_LEN_V1: usize = 1 + 8 * 3;
const HEADER_LEN: usize = 1 + 8 * 4;

/// Encodes frames into SDK message content.
pub fn encode(kind: Kind, header: Header, frames: &[Vec<u8>]) -> String {
    let mut raw =
        Vec::with_capacity(HEADER_LEN + frames.iter().map(|f| f.len() + 2).sum::<usize>());
    raw.push(kind as u8);
    raw.extend_from_slice(&header.session.to_be_bytes());
    raw.extend_from_slice(&header.batch.to_be_bytes());
    raw.extend_from_slice(&header.reliable.to_be_bytes());
    raw.extend_from_slice(&header.sent_ms.to_be_bytes());
    for f in frames {
        debug_assert!(f.len() <= u16::MAX as usize);
        raw.extend_from_slice(&(f.len() as u16).to_be_bytes());
        raw.extend_from_slice(f);
    }
    let mut out = String::with_capacity(PREFIX.len() + raw.len() * 4 / 3 + 4);
    out.push_str(PREFIX);
    STANDARD.encode_string(&raw, &mut out);
    out
}

/// Why a batch was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// Not one of this bridge's messages.
    NotOurs,
    /// Base64 or framing is broken.
    Malformed,
}

/// A decoded batch.
pub type Batch = (Kind, Header, Vec<Vec<u8>>);

/// Decodes SDK message content into its frames.
pub fn decode(content: &str) -> Result<Batch, DecodeError> {
    let (body, header_len) = if let Some(b) = content.strip_prefix(PREFIX) {
        (b, HEADER_LEN)
    } else if let Some(b) = content.strip_prefix(PREFIX_V1) {
        (b, HEADER_LEN_V1)
    } else {
        return Err(DecodeError::NotOurs);
    };
    let raw = STANDARD.decode(body).map_err(|_| DecodeError::Malformed)?;
    if raw.len() < header_len {
        return Err(DecodeError::Malformed);
    }
    let u = |i: usize| u64::from_be_bytes(raw[i..i + 8].try_into().expect("8 bytes"));
    let header = Header {
        session: u(1),
        batch: u(9),
        reliable: u(17),
        sent_ms: if header_len == HEADER_LEN { u(25) } else { 0 },
    };
    let kind = raw[0];
    let mut rest = &raw[header_len..];
    let kind = match kind {
        1 => Kind::Reliable,
        2 => Kind::Latest,
        _ => return Err(DecodeError::Malformed),
    };
    let mut frames = Vec::new();
    while !rest.is_empty() {
        if rest.len() < 2 {
            return Err(DecodeError::Malformed);
        }
        let len = u16::from_be_bytes([rest[0], rest[1]]) as usize;
        rest = &rest[2..];
        if len == 0 || rest.len() < len {
            return Err(DecodeError::Malformed);
        }
        frames.push(rest[..len].to_vec());
        rest = &rest[len..];
    }
    Ok((kind, header, frames))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let frames = vec![vec![0xFD, 1, 2, 3], vec![0xFE; 300]];
        let h = Header {
            session: 1_700_000_000_000,
            batch: 42,
            reliable: u64::MAX - 1,
            sent_ms: 1_800_000_000_123,
        };
        let s = encode(Kind::Latest, h, &frames);
        assert!(s.starts_with(PREFIX));
        assert_eq!(decode(&s).unwrap(), (Kind::Latest, h, frames));
        let empty = encode(Kind::Reliable, Header::default(), &[]);
        assert_eq!(
            decode(&empty).unwrap(),
            (Kind::Reliable, Header::default(), vec![])
        );
    }

    #[test]
    fn refuses_foreign_and_broken() {
        assert_eq!(decode("hello"), Err(DecodeError::NotOurs));
        assert_eq!(decode("opmav1:!!!"), Err(DecodeError::Malformed));
        let with_header = |kind: u8, tail: &[u8]| {
            let mut raw = vec![kind];
            raw.extend_from_slice(&[0u8; 32]);
            raw.extend_from_slice(tail);
            format!("{PREFIX}{}", STANDARD.encode(raw))
        };
        // header cut short
        assert_eq!(
            decode(&format!("{PREFIX}{}", STANDARD.encode([1u8, 0, 0]))),
            Err(DecodeError::Malformed)
        );
        // kind 9
        assert_eq!(decode(&with_header(9, &[])), Err(DecodeError::Malformed));
        // length says 5, only 2 bytes follow
        assert_eq!(
            decode(&with_header(1, &[0, 5, 1, 2])),
            Err(DecodeError::Malformed)
        );
        // zero-length frame
        assert_eq!(
            decode(&with_header(1, &[0, 0])),
            Err(DecodeError::Malformed)
        );
    }

    #[test]
    fn reads_version_1_batches() {
        // As op-mavlink 0.1.0 wrote them: no sent_ms.
        let mut raw = vec![2u8];
        raw.extend_from_slice(&7u64.to_be_bytes());
        raw.extend_from_slice(&8u64.to_be_bytes());
        raw.extend_from_slice(&9u64.to_be_bytes());
        raw.extend_from_slice(&[0, 2, 0xFD, 1]);
        let s = format!("{PREFIX_V1}{}", STANDARD.encode(raw));
        assert!(is_ours(&s));
        let (kind, h, frames) = decode(&s).unwrap();
        assert_eq!(kind, Kind::Latest);
        assert_eq!(
            h,
            Header {
                session: 7,
                batch: 8,
                reliable: 9,
                sent_ms: 0
            }
        );
        assert_eq!(frames, vec![vec![0xFD, 1]]);
        assert!(!is_ours("opmav3:xx"));
    }
}
