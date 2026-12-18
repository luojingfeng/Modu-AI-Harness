//! Incremental decoder: byte stream → UTF-8 text.
//!
//! # Why this layer is required
//!
//! TCP segments do not respect character boundaries. A three-byte CJK
//! character (e.g. 「好」 is `E5 A5 BD`) can easily arrive as `E5` then
//! `A5 BD`. Treating each packet as `&str` randomly corrupts Chinese and
//! emoji — while every English test still passes, so the bug is easy to ship.
//!
//! This buffer emits only **complete** UTF-8 prefixes and holds incomplete
//! trailing bytes until the next push.

/// Cap on bytes waiting to be completed.
///
/// A genuine cross-packet remainder is at most 3 bytes (the rest of one
/// UTF-8 character). Sustained growth means the peer is sending invalid
/// data; stop eating memory instead of buffering forever.
const MAX_PENDING: usize = 64;

#[derive(Debug, Default)]
pub struct Utf8Buffer {
    pending: Vec<u8>,
}

impl Utf8Buffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes and return the prefix that can be decoded as text safely.
    ///
    /// An empty string means every current byte is still waiting for a
    /// continuation (a character was split), or the input was empty — both
    /// are "nothing to emit yet" to the caller.
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);

        match std::str::from_utf8(&self.pending) {
            Ok(s) => {
                let out = s.to_string();
                self.pending.clear();
                out
            }
            Err(e) => {
                // Everything before valid_up_to() is guaranteed legal UTF-8.
                let valid = e.valid_up_to();
                let out = std::str::from_utf8(&self.pending[..valid])
                    .expect("valid_up_to guarantees this range is legal UTF-8")
                    .to_string();
                self.pending.drain(..valid);

                // Illegal bytes (as opposed to "incomplete") mean the stream
                // is already corrupt. error_len() is None only for
                // "truncated, wait for more".
                if e.error_len().is_some() || self.pending.len() > MAX_PENDING {
                    // Drop undecodable residue so later data is not stuck forever.
                    self.pending.clear();
                }
                out
            }
        }
    }

    /// Flush leftovers when the stream ends. Residue is usually an incomplete
    /// character — unrecoverable, so it is discarded.
    pub fn finish(&mut self) -> String {
        let out = std::str::from_utf8(&self.pending)
            .unwrap_or_default()
            .to_string();
        self.pending.clear();
        out
    }

    /// Bytes currently waiting to be completed. Used to assert the buffer
    /// is not growing without bound.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_through_ascii_immediately() {
        let mut b = Utf8Buffer::new();
        assert_eq!(b.push(b"hello"), "hello");
        assert_eq!(b.pending_len(), 0);
    }

    #[test]
    fn holds_back_a_split_multibyte_character() {
        // 「好」= E5 A5 BD, arriving in three chunks
        let mut b = Utf8Buffer::new();
        assert_eq!(b.push(&[0xE5]), "");
        assert_eq!(b.push(&[0xA5]), "");
        assert_eq!(b.push(&[0xBD]), "好");
        assert_eq!(b.pending_len(), 0);
    }

    #[test]
    fn decodes_multibyte_character_split_at_every_boundary() {
        // Exhaust every split point: CJK content must survive any cut
        let text = "中文测试🚀混合ascii";
        let bytes = text.as_bytes();
        for split in 0..=bytes.len() {
            let mut b = Utf8Buffer::new();
            let mut out = b.push(&bytes[..split]);
            out.push_str(&b.push(&bytes[split..]));
            out.push_str(&b.finish());
            assert_eq!(out, text, "corrupted when split at byte {split}");
        }
    }

    #[test]
    fn decodes_emoji_split_across_three_chunks() {
        // 🚀 = F0 9F 9A 80, a four-byte character
        let bytes = "🚀".as_bytes();
        let mut b = Utf8Buffer::new();
        assert_eq!(b.push(&bytes[..1]), "");
        assert_eq!(b.push(&bytes[1..2]), "");
        assert_eq!(b.push(&bytes[2..]), "🚀");
    }

    #[test]
    fn emits_valid_prefix_before_an_incomplete_tail() {
        // One packet holds complete characters plus the start of a split one
        let mut buf = Vec::new();
        buf.extend_from_slice("你好".as_bytes());
        buf.push(0xE5); // first byte of 「世」
        let mut b = Utf8Buffer::new();
        assert_eq!(b.push(&buf), "你好");
        assert_eq!(b.pending_len(), 1);
    }

    #[test]
    fn recovers_from_genuinely_invalid_bytes() {
        // Illegal bytes (not "incomplete") must be dropped, or the buffer
        // is stuck forever
        let mut b = Utf8Buffer::new();
        b.push(&[0xFF, 0xFE]); // these can never start legal UTF-8
        assert!(b.pending_len() <= MAX_PENDING);
        // Subsequent legal data must still pass through
        assert_eq!(b.push(b"ok"), "ok");
    }

    #[test]
    fn never_grows_pending_without_bound() {
        // Keep feeding illegal data; the buffer must not grow without bound
        let mut b = Utf8Buffer::new();
        for _ in 0..100 {
            b.push(&[0xE5]); // never supply the continuation
        }
        assert!(
            b.pending_len() <= MAX_PENDING,
            "pending buffer grew to {}, over the {MAX_PENDING} cap",
            b.pending_len()
        );
    }

    #[test]
    fn finish_drops_an_unrecoverable_tail() {
        let mut b = Utf8Buffer::new();
        assert_eq!(b.push(&[0xE5]), "");
        // Stream ended; the missing bytes will never arrive — drop them
        assert_eq!(b.finish(), "");
        assert_eq!(b.pending_len(), 0);
    }

    #[test]
    fn finish_flushes_complete_remaining_text() {
        let mut b = Utf8Buffer::new();
        assert_eq!(b.push("尾巴".as_bytes()), "尾巴");
        assert_eq!(b.finish(), "");
    }

    #[test]
    fn empty_input_is_harmless() {
        let mut b = Utf8Buffer::new();
        assert_eq!(b.push(b""), "");
        assert_eq!(b.push(b""), "");
    }

    #[test]
    fn realistic_byte_by_byte_delivery() {
        // Worst case: one byte at a time
        let text = "data: {\"text\":\"中文内容 🎯\"}\n\n";
        let mut b = Utf8Buffer::new();
        let mut out = String::new();
        for byte in text.as_bytes() {
            out.push_str(&b.push(&[*byte]));
        }
        out.push_str(&b.finish());
        assert_eq!(out, text);
    }
}
