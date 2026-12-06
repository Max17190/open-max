//! Terminal clipboard via OSC 52. Works over SSH when the outer terminal
//! allows it; fails silently with a false return so the caller can note.

use std::io::Write;

use base64::Engine;

// Cap OSC 52 payload at 100_000 base64 bytes (75_000 raw bytes): many terminals drop huge sequences.
const MAX_OSC52_B64_BYTES: usize = 100_000;
const MAX_OSC52_RAW_BYTES: usize = (MAX_OSC52_B64_BYTES / 4) * 3;

/// Best-effort copy using OSC 52, written to `out` (the terminal's stdout in
/// the TUI). Returns true if the sequence was written.
pub fn copy_text(out: &mut impl Write, text: &str) -> bool {
    if text.len() > MAX_OSC52_RAW_BYTES {
        return false;
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    debug_assert!(b64.len() <= MAX_OSC52_B64_BYTES);
    write!(out, "\x1b]52;c;{b64}\x07").is_ok() && out.flush().is_ok()
}

#[cfg(test)]
pub(crate) fn base64_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_known_vectors_and_pre_encode_byte_cap() {
        for (raw, b64) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            let mut out = Vec::new();
            assert!(copy_text(&mut out, raw));
            assert_eq!(out, format!("\x1b]52;c;{b64}\x07").into_bytes());
        }

        let at_cap = "a".repeat(MAX_OSC52_RAW_BYTES);
        let mut out = Vec::new();
        assert!(copy_text(&mut out, &at_cap));
        assert_eq!(out.len(), "\x1b]52;c;\x07".len() + MAX_OSC52_B64_BYTES);

        let over_cap = "a".repeat(MAX_OSC52_RAW_BYTES + 1);
        let mut out = Vec::new();
        assert!(!copy_text(&mut out, &over_cap));
        assert!(out.is_empty());
    }
}
