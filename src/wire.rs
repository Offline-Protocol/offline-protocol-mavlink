//! How a batch of MAVLink frames travels inside one SDK message.
//!
//! The SDK's message content is text, so a batch is `opmav1:` followed by
//! standard base64 of:
//!
//! ```text
//! kind   u8        1 = reliable, 2 = latest
//! frames repeated: len u16 big-endian, then len bytes (one whole MAVLink frame)
//! ```
//!
//! Frames are the exact bytes read from the local endpoint.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

/// Prefix of every batch this bridge sends.
pub const PREFIX: &str = "opmav1:";

/// Batch kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Reliable-class frames.
    Reliable = 1,
    /// Latest-class frames.
    Latest = 2,
}

/// Encodes frames into SDK message content.
pub fn encode(kind: Kind, frames: &[Vec<u8>]) -> String {
    let mut raw = Vec::with_capacity(1 + frames.iter().map(|f| f.len() + 2).sum::<usize>());
    raw.push(kind as u8);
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

/// Decodes SDK message content into its frames.
pub fn decode(content: &str) -> Result<(Kind, Vec<Vec<u8>>), DecodeError> {
    let body = content.strip_prefix(PREFIX).ok_or(DecodeError::NotOurs)?;
    let raw = STANDARD.decode(body).map_err(|_| DecodeError::Malformed)?;
    let (&kind, mut rest) = raw.split_first().ok_or(DecodeError::Malformed)?;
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
    Ok((kind, frames))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let frames = vec![vec![0xFD, 1, 2, 3], vec![0xFE; 300]];
        let s = encode(Kind::Latest, &frames);
        assert!(s.starts_with(PREFIX));
        assert_eq!(decode(&s).unwrap(), (Kind::Latest, frames));
        let empty = encode(Kind::Reliable, &[]);
        assert_eq!(decode(&empty).unwrap(), (Kind::Reliable, vec![]));
    }

    #[test]
    fn refuses_foreign_and_broken() {
        assert_eq!(decode("hello"), Err(DecodeError::NotOurs));
        assert_eq!(decode("opmav1:!!!"), Err(DecodeError::Malformed));
        // kind 9
        assert_eq!(
            decode(&format!("{PREFIX}{}", STANDARD.encode([9u8]))),
            Err(DecodeError::Malformed)
        );
        // length says 5, only 2 bytes follow
        let raw = [1u8, 0, 5, 1, 2];
        assert_eq!(
            decode(&format!("{PREFIX}{}", STANDARD.encode(raw))),
            Err(DecodeError::Malformed)
        );
        // zero-length frame
        let raw = [1u8, 0, 0];
        assert_eq!(
            decode(&format!("{PREFIX}{}", STANDARD.encode(raw))),
            Err(DecodeError::Malformed)
        );
    }
}
