//! Frame encode/decode.
//!
//! On-wire format (little-endian):
//! ```text
//! [len: u32][kind: u8][payload: len bytes]
//! ```
//!
//! `len` is the payload length, excluding the 5-byte header. Binary rather than
//! JSON: the event stream is a hot path, and every frame saves the quotes and
//! escaping.
//!
//! Large payloads (tool output, file contents) **do not go here** — they travel
//! through shared memory; this channel only sends handles. See
//! `docs/designs/architecture-v0.1.md` §4.4.

use std::fmt;
use std::io::{self, Read, Write};

/// Maximum payload size of a single frame.
///
/// This exists for **defense**, not to limit features: the length prefix comes
/// from the peer. Without a check, a corrupted or malicious `len` could make
/// the receiver try to allocate tens of GB.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Header length: 4-byte length + 1-byte kind.
pub const HEADER_BYTES: usize = 5;

/// Frame kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Op = 0,
    Event = 1,
}

impl FrameKind {
    fn from_u8(v: u8) -> Result<Self, FrameError> {
        match v {
            0 => Ok(FrameKind::Op),
            1 => Ok(FrameKind::Event),
            other => Err(FrameError::UnknownKind(other)),
        }
    }
}

#[derive(Debug)]
pub enum FrameError {
    /// Declared length exceeds the limit. Reported **before allocating**.
    TooLarge {
        len: usize,
        max: usize,
    },
    /// Buffer is too short for the header or the declared payload.
    Truncated {
        need: usize,
        have: usize,
    },
    /// Unknown frame-kind byte. Usually a protocol-version mismatch.
    UnknownKind(u8),
    Io(io::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::TooLarge { len, max } => {
                write!(f, "frame length {len} exceeds limit {max}")
            }
            FrameError::Truncated { need, have } => {
                write!(f, "truncated frame: need {need} bytes, have {have}")
            }
            FrameError::UnknownKind(k) => write!(f, "unknown frame kind {k}"),
            FrameError::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for FrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FrameError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for FrameError {
    fn from(e: io::Error) -> Self {
        FrameError::Io(e)
    }
}

/// Encode a payload as one frame.
pub fn encode_frame(kind: FrameKind, payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            len: payload.len(),
            max: MAX_FRAME_BYTES,
        });
    }
    let mut out = Vec::with_capacity(HEADER_BYTES + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.push(kind as u8);
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decode one frame from a buffer, returning kind and a payload slice.
pub fn decode_frame(buf: &[u8]) -> Result<(FrameKind, &[u8]), FrameError> {
    if buf.len() < HEADER_BYTES {
        return Err(FrameError::Truncated {
            need: HEADER_BYTES,
            have: buf.len(),
        });
    }
    let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            len,
            max: MAX_FRAME_BYTES,
        });
    }
    let kind = FrameKind::from_u8(buf[4])?;
    let end = HEADER_BYTES + len;
    if buf.len() < end {
        return Err(FrameError::Truncated {
            need: end,
            have: buf.len(),
        });
    }
    Ok((kind, &buf[HEADER_BYTES..end]))
}

/// Write one frame to a stream and flush.
pub fn write_frame(w: &mut impl Write, kind: FrameKind, payload: &[u8]) -> Result<(), FrameError> {
    let frame = encode_frame(kind, payload)?;
    w.write_all(&frame)?;
    w.flush()?;
    Ok(())
}

