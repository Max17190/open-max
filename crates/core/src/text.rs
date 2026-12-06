pub fn one_line(s: &str) -> String {
    if s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return s.to_owned();
    }
    s.chars()
        .map(|c| if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') { ' ' } else { c })
        .collect()
}

pub(crate) fn floor_char_boundary(s: &str, at: usize) -> usize {
    let mut i = at.min(s.len());
    while !s.is_char_boundary(i) { i -= 1; }
    i
}
pub(crate) fn ceil_char_boundary(s: &str, at: usize) -> usize {
    let mut i = at.min(s.len());
    while !s.is_char_boundary(i) { i += 1; }
    i
}

pub(crate) fn clip_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 * bytes.len());
    for &b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 15)] as char);
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String { hex(&crate::util::sha256_bytes(bytes)) }

pub fn project_key(project_root: &std::path::Path) -> String {
    let canonical = project_root.canonicalize().unwrap_or_else(|_| project_root.to_path_buf());
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(canonical.as_os_str());
    #[cfg(not(unix))]
    let owned = canonical.to_string_lossy().into_owned().into_bytes();
    #[cfg(not(unix))]
    let bytes = owned.as_slice();
    sha256_hex(bytes)[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn project_key_distinguishes_byte_distinct_roots() {
        use std::os::unix::ffi::OsStrExt;
        let a = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"/nonexistent/open-max-\xff"));
        let b = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"/nonexistent/open-max-\xfe"));
        assert_eq!(a.to_string_lossy(), b.to_string_lossy(), "the lossy spellings collide");
        assert_ne!(project_key(&a), project_key(&b));
    }

    #[test]
    fn every_line_breaking_character_becomes_a_space() {
        // The whole point is that the output is one line, so no interpolation
        // of it can forge a second line, clause, or row.
        for brk in ['\n', '\r', '\u{0085}', '\u{2028}', '\u{2029}'] {
            let out = one_line(&format!("before{brk}after"));
            assert!(!out.contains(brk), "{brk:?} survived: {out:?}");
            assert_eq!(out, "before after");
        }
    }

    #[test]
    fn escape_and_other_controls_are_flattened_too() {
        // An ESC (or any C0/C1 control) in a --check row or a receipt would
        // repaint the terminal; it must not survive either.
        let out = one_line("a\u{1b}[31mb\tc");
        assert_eq!(out, "a [31mb c");
        assert!(!out.chars().any(|c| c.is_control()));
    }

    #[test]
    fn printable_text_and_length_are_preserved() {
        // A charset or length check downstream must still see a faithful value,
        // so nothing printable is dropped and the char count is unchanged.
        let s = "code-review: runs the checks — .agents/skills/x/SKILL.md";
        assert_eq!(one_line(s), s);
        let mixed = "a\nb\rc";
        assert_eq!(one_line(mixed).chars().count(), mixed.chars().count());
    }
}
