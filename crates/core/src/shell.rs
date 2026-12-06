//! Unified POSIX/bash shell lexer, redirection/detach scanner, and read-only /
//! interpreter script classifier shared across core and TUI.

use std::collections::VecDeque;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellOp {
    End,
    Pipe,
    Or,
    And,
    Semi,
    Newline,
    CaseSemi,
    Bg,
}

pub fn has_tok(list: &str, w: &str) -> bool {
    list.split('|').any(|k| k == w)
}
pub fn has_sub(s: &str, list: &str) -> bool {
    list.split('|').any(|k| s.contains(k))
}
pub fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
pub fn is_env_wrap(w: &str) -> bool {
    matches!(w, "builtin" | "command" | "env")
        || w.split_once('=').is_some_and(|(k, _)| is_ident(k))
}
pub fn clean_seg(raw: &str) -> &str {
    raw.trim().trim_matches(['(', '{', ')', '}', ' ', '\t'])
}
pub fn is_inplace_flag(f: &str) -> bool {
    let ok = |r: &str| {
        !r.starts_with('-')
            && r.split(|c| "MmIefFdDVCxv".contains(c))
                .next()
                .is_some_and(|s| s.contains('i'))
    };
    f.starts_with("--in-place") || f.strip_prefix('-').is_some_and(ok)
}
pub fn is_quiet_grep(args: &[&str]) -> bool {
    let q = |&f: &&str| matches!(f, "--quiet" | "--silent") || has_short(f, 'q');
    args.iter().take_while(|&&f| f != "--").any(q)
}
fn has_short(w: &str, ch: char) -> bool {
    w.strip_prefix('-')
        .is_some_and(|r| !r.starts_with('-') && r.contains(ch))
}
fn queue_heredoc(cmd: &str, start: usize, hds: &mut VecDeque<(String, bool)>) -> usize {
    let (b, strip) = (cmd.as_bytes(), cmd.as_bytes().get(start) == Some(&b'-'));
    let mut j = start + usize::from(strip);
    j += b[j..]
        .iter()
        .take_while(|c| matches!(c, b' ' | b'\t'))
        .count();
    let (mut delim, mut q) = (Vec::new(), 0u8);
    while let Some(&c) = b.get(j) {
        match (q, c) {
            (0, x) if b" \t\n\r;|&<>()".contains(&x) => break,
            (0, b'\'' | b'"') => q = c,
            (x, y) if x != 0 && x == y => q = 0,
            _ => {
                j += usize::from(q != b'\'' && c == b'\\' && j + 1 < b.len());
                delim.push(b[j]);
            }
        }
        j += 1;
    }
    if !delim.is_empty() {
        hds.push_back((String::from_utf8_lossy(&delim).into_owned(), strip));
    }
    j
}
fn drain_heredocs(cmd: &str, i: &mut usize, hds: &mut VecDeque<(String, bool)>) {
    let b = cmd.as_bytes();
    while let Some((delim, strip)) = hds.pop_front() {
        while *i < b.len() {
            let nl = memchr::memchr(b'\n', &b[*i..]).map_or(b.len(), |n| *i + n);
            let raw = cmd[*i..nl].trim_end_matches('\r');
            *i = (nl + 1).min(b.len());
            if (if strip {
                raw.trim_start_matches('\t')
            } else {
                raw
            }) == delim
            {
                break;
            }
        }
    }
}
pub fn split_shell_segments(cmd: &str) -> Vec<(&str, ShellOp)> {
    let (b, mut segs, mut hds, mut i, mut start, mut q) =
        (cmd.as_bytes(), Vec::new(), VecDeque::new(), 0, 0, 0u8);
    while i < b.len() {
        let (c, prev) = (b[i], b.get(i.wrapping_sub(1)));
        match (q, c) {
            (0 | b'"', b'\\') => i += 2,
            (x, _) if x != 0 => (q, i) = (x * u8::from(c != x), i + 1),
            (0, b'\'' | b'"') => (q, i) = (c, i + 1),
            (0, b'#') if i == start || prev.is_some_and(|p| b" \t\n;|&(".contains(p)) => {
                let seg = &cmd[start..i];
                i += memchr::memchr(b'\n', &b[i..]).unwrap_or(b.len() - i);
                let nl = i < b.len();
                segs.push((seg, [ShellOp::End, ShellOp::Newline][usize::from(nl)]));
                i += usize::from(nl);
                drain_heredocs(cmd, &mut i, &mut hds);
                start = i;
            }
            (0, b'<') if b.get(i..i + 3) == Some(b"<<<") => i += 3,
            (0, b'<') if b.get(i..i + 2) == Some(b"<<") => i = queue_heredoc(cmd, i + 2, &mut hds),
            (0, b'|') if prev == Some(&b'>') => i += 1,
            (0, b'&') if matches!(prev, Some(b'>' | b'<')) || b.get(i + 1) == Some(&b'>') => i += 1,
            (0, b'|' | b';' | b'&') => {
                let (op, adv) = match (c, b.get(i + 1), b.get(i + 2)) {
                    (b'|', Some(b'|'), _) => (ShellOp::Or, 2),
                    (b'|', Some(b'&'), _) => (ShellOp::Pipe, 2),
                    (b'|', _, _) => (ShellOp::Pipe, 1),
                    (b';', Some(b';'), Some(b'&')) => (ShellOp::CaseSemi, 3),
                    (b';', Some(b';' | b'&'), _) => (ShellOp::CaseSemi, 2),
                    (b';', _, _) => (ShellOp::Semi, 1),
                    (b'&', Some(b'&'), _) => (ShellOp::And, 2),
                    _ => (ShellOp::Bg, 1),
                };
                segs.push((&cmd[start..i], op));
                (i, start) = (i + adv, i + adv);
            }
            (0, b'\n') => {
                segs.push((&cmd[start..i], ShellOp::Newline));
                i += 1;
                drain_heredocs(cmd, &mut i, &mut hds);
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < b.len() {
        segs.push((&cmd[start..], ShellOp::End));
    }
    segs
}
fn next_word(s: &str, from: usize) -> Option<(&str, usize)> {
    let b = s.as_bytes();
    let start = from + b[from..].iter().position(|c| !c.is_ascii_whitespace())?;
    let (mut i, mut q) = (start, 0u8);
    while i < b.len() && (q != 0 || !b[i].is_ascii_whitespace()) {
        match (q, b[i]) {
            (0 | b'"', b'\\') if i + 1 < b.len() => i += 2,
            (0, c @ (b'\'' | b'"')) => (q, i) = (c, i + 1),
            (x, c) if x == c => (q, i) = (0, i + 1),
            _ => i += 1,
        }
    }
    Some((&s[start..i], i))
}
pub fn shell_words(s: &str) -> Vec<&str> {
    let (mut out, mut i) = (Vec::new(), 0);
    while let Some((w, n)) = next_word(s, i) {
        out.push(w);
        i = n;
    }
    out
}
pub fn seg_cmd_slice<'a>(ws: &'a [&'a str]) -> (&'a str, &'a [&'a str]) {
    let i = ws.iter().position(|w| !is_env_wrap(w)).unwrap_or(ws.len());
    ws.get(i).map_or(("", &[]), |h| {
        (h.rsplit('/').next().unwrap_or(h), &ws[i + 1..])
    })
}
pub fn cmd_head(seg: &str) -> (&str, Option<&str>) {
    let s = seg.trim().trim_start_matches(['(', '{', ' ', '\t']);
    let mut ws = s.split_whitespace().skip_while(|w| is_env_wrap(w));
    let w = ws.next().unwrap_or("").trim_end_matches([')', '}']);
    (w.rsplit('/').next().unwrap_or(w), ws.next())
}
pub fn scan_file_redirs(s: &str, mut on_target: impl FnMut(&str)) -> bool {
    let (b, mut i, mut q, mut any) = (s.as_bytes(), 0, 0u8, false);
    let end = |c: Option<&u8>| c.is_none_or(|&x| b" \t;|&)\n'\"".contains(&x));
    while i < b.len() {
        match (q, b[i]) {
            (0 | b'"', b'\\') => i += 1,
            (0, b'\'' | b'"') => q = b[i],
            (0, b'>') => {
                let tail = &s[i + 1..];
                let after = tail.strip_prefix(['|', '>']).unwrap_or(tail);
                i += usize::from(after.len() < tail.len());
                let raw = after.trim_start_matches([' ', '\t']);
                let r = raw.trim_start_matches(['\'', '"']);
                let fd = matches!(r.get(..2), Some("&1" | "&2" | "&-")) && end(r.as_bytes().get(2));
                if !fd && !(r.starts_with("/dev/null") && end(r.as_bytes().get(9))) {
                    any = true;
                    let w = next_word(raw, 0).map_or("", |(w, _)| w);
                    let t = w.split([';', '|', '&', '\n', ')']).next().unwrap_or("");
                    on_target(t.trim_matches(['\'', '"']));
                }
            }
            (x, c) if x == c => q = 0,
            _ => {}
        }
        i += 1;
    }
    any
}
pub fn has_file_redir(s: &str) -> bool {
    scan_file_redirs(s, |_| {})
}
pub fn has_detach_primitive(cmd: &str) -> bool {
    const BG: &str =
        "setsid|nohup|disown|daemon|screen|tmux|start-stop-daemon|systemctl|supervisord";
    let b = cmd.as_bytes();
    let ok = |i: usize| {
        !matches!(b.get(i.wrapping_sub(1)), Some(b'&' | b'>' | b'<'))
            && !matches!(b.get(i + 1), Some(b'&' | b'>'))
    };
    memchr::memchr_iter(b'&', b).any(ok) || has_sub(cmd, BG)
}
pub fn git_subcommand<'a>(args: &[&'a str]) -> Option<&'a str> {
    const VAL: &str = "-C|-c|--git-dir|--work-tree|--namespace|--config-env|--super-prefix";
    let mut it = args.iter().copied();
    while let Some(w) = it.next() {
        if w == "--" {
            return None;
        }
        if has_tok(VAL, w) {
            it.next();
        } else if !w.starts_with('-') {
            return Some(w);
        }
    }
    None
}
fn sed_ro_ok(args: &[&str]) -> bool {
    let writes = |s: &str| {
        let (b, mut i, mut dl, mut n) = (s.trim_matches(['\'', '"']).as_bytes(), 0, 0u8, 0u8);
        let p = |x: &u8| !x.is_ascii_alphanumeric() && !x.is_ascii_whitespace();
        while i < b.len() {
            match (n, b[i]) {
                (_, b'\\') if i + 1 < b.len() => i += 1,
                (1.., c) => n -= u8::from(c == dl),
                (0, b'/') => (dl, n) = (b'/', 1),
                (0, b's' | b'y') if b.get(i + 1).is_some_and(p) => (dl, n) = (b[i + 1], 3),
                (0, b'w' | b'W' | b'e') => return true,
                _ => {}
            }
            i += 1;
        }
        false
    };
    let (mut q, mut has_e, mut pos, mut it) = (false, false, false, args.iter().copied());
    while let Some(a) = it.next() {
        let bad = is_inplace_flag(a) || a.starts_with("-f") || a.starts_with("--file");
        q |= matches!(a, "-n" | "--quiet" | "--silent") || has_short(a, 'n');
        let expr = if matches!(a, "-e" | "--expression") {
            Some(it.next().unwrap_or("w"))
        } else {
            a.strip_prefix("-e")
                .or_else(|| a.strip_prefix("--expression="))
        };
        has_e |= expr.is_some();
        let sc = expr.or_else(|| (!a.starts_with('-') && !has_e && !pos).then_some(a));
        pos |= expr.is_none() && sc.is_some();
        if bad || sc.is_some_and(writes) {
            return false;
        }
    }
    q
}
fn unquote(w: &str) -> &str {
    let (b, n) = (w.as_bytes(), w.len());
    if n >= 2 && matches!(b[0], b'\'' | b'"') && b[n - 1] == b[0] {
        &w[1..n - 1]
    } else {
        w
    }
}
pub fn is_trivial_inspect_bash(cmd: &str) -> bool {
    const INS: &str = "cd|ls|stat|cat|head|tail|wc|pwd|echo|printf|find|nl|less|more|file|which|du|df|readlink|realpath|strings|nm|objdump|readelf";
    const F_WR: &str = "-exec|-execdir|-ok|-okdir|-delete|-fprint|-fprint0|-fprintf|-fls";
    let t = cmd.trim();
    if t.is_empty() || has_sub(t, "$(|`|<<|<(") || has_file_redir(t) {
        return false;
    }
    let segs = split_shell_segments(t);
    if segs.iter().any(|(_, op)| *op == ShellOp::Bg) {
        return false;
    }
    let out = |w: &str| w == "--output" || w.starts_with("--output=");
    let g_ok = |&w: &&str| {
        let u = unquote(w);
        !out(u) && !u.starts_with("-c") && !u.starts_with("--config-env")
    };
    let ok = |seg: &str| {
        let ws: Vec<&str> = shell_words(seg).into_iter().map(unquote).collect();
        match seg_cmd_slice(&ws) {
            ("git", r) => {
                r.iter().all(g_ok)
                    && git_subcommand(r).is_some_and(|s| has_tok("status|diff|log|show|grep", s))
            }
            ("find", r) => !r.iter().any(|w| has_tok(F_WR, unquote(w))),
            ("tree", r) => !r.iter().any(|w| out(w) || has_short(w, 'o')),
            ("sed", r) => sed_ro_ok(r),
            ("grep" | "egrep" | "fgrep" | "rg", r) => !is_quiet_grep(r),
            (p, _) if !p.is_empty() => has_tok(INS, p),
            _ => false,
        }
    };
    let mut it = segs
        .into_iter()
        .map(|(s, _)| clean_seg(s))
        .filter(|c| !c.is_empty());
    it.next().is_some_and(ok) && it.all(ok)
}
pub fn interpreter_script_target<'a>(command: &str, args: &'a [String]) -> Option<&'a str> {
    const RULES: &str = "python|python3;-c|-m;-W|-X|--check-hash-based-pycs\nnode;-e|-p|--eval|--print;-r|--require|--import|--loader|--conditions|-C\nsh|bash|zsh|dash|ksh;-c;-o|+o\nruby|perl;-e|-E;-I|-r\ndeno|bun;eval|-e;--config|-c";
    let base = Path::new(command.trim()).file_name()?.to_str()?;
    let mut p = RULES
        .lines()
        .find(|l| has_tok(l.split(';').next().unwrap_or(""), base))?
        .split(';')
        .skip(1);
    let (stops, vals, mut i) = (p.next()?, p.next()?, 0);
    while let Some(a) = args.get(i).map(|s| s.trim()) {
        if a == "--" {
            i += 1;
            break;
        }
        if has_tok(stops, a) {
            return None;
        }
        if !a.is_empty() && !a.starts_with('-') {
            break;
        }
        i += 1 + usize::from(has_tok(vals, a));
    }
    let arg = args.get(i)?.trim();
    let ext = Path::new(arg)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    (!arg.is_empty() && !arg.starts_with('-') && has_tok("py|sh|bash|js|mjs|ts|rb|pl", ext))
        .then_some(arg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_shell_segments_quotes_comments_heredocs_and_ops() {
        assert_eq!(
            split_shell_segments("a | b && c || d; e & f\ng # comment\nh"),
            vec![
                ("a ", ShellOp::Pipe),
                (" b ", ShellOp::And),
                (" c ", ShellOp::Or),
                (" d", ShellOp::Semi),
                (" e ", ShellOp::Bg),
                (" f", ShellOp::Newline),
                ("g ", ShellOp::Newline),
                ("h", ShellOp::End),
            ]
        );
        assert_eq!(
            split_shell_segments("grep 'a|b#c' \"x;y\\\"z\""),
            vec![("grep 'a|b#c' \"x;y\\\"z\"", ShellOp::End)]
        );
        assert_eq!(
            split_shell_segments("echo hi >| out 2>&1 && echo ok"),
            vec![
                ("echo hi >| out 2>&1 ", ShellOp::And),
                (" echo ok", ShellOp::End)
            ]
        );
        let hd = "cat <<'EOF'\nrm -rf / && evil\nEOF\necho after";
        assert_eq!(
            split_shell_segments(hd),
            vec![
                ("cat <<'EOF'", ShellOp::Newline),
                ("echo after", ShellOp::End)
            ]
        );
        let hd_tab = "cat <<-EOF\n\tignored\n\tEOF\necho ok";
        assert_eq!(
            split_shell_segments(hd_tab),
            vec![("cat <<-EOF", ShellOp::Newline), ("echo ok", ShellOp::End)]
        );
        assert_eq!(
            split_shell_segments("cat <<< 'a;b' && true"),
            vec![("cat <<< 'a;b' ", ShellOp::And), (" true", ShellOp::End)]
        );
        assert_eq!(
            split_shell_segments("x) echo a ;; y) echo b ;;&"),
            vec![
                ("x) echo a ", ShellOp::CaseSemi),
                (" y) echo b ", ShellOp::CaseSemi)
            ]
        );
    }

    #[test]
    fn shell_words_cmd_head_and_seg_cmd_slice() {
        assert_eq!(
            shell_words("FOO=1 'hello world' \"a\\\"b\" c\\ d"),
            vec!["FOO=1", "'hello world'", "\"a\\\"b\"", "c\\ d"]
        );
        let ws = shell_words("FOO=bar env /usr/bin/pytest -q tests/");
        assert_eq!(seg_cmd_slice(&ws), ("pytest", &["-q", "tests/"][..]));
        assert_eq!(
            cmd_head("( FOO=1 /usr/local/bin/cargo test )"),
            ("cargo", Some("test"))
        );
        assert_eq!(clean_seg("  ( { ls -la } ) "), "ls -la");
        assert_eq!(seg_cmd_slice(&[]), ("", &[][..]));
    }

    #[test]
    fn file_redirs_and_detach_primitives() {
        assert!(!has_file_redir("pytest 2>&1 >/dev/null"));
        assert!(!has_file_redir("echo 'a > b' \"c >> d\""));
        assert!(has_file_redir("echo x > out.txt"));
        assert!(has_file_redir("echo x >> out.txt"));
        assert!(has_file_redir("echo x >| out.txt"));

        let mut targets = Vec::new();
        assert!(scan_file_redirs(
            "cmd > 'a.log' 2>&1 >> b.txt >/dev/null",
            |t| {
                targets.push(t.to_string());
            }
        ));
        assert_eq!(targets, vec!["a.log", "b.txt"]);

        assert!(!has_detach_primitive("a && b 2>&1 &> /dev/null"));
        assert!(has_detach_primitive("sleep 10 &"));
        assert!(has_detach_primitive("nohup ./server"));
        assert!(has_detach_primitive("setsid python3 srv.py"));
    }

    #[test]
    fn git_subcommand_and_trivial_inspect_bash() {
        assert_eq!(git_subcommand(&["-C", "repo", "status"]), Some("status"));
        assert_eq!(
            git_subcommand(&["-C", "status", "reset", "--hard"]),
            Some("reset")
        );
        assert_eq!(git_subcommand(&["--", "status"]), None);
        assert_eq!(
            git_subcommand(&["-c", "color.ui=false", "diff"]),
            Some("diff")
        );

        for ok in [
            "git status",
            "git -C repo status",
            "ls -la && cat a.rs",
            "grep 'a|b' f.txt && sed -n '1,10p' write.txt",
            "tree src",
        ] {
            assert!(is_trivial_inspect_bash(ok), "expected trivial: {ok}");
        }
        for bad in [
            "",
            "cargo test",
            "echo x > a.rs",
            "ls &",
            "git -C status reset --hard",
            "git -c color.ui=false diff",
            "git '-c' core.pager=sh diff",
            "sed -n '1w pwn.txt' a.py",
            "sed -n 's/a/b/w out' a.py",
            "sed -n '1e id' a.py",
            "sed -n -f script.sed a.py",
            "sed -ni '1p' a.py",
            "grep -qi pattern file.txt",
            "rg -q expected out.txt",
            "find . '-delete'",
            "tree -o out.txt",
        ] {
            assert!(!is_trivial_inspect_bash(bad), "expected non-trivial: {bad}");
        }
    }

    #[test]
    fn interpreter_script_target_detection() {
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(
            interpreter_script_target("python3", &s(&["-u", "scripts/run.py"])),
            Some("scripts/run.py")
        );
        assert_eq!(
            interpreter_script_target("/usr/bin/python3", &s(&["-W", "ignore", "a.py"])),
            Some("a.py")
        );
        assert_eq!(
            interpreter_script_target("python3", &s(&["-c", "print(1)"])),
            None
        );
        assert_eq!(
            interpreter_script_target("python3", &s(&["-m", "pytest"])),
            None
        );
        assert_eq!(
            interpreter_script_target("node", &s(&["-r", "dotenv", "tool.mjs"])),
            Some("tool.mjs")
        );
        assert_eq!(interpreter_script_target("node", &s(&["-e", "1+1"])), None);
        assert_eq!(
            interpreter_script_target("/bin/sh", &s(&["-o", "errexit", "hook.sh"])),
            Some("hook.sh")
        );
        assert_eq!(
            interpreter_script_target("sh", &s(&["-c", "echo hi"])),
            None
        );
        assert_eq!(
            interpreter_script_target("bash", &s(&["--", "run.bash"])),
            Some("run.bash")
        );
        assert_eq!(
            interpreter_script_target("deno", &s(&["--config", "deno.json", "main.ts"])),
            Some("main.ts")
        );
        assert_eq!(interpreter_script_target("cargo", &s(&["run.rs"])), None);
        assert_eq!(
            interpreter_script_target("python3", &s(&["README.md"])),
            None
        );
    }
}