/// Read one frame from a stream.
///
/// Read the 5-byte header, validate the length, **then** allocate — never
/// pre-allocate from an unvalidated length.
pub fn read_frame(r: &mut impl Read) -> Result<(FrameKind, Vec<u8>), FrameError> {
    let mut header = [0u8; HEADER_BYTES];
    r.read_exact(&mut header)?;

    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            len,
            max: MAX_FRAME_BYTES,
        });
    }
    let kind = FrameKind::from_u8(header[4])?;

    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok((kind, payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn round_trips_through_encode_and_decode() {
        let payload = b"hello frame";
        let frame = encode_frame(FrameKind::Op, payload).unwrap();
        let (kind, back) = decode_frame(&frame).unwrap();
        assert_eq!(kind, FrameKind::Op);
        assert_eq!(back, payload);
    }

    #[test]
    fn header_layout_is_stable() {
        // Pin the wire format: little-endian length + kind byte.
        // A format change would make old and new versions silently misparse.
        let frame = encode_frame(FrameKind::Event, b"ab").unwrap();
        assert_eq!(frame.len(), HEADER_BYTES + 2);
        assert_eq!(&frame[..4], &2u32.to_le_bytes());
        assert_eq!(frame[4], 1); // Event = 1
    }

    #[test]
    fn empty_payload_is_valid() {
        let frame = encode_frame(FrameKind::Op, b"").unwrap();
        let (kind, payload) = decode_frame(&frame).unwrap();
        assert_eq!(kind, FrameKind::Op);
        assert!(payload.is_empty());
    }

    #[test]
    fn rejects_truncated_buffer() {
        let frame = encode_frame(FrameKind::Op, b"hello").unwrap();
        // Header itself is incomplete
        assert!(matches!(
            decode_frame(&frame[..3]),
            Err(FrameError::Truncated { need: 5, have: 3 })
        ));
        // Header complete but payload missing
        assert!(matches!(
            decode_frame(&frame[..HEADER_BYTES + 2]),
            Err(FrameError::Truncated { .. })
        ));
    }

    #[test]
    fn rejects_unknown_kind() {
        let mut frame = encode_frame(FrameKind::Op, b"x").unwrap();
        frame[4] = 99;
        assert!(matches!(
            decode_frame(&frame),
            Err(FrameError::UnknownKind(99))
        ));
    }

    #[test]
    fn rejects_oversized_declared_length_before_allocating() {
        // Forge a header that claims 2 GB. Must reject before allocating —
        // otherwise 5 bytes could make the receiver request 2 GB.
        let mut evil = Vec::new();
        evil.extend_from_slice(&(2u32 * 1024 * 1024 * 1024).to_le_bytes());
        evil.push(0);
        assert!(matches!(
            decode_frame(&evil),
            Err(FrameError::TooLarge { .. })
        ));

        // The streaming read path must also stop before allocating
        let mut cursor = Cursor::new(evil);
        assert!(matches!(
            read_frame(&mut cursor),
            Err(FrameError::TooLarge { .. })
        ));
    }

    #[test]
    fn refuses_to_encode_an_oversized_payload() {
        let payload = vec![0u8; MAX_FRAME_BYTES + 1];
        assert!(matches!(
            encode_frame(FrameKind::Op, &payload),
            Err(FrameError::TooLarge { .. })
        ));
    }

    #[test]
    fn streams_multiple_frames_back_to_back() {
        // Coalesced packets: several frames written in a row must be readable
        // one by one without overrunning.
        let mut buf = Vec::new();
        write_frame(&mut buf, FrameKind::Op, b"first").unwrap();
        write_frame(&mut buf, FrameKind::Event, b"second").unwrap();
        write_frame(&mut buf, FrameKind::Op, b"").unwrap();

        let mut cursor = Cursor::new(buf);
        let (k1, p1) = read_frame(&mut cursor).unwrap();
        let (k2, p2) = read_frame(&mut cursor).unwrap();
        let (k3, p3) = read_frame(&mut cursor).unwrap();

        assert_eq!((k1, p1.as_slice()), (FrameKind::Op, b"first".as_slice()));
        assert_eq!(
            (k2, p2.as_slice()),
            (FrameKind::Event, b"second".as_slice())
        );
        assert_eq!((k3, p3.as_slice()), (FrameKind::Op, b"".as_slice()));
    }

    #[test]
    fn clean_eof_is_distinguishable_from_truncation() {
        // A clean close (read of 0 bytes) should report an I/O error, not panic,
        // so the caller can tell "peer closed normally" from "data corruption".
        let mut cursor = Cursor::new(Vec::new());
        assert!(matches!(read_frame(&mut cursor), Err(FrameError::Io(_))));
    }

    #[test]
    fn large_payload_round_trips() {
        // Near-limit magnitude (1 MB) should work
        let payload = vec![0xABu8; 1024 * 1024];
        let frame = encode_frame(FrameKind::Event, &payload).unwrap();
        let (kind, back) = decode_frame(&frame).unwrap();
        assert_eq!(kind, FrameKind::Event);
        assert_eq!(back.len(), payload.len());
    }
}

// ── Async versions ──
//
// Methods come from these extension traits. Import with `as _` so we only
// bring the methods in, without clashing with `std::io::{Read, Write}` above.
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

//
// Both modu and client run on tokio, so the socket is async. The sync
// versions are based on `std::io` and cannot be used here. Both share the
// same wire format, so they live together to keep crates from each writing
// a copy that slowly drifts.

/// Write one frame asynchronously.
pub async fn write_frame_async<W>(
    w: &mut W,
    kind: FrameKind,
    payload: &[u8],
) -> Result<(), FrameError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let frame = encode_frame(kind, payload)?;
    w.write_all(&frame).await?;
    w.flush().await?;
    Ok(())
}

/// Read one frame asynchronously.
///
/// Read the header, **validate length and kind, then allocate** — a forged
/// 2 GB length prefix must not make the receiver try to allocate.
pub async fn read_frame_async<R>(r: &mut R) -> Result<(FrameKind, Vec<u8>), FrameError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut header = [0u8; HEADER_BYTES];
    r.read_exact(&mut header).await?;

    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            len,
            max: MAX_FRAME_BYTES,
        });
    }
    let kind = FrameKind::from_u8(header[4])?;

    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    Ok((kind, payload))
}

#[cfg(test)]
mod async_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn async_round_trips_through_a_duplex() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        write_frame_async(&mut a, FrameKind::Op, b"payload")
            .await
            .unwrap();
        let (kind, data) = read_frame_async(&mut b).await.unwrap();
        assert_eq!(kind, FrameKind::Op);
        assert_eq!(data, b"payload");
    }

    #[tokio::test]
    async fn async_reads_multiple_frames_in_order() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        write_frame_async(&mut a, FrameKind::Op, b"one")
            .await
            .unwrap();
        write_frame_async(&mut a, FrameKind::Event, b"two")
            .await
            .unwrap();

        let (k1, d1) = read_frame_async(&mut b).await.unwrap();
        let (k2, d2) = read_frame_async(&mut b).await.unwrap();
        assert_eq!((k1, d1.as_slice()), (FrameKind::Op, b"one".as_slice()));
        assert_eq!((k2, d2.as_slice()), (FrameKind::Event, b"two".as_slice()));
    }

    #[tokio::test]
    async fn async_rejects_oversized_length_before_allocating() {
        let (mut a, mut b) = tokio::io::duplex(64);
        let mut evil = Vec::new();
        evil.extend_from_slice(&(2u32 * 1024 * 1024 * 1024).to_le_bytes());
        evil.push(0);
        let _ = a.write_all(&evil).await;
        drop(a);
        assert!(matches!(
            read_frame_async(&mut b).await,
            Err(FrameError::TooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn async_reports_eof_as_io_error() {
        let (a, mut b) = tokio::io::duplex(64);
        drop(a);
        assert!(matches!(
            read_frame_async(&mut b).await,
            Err(FrameError::Io(_))
        ));
    }
}
