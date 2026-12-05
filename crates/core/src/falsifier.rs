use crate::client::{strip_leading_think, ChatClient, StreamDelta};
use crate::compaction::{request_overhead, take_note_bytes, to_real, RequestSpend as RS};
use crate::hooks::{Hooks, PreToolResult};
use crate::permissions::{PermissionDecision as PD, TurnPermissions};
use crate::{config::ApprovalMode as AM, notes::*, providers::ActiveEndpoint};
use crate::{state::*, tools, types::ChatMessage as CM};
use serde_json::Value;
use std::{collections::BTreeSet, ffi::OsStr, fs, path::*, sync::Arc, time::*};

const DIFF_CAP: usize = 12 * 1024;
const SYS_PROMPT: &str = "You are a read-only adversarial verifier. Find ANY unmet literal requirement, wrong edge-case/tie-break/type/CLI flag, or P2P regression. Run <= 3 read-only/test checks to produce an EXECUTABLE failing counterexample. Do NOT modify files. Reply `PASS` if everything holds; otherwise return ONLY the violated spec quote + exact command + observed vs expected output.";
const P2P_WARN: &str = "\n\n[P2P warning: edited files live in a multi-crate/monorepo workspace and only a narrow test filter ran. Explicitly check sibling crate/package builds/tests.]";

pub(crate) type EstFn<'a> = &'a (dyn Fn(&CM) -> usize + Sync);
pub(crate) type FalsifyCtx<'a> = (
    &'a Arc<Core>, &'a str, &'a Path, &'a ActiveEndpoint, &'a ChatClient,
    &'a TurnPermissions, &'a Hooks, &'a [(String, String)], AM,
    tools::OutputCaps, &'a Arc<CancelToken>, f64, EstFn<'a>,
);
type CC<'a> = ClosingCheck<'a>;
type Paths = Vec<PathBuf>;
type IgnSnap = (BTreeSet<PathBuf>, Paths, MemFiles, Vec<(PathBuf, Stamp)>);
enum PreSnap {
    Git(PathBuf, String, Opt<IgnSnap>),
    Mem(PathBuf, MemFiles, BTreeSet<PathBuf>, bool),
}
fn cap_text(s: &str, max: usize, suf: &str) -> String {
    if s.len() > max { format!("{}{suf}", take_note_bytes(s, max)) } else { s.into() }
}
async fn list_ignored(top: &Path) -> Opt<Vec<(PathBuf, bool)>> {
    let raw = git_idx_async(top, &["status", "--ignored", "--porcelain=v1", "-z"], None).await?;
    let p = |e: &str| {
        let r = e.strip_prefix("!! ").filter(|r| !r.is_empty())?;
        Some((top.join(r.strip_suffix('/').unwrap_or(r)), r.ends_with('/')))
    };
    Some(raw.split('\0').filter_map(p).collect())
}
async fn capture_ignored(top: &Path) -> Opt<IgnSnap> {
    const H: &str = ".git|.venv|venv|target|node_modules|build|dist";
    let items = list_ignored(top).await?;
    let mut entries: BTreeSet<_> = items.iter().map(|(p, _)| p.clone()).collect();
    let (mut dirs, mut cands) = (Vec::new(), Vec::new());
    let hc = |c: Component<'_>| c.as_os_str().to_str().is_some_and(|s| has_tok(H, s));
    for (p, is_dir) in items {
        if !is_dir { cands.push(p); } else if !p.strip_prefix(top).unwrap_or(&p).components().any(hc) {
            if let (ps, false) = walk_tree(&p, false, 256) { dirs.push(p); cands.extend(ps); }
        }
    }
    let (files, seen, _) = capture_mem_files(cands, 2 << 20);
    let over = seen.iter().filter(|p| !files.contains_key(*p));
    let over = over.map(|p| (p.clone(), file_stamp(p, false))).collect();
    entries.extend(seen);
    Some((entries, dirs, files, over))
}
async fn revert_ignored(top: &Path, (entries, dirs, files, over): &IgnSnap) -> bool {
    let mut chg = false;
    let mut rm = |r, p: &Path, d| {
        if !entries.contains(p) { remove_path_and_empty_parents(r, p, d); chg = true; }
    };
    for (p, d) in list_ignored(top).await.unwrap_or_default() { rm(top, &p, d); }
    for d in dirs.iter().filter(|d| d.is_dir()) {
        for f in walk_tree(d, false, 256).0 { rm(d, &f, false); }
    }
    let rest = restore_mem_files(files).unwrap_or(0) > 0;
    chg || rest || over.iter().any(|(p, st)| file_stamp(p, false) != *st)
}
async fn sync_git_tree(top: &Path, oid: &str) -> bool {
    let po = capture_git_tree_oid_async(top).await;
    let chg = po.as_deref() != Some(oid);
    if chg { revert_git_tree_async(top, oid, po.as_deref()).await; }
    chg
}
impl PreSnap {
    async fn capture(root: &Path, is_git: bool, top: Opt<&Path>, muts: &[PathBuf]) -> Self {
        let gt = if !is_git { None } else if let Some(t) = top { Some(t.to_path_buf()) } else { git_top_async(root).await };
        if let Some(t) = gt {
            if let Some(o) = capture_git_tree_oid_async(&t).await {
                return Self::Git(t.clone(), o, capture_ignored(&t).await);
            }
        }
        let (walked, wtr) = walk_nongit(root);
        let it = walked.into_keys().chain(muts.iter().cloned());
        let (f, p, mtr) = capture_mem_files(it, 2 << 20);
        Self::Mem(root.to_path_buf(), f, p, !wtr && !mtr)
    }
    fn can_safely_revert(&self) -> bool {
        matches!(self, Self::Git(_, _, Some(_)) | Self::Mem(_, _, _, true))
    }
    async fn revert_if_mutated(&self) -> bool {
        match self {
            Self::Git(top, oid, ign) => {
                let tc = sync_git_tree(top, oid).await;
                let ic = match ign { Some(ig) => revert_ignored(top, ig).await, None => false };
                if tc { sync_git_tree(top, oid).await; }
                tc || ic
            }
            Self::Mem(r, fs, ps, true) => {
                let ks = walk_nongit(r).0.into_keys();
                let xs: Vec<_> = ks.filter(|p| !ps.contains(p)).collect();
                xs.iter().for_each(|p| remove_file_and_empty_parents(r, p));
                !xs.is_empty() | (restore_mem_files(fs).unwrap_or(0) > 0)
            }
            Self::Mem(.., false) => false,
        }
    }
}
pub(crate) fn should_run_with_env(cl: &CC<'_>, d: Opt<&OsStr>, c: Opt<&str>) -> bool {
    let ok = d.is_none() && !CC::is_check_env(c) && !cl.st.falsifier_ran;
    ok && cl.has_ws_edit() && cl.st.executed_rounds >= 8
}
pub(crate) fn is_pass_reply(s: &str) -> bool {
    let ok = |r: &str| r.is_empty() || r.starts_with(|c: char| !c.is_ascii_alphanumeric() && c != '_');
    s.trim().trim_start_matches(['*', '`', ' ']).strip_prefix("PASS").is_some_and(ok)
}
fn has_failure_signal(out: &str) -> bool {
    let kws = "FAILED|ERROR|AssertionError|Traceback|panicked at|FAIL\t|failing";
    let diff = out.contains("--- ") && out.contains("+++ ");
    has_unhandled_crash_output(out) || diff || has_sub(out, kws)
}
fn classify_verdict(reply: &str, (ran, bf, fo, obs): (usize, bool, bool, bool)) -> &'static str {
    let t = reply.trim();
    let kws = "expected|observed|actual|mismatch|missing|wrong|violat|line |!=| vs ";
    let cited = obs && t.len() >= 16 && (t.contains('`') || has_sub(&t.to_ascii_lowercase(), kws));
    match () {
        _ if is_pass_reply(t) => "pass",
        _ if !t.is_empty() && ran > 0 && (bf || fo || cited) => "counterexample",
        _ => "prose_ignored",
    }
}
fn readonly_schemas_wire(bash: bool) -> String {
    let ok = |e: &&Value| {
        let n = crate::registry::entry_name(e);
        matches!(n, "read_file" | "grep" | "glob") || (bash && n == "bash")
    };
    let arr = tools::tool_schemas().as_array().into_iter().flatten();
    Value::Array(arr.filter(ok).cloned().collect()).to_string()
}
async fn build_diff_text(r: &Path, g: bool, hd: Opt<&str>, pre: &PreSnap, muts: &[PathBuf]) -> Os {
    let (mut out, mut skip) = (String::new(), None::<&Path>);
    if let (true, Some(b), PreSnap::Git(top, oid, _)) = (g, hd, pre) {
        skip = Some(top);
        let (a1, a2) = (["diff", "--stat", b, oid], ["diff", b, oid]);
        let (st, df) = tokio::join!(git_out_async(top, &a1), git_out_async(top, &a2));
        let (st, df) = (st.trim(), df.trim());
        let both = format!("{st}\n\n{df}");
        out = if df.is_empty() { st.into() } else { both };
    }
    if out.is_empty() {
        for p in muts {
            if out.len() >= DIFF_CAP || skip.is_some_and(|t| p.starts_with(t)) { continue; }
            let rel = p.strip_prefix(r).unwrap_or(p).display();
            let s = match fs::read_to_string(p) {
                Ok(b) => format!("=== {rel} ===\n{}\n", take_note_bytes(&b, 2048)),
                Err(_) => format!("=== {rel} (deleted or binary) ===\n"),
            };
            out.push_str(&s);
        }
    }
    (!out.trim().is_empty()).then(|| cap_text(&out, DIFF_CAP, "\n...[diff truncated at 12 KiB]"))
}
fn can_advertise_bash(mode: AM, perms: &TurnPermissions, snap_ok: bool) -> bool {
    let ev = || perms.evaluate("bash", &Value::Object(Default::default()));
    snap_ok && match mode {
        AM::Readonly => false,
        AM::Auto => !matches!(ev(), PD::Deny { .. }),
        AM::Ask => matches!(ev(), PD::Allow),
    }
}
fn tool_allowed(n: &str, a: &Value, m: AM, p: &TurnPermissions, bash: bool) -> Result<(), String> {
    let ro = matches!(n, "read_file" | "grep" | "glob") || (bash && m != AM::Readonly && n == "bash");
    match tools::evaluate_permissions(p, n, a) {
        _ if !ro => Err("falsifier is read-only; tool not allowed".into()),
        PD::Deny { reason } => Err(reason),
        PD::Ask if m != AM::Auto => Err("falsifier cannot prompt for approval".into()),
        PD::Default if m == AM::Ask && n == "bash" => Err("bash requires approval in ask mode".into()),
        _ => Ok(()),
    }
}
pub(crate) async fn maybe_falsify(c: FalsifyCtx<'_>, cl: &mut CC<'_>, sp: &mut RS, m: &mut Vec<CM>) -> bool {
    let (core, sid, root, ep, client, perms, hooks, creds, mode, caps, cancel, factor, est) = c;
    let dis = std::env::var_os("OPENMAX_DISABLE_FALSIFIER");
    let chk = std::env::var("OPENMAX_CHECK").ok();
    let ok = !cancel.is_cancelled() && hooks.fail_closed_reason().is_none()
        && should_run_with_env(cl, dis.as_deref(), chk.as_deref())
        && (cl.is_git || cl.has_nongit_changes());
    if !ok { return false; }
    let u = m.iter().find(|m| m.role == "user" && !m.harness_note);
    let orig = u.and_then(|m| m.content.as_deref()).unwrap_or("");
    let muts: Vec<_> = cl.st.mutated.keys().cloned().collect();
    let (rc, ig, hd) = (&cl.root_canon, cl.is_git, cl.initial_head.as_deref());
    let prep = async {
        let pre = PreSnap::capture(rc, ig, cl.git_top_path(), &muts).await;
        let diff = build_diff_text(rc, ig, hd, &pre, &muts).await;
        (pre, diff)
    };
    let res = tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(3), prep) => r,
        _ = cancel.cancelled() => return false,
    };
    let Ok((pre, Some(diff))) = res else { return false };
    let oid_s = match &pre { PreSnap::Git(_, o, _) => o.as_str(), PreSnap::Mem(..) => "nongit" };
    cl.st.falsifier_ran = true;
    let (pb, p2p) = (cap_text(orig, 8192, "\n...[truncated]"), if cl.st.narrow_only { P2P_WARN } else { "" });
    let allow_bash = can_advertise_bash(mode, perms, pre.can_safely_revert());
    let (mut fcaps, wire) = (caps, readonly_schemas_wire(allow_bash));
    fcaps.images = false;
    let red_diff = crate::providers::redact(&diff, creds);
    let prompt = format!("Original request:\n{pb}\n\nWorkspace diff:\n{red_diff}{p2p}");
    let mut fmsgs = vec![CM::system(SYS_PROMPT), CM::user(prompt)];
    let (mut ev, mut rounds, mut reply_s) = ((0usize, false, false, false), 0usize, String::new());
    let dl = Instant::now() + Duration::from_secs(45);
    let verdict = tokio::time::timeout(Duration::from_secs(45), async {
        for r in 0..3 {
            let used = to_real(request_overhead(&wire) + fmsgs.iter().map(est).sum::<usize>(), factor);
            if cancel.is_cancelled() || !sp.admits(used) { return "error"; }
            let (lim, mut us) = (sp.cap_reply(ep.reply_limit(used)), Vec::new());
            let on_d = |d| { if let StreamDelta::Usage(u) = d { us.push(u); } };
            let res = client.stream_chat(&fmsgs, lim, &wire, cancel.clone(), on_d).await;
            us.into_iter().for_each(|u| sp.charge(core, sid, u));
            rounds = r + 1;
            let Ok(rep) = res else { return "error" };
            if cancel.is_cancelled() || rep.finish_reason == "cancelled" { return "error"; }
            sp.record(core, sid, used, &rep);
            let txt = strip_leading_think(&rep.content).unwrap_or_else(|| rep.content.clone());
            if rep.tool_calls.is_empty() || r == 2 {
                reply_s = txt;
                return classify_verdict(&reply_s, ev);
            }
            let atxt = (!txt.is_empty()).then_some(txt);
            fmsgs.push(CM::assistant(atxt, Some(rep.tool_calls.clone())));
            for tc in &rep.tool_calls {
                if cancel.is_cancelled() { return "error"; }
                let mut args: Value = serde_json::from_str(&tc.function.arguments).unwrap_or(Value::Null);
                let n = tc.function.name.as_str();
                let out_s = match tool_allowed(n, &args, mode, perms, allow_bash) {
                    Err(e) => format!("Error: {e}"),
                    Ok(()) => match tools::pre_tool_use_checked(hooks, sid, n, &args, root, cancel).await {
                        PreToolResult::Cancelled => return "error",
                        PreToolResult::Block { reason } => format!("Error: {}", crate::providers::redact(&reason, creds)),
                        PreToolResult::Allow => {
                            let rem = dl.saturating_duration_since(Instant::now()).as_secs().max(1);
                            if let Some(o) = (n == "bash").then(|| args.as_object_mut()).flatten() {
                                let c = o.get("timeout_secs").and_then(Value::as_u64).unwrap_or(rem);
                                o.insert("timeout_secs".into(), Value::from(c.min(rem)));
                            }
                            let o = tools::execute(n, &args, &core.data_dir, root, fcaps, cancel.clone()).await;
                            let rev = n == "bash" && pre.revert_if_mutated().await;
                            let fs = tools::post_tool_use_checked(hooks, sid, n, &args, root, &o, cancel).await;
                            report_hook_failures(core, sid, fs);
                            if cancel.is_cancelled() { return "error"; }
                            ev.0 += 1;
                            let red = crate::providers::redact(&o.output, creds);
                            let mut body = if o.ok { red.into_owned() } else { format!("Error: {red}") };
                            ev.3 |= !body.trim().is_empty() && (n == "bash" || o.ok);
                            if n == "bash" {
                                (ev.1, ev.2) = (ev.1 || !o.ok, ev.2 || has_failure_signal(&body));
                                if rev { body.push_str("\n[falsifier: workspace mutation detected and reverted; keep checks read-only]"); }
                            }
                            body
                        }
                    },
                };
                fmsgs.push(CM::tool(&tc.id, out_s));
            }
            if let Some(l) = (r == 1).then(|| fmsgs.last_mut()?.content.as_mut()).flatten() {
                l.push_str("\n[Final round: do not call tools; reply PASS or the verified counterexample now.]");
            }
        }
        "prose_ignored"
    }).await.unwrap_or("timeout");
    if !hooks.is_empty() { cl.invalidate_ws_cache(); }
    if allow_bash && matches!(verdict, "timeout" | "error") {
        let _ = tokio::time::timeout(Duration::from_secs(3), pre.revert_if_mutated()).await;
    }
    let (o, t) = (take_note_bytes(oid_s, 12), ev.0);
    let diag = format!("[falsifier: verdict={verdict} pre_oid={o} rounds={rounds} tools={t}]");
    emit_note(core, sid, diag);
    let hit = verdict == "counterexample";
    if hit {
        let red = crate::providers::redact(reply_s.trim(), creds);
        let ce = take_note_bytes(&red, 1500);
        save_note(core, sid, m, format!("[verifier counterexample: {ce}]")).await;
    }
    hit
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-fals-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn verdict_gate_and_pass_detection() {
        for p in ["PASS", "  PASS. ", "**PASS**\nAll checks hold.", "`PASS`"] {
            assert!(is_pass_reply(p), "expected PASS: {p:?}");
        }
        for np in ["PASSED_NOT_QUITE", "FAIL: expected 42", "Mismatch in CLI flag"] {
            assert!(!is_pass_reply(np), "unexpected PASS: {np:?}");
        }
        assert_eq!(classify_verdict("PASS", (0, false, false, false)), "pass");
        assert_eq!(classify_verdict("Maybe edge case X fails", (0, false, false, false)), "prose_ignored");
        assert_eq!(classify_verdict("Spec: X. Command: pytest. Observed: exit 1", (1, true, false, true)), "counterexample");
        assert_eq!(classify_verdict("Spec: print 42. Observed: 41 vs Expected: 42", (1, false, false, true)), "counterexample");
        assert_eq!(classify_verdict("Looks sketchy", (1, false, false, true)), "prose_ignored");
    }

    #[test]
    fn readonly_tool_filter_and_permission_enforcement() {
        let full = readonly_schemas_wire(true);
        for ok in ["read_file", "grep", "glob", "bash"] { assert!(full.contains(&format!("\"name\":\"{ok}\""))); }
        for bad in ["write_file", "edit_file", "list_dir"] { assert!(!full.contains(&format!("\"name\":\"{bad}\""))); }
        let ro = readonly_schemas_wire(false);
        for ok in ["read_file", "grep", "glob"] { assert!(ro.contains(&format!("\"name\":\"{ok}\""))); }
        assert!(!ro.contains("\"name\":\"bash\""));

        let perms = TurnPermissions::new(crate::permissions::Permissions::default());
        let empty = serde_json::json!({});
        assert!(tool_allowed("write_file", &empty, AM::Auto, &perms, true).is_err());
        assert!(tool_allowed("edit_file", &empty, AM::Auto, &perms, true).is_err());
        assert!(tool_allowed("read_file", &empty, AM::Readonly, &perms, false).is_ok());
        assert!(tool_allowed("bash", &empty, AM::Readonly, &perms, false).is_err());
        assert!(tool_allowed("bash", &empty, AM::Ask, &perms, true).is_err());
        assert!(tool_allowed("bash", &empty, AM::Auto, &perms, true).is_ok());
        assert!(tool_allowed("bash", &empty, AM::Auto, &perms, false).is_err());

        assert!(can_advertise_bash(AM::Auto, &perms, true));
        assert!(!can_advertise_bash(AM::Auto, &perms, false));
        assert!(!can_advertise_bash(AM::Ask, &perms, true));
        assert!(!can_advertise_bash(AM::Readonly, &perms, true));

        let allow_dir = temp_dir("ask-allow");
        let data_dir = temp_dir("ask-allow-data");
        fs::create_dir_all(allow_dir.join(".openmax")).unwrap();
        fs::write(allow_dir.join(".openmax/permissions.toml"), "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n").unwrap();
        let allow_perms = TurnPermissions::new(crate::permissions::Permissions::discover_for_mode(&allow_dir, &data_dir, AM::Ask));
        assert!(can_advertise_bash(AM::Ask, &allow_perms, true));
        assert!(!can_advertise_bash(AM::Ask, &allow_perms, false));
        let _ = (fs::remove_dir_all(&allow_dir), fs::remove_dir_all(&data_dir));
    }

    #[test]
    fn gating_and_env_disable_checks() {
        let dir = temp_dir("gate");
        fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = CC::new(&dir);
        cc.st.executed_rounds = 10;
        assert!(!should_run_with_env(&cc, None, None), "must not run without workspace edit");
        fs::write(dir.join("a.txt"), "v2\n").unwrap();
        cc.record("write_file", &serde_json::json!({"path": "a.txt"}), true, true, "ok", None);
        cc.st.executed_rounds = 7;
        assert!(!should_run_with_env(&cc, None, None), "must not run under 8 rounds");
        cc.st.executed_rounds = 8;
        assert!(should_run_with_env(&cc, None, None));
        assert!(!should_run_with_env(&cc, Some(OsStr::new("1")), None), "OPENMAX_DISABLE_FALSIFIER must bypass");
        assert!(!should_run_with_env(&cc, None, Some("1")), "OPENMAX_CHECK must bypass");
        cc.st.falsifier_ran = true;
        assert!(!should_run_with_env(&cc, None, None), "must run at most once per trial");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn presnap_revert_and_diff_builder_git_and_nongit() {
        // 1. Git repo: revert tracked edit + nested untracked file + deleted file + gitignored mutations, keeping .git/index intact.
        let repo = temp_dir("git-rev");
        let git = |a: &[&str]| {
            let o = std::process::Command::new("git").current_dir(&repo).args(a).output().unwrap();
            assert!(o.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "T"]);
        fs::write(repo.join(".gitignore"), "*.ignored\nign_dir/\nnew_ign/\n").unwrap();
        fs::write(repo.join("keep.txt"), "base\n").unwrap();
        fs::write(repo.join("delme.txt"), "stay\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);
        fs::write(repo.join("pre.ignored"), "pre_ign\n").unwrap();
        fs::create_dir_all(repo.join("ign_dir")).unwrap();
        fs::write(repo.join("ign_dir/saved.log"), "keep_log\n").unwrap();
        let hd = git_head(&repo);
        let idx_before = fs::read(repo.join(".git/index")).unwrap();

        // Empty diff against HEAD returns None even if path was previously mutated and reverted.
        let clean_pre = PreSnap::capture(&repo, true, Some(&repo), &[repo.join("keep.txt")]).await;
        assert!(clean_pre.can_safely_revert());
        assert_eq!(build_diff_text(&repo, true, hd.as_deref(), &clean_pre, &[repo.join("keep.txt")]).await, None);

        // Make a real change, capture pre-falsifier snapshot, verify diff text, then mutate tracked + untracked + gitignored and revert.
        fs::write(repo.join("keep.txt"), "edited\n").unwrap();
        let pre = PreSnap::capture(&repo, true, Some(&repo), &[repo.join("keep.txt")]).await;
        let diff = build_diff_text(&repo, true, hd.as_deref(), &pre, &[repo.join("keep.txt")]).await.unwrap();
        assert!(diff.contains("keep.txt") && diff.contains("+edited"));
        assert!(!pre.revert_if_mutated().await, "unmutated repo must report false");

        fs::write(repo.join("keep.txt"), "corrupted_by_falsifier\n").unwrap();
        fs::create_dir_all(repo.join("nested/sub")).unwrap();
        fs::write(repo.join("nested/sub/stray.txt"), "junk\n").unwrap();
        fs::remove_file(repo.join("delme.txt")).unwrap();
        fs::write(repo.join("pre.ignored"), "tampered_ign\n").unwrap();
        fs::write(repo.join("stray.ignored"), "evil_ign\n").unwrap();
        fs::create_dir_all(repo.join("new_ign")).unwrap();
        fs::write(repo.join("new_ign/a.txt"), "evil_dir\n").unwrap();
        fs::write(repo.join("ign_dir/stray.log"), "evil_in_dir\n").unwrap();
        // Also attempt .gitignore-append bypass to hide a newly created file.
        fs::write(repo.join(".gitignore"), "*.ignored\nign_dir/\nnew_ign/\nhidden_by_edit.txt\n").unwrap();
        fs::write(repo.join("hidden_by_edit.txt"), "sneaky\n").unwrap();

        assert!(pre.revert_if_mutated().await, "mutated repo must revert and report true");
        assert_eq!(fs::read_to_string(repo.join("keep.txt")).unwrap(), "edited\n");
        assert_eq!(fs::read_to_string(repo.join("delme.txt")).unwrap(), "stay\n");
        assert!(!repo.join("nested").exists(), "empty parent dirs of stray file must be cleaned");
        assert_eq!(fs::read_to_string(repo.join("pre.ignored")).unwrap(), "pre_ign\n");
        assert!(!repo.join("stray.ignored").exists(), "newly created gitignored file must be removed");
        assert!(!repo.join("new_ign").exists(), "newly created gitignored dir must be removed");
        assert!(!repo.join("ign_dir/stray.log").exists(), "stray file inside pre-existing ignored dir must be removed");
        assert_eq!(fs::read_to_string(repo.join("ign_dir/saved.log")).unwrap(), "keep_log\n");
        assert!(!repo.join("hidden_by_edit.txt").exists(), "file hidden via .gitignore edit must be removed");
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), idx_before, ".git/index must remain untouched");
        assert!(!pre.revert_if_mutated().await, "second revert check must report false");
        let _ = fs::remove_dir_all(&repo);

        // 2. Non-git workspace: revert modified, deleted, and newly created nested files + diff cap.
        let ng = temp_dir("nongit-rev");
        fs::write(ng.join("a.txt"), "hello\n").unwrap();
        fs::write(ng.join("b.txt"), "world\n").unwrap();
        let pre_ng = PreSnap::capture(&ng, false, None, &[ng.join("a.txt")]).await;
        assert!(pre_ng.can_safely_revert());
        let ng_diff = build_diff_text(&ng, false, None, &pre_ng, &[ng.join("a.txt")]).await.unwrap();
        assert!(ng_diff.contains("=== a.txt ==="));
        assert!(!pre_ng.revert_if_mutated().await);

        fs::write(ng.join("a.txt"), "tampered\n").unwrap();
        fs::remove_file(ng.join("b.txt")).unwrap();
        fs::create_dir_all(ng.join("tmp_dir")).unwrap();
        fs::write(ng.join("tmp_dir/extra.txt"), "stray\n").unwrap();
        assert!(pre_ng.revert_if_mutated().await);
        assert_eq!(fs::read_to_string(ng.join("a.txt")).unwrap(), "hello\n");
        assert_eq!(fs::read_to_string(ng.join("b.txt")).unwrap(), "world\n");
        assert!(!ng.join("tmp_dir").exists());
        assert!(!pre_ng.revert_if_mutated().await);
        let _ = fs::remove_dir_all(&ng);

        // 3. Truncated non-git workspace (>128 files) & 2 MiB cap disable safe revert and never delete pre-existing files.
        let trunc = temp_dir("nongit-trunc");
        for i in 0..135 {
            fs::write(trunc.join(format!("f_{i:03}.txt")), format!("v{i}\n")).unwrap();
        }
        let pre_tr = PreSnap::capture(&trunc, false, None, &[trunc.join("f_000.txt")]).await;
        assert!(!pre_tr.can_safely_revert(), ">128 files must disable bash/revert");
        // Even if an earlier file disappears so f_128..f_134 slide into walk_nongit, revert_if_mutated must NOT delete them!
        fs::remove_file(trunc.join("f_000.txt")).unwrap();
        assert!(!pre_tr.revert_if_mutated().await);
        assert!(trunc.join("f_134.txt").exists(), "pre-existing truncated file must never be deleted");
        let _ = fs::remove_dir_all(&trunc);

        let big = temp_dir("nongit-big");
        fs::write(big.join("small.txt"), "ok\n").unwrap();
        fs::write(big.join("huge.txt"), vec![b'a'; (2 << 20) + 1024]).unwrap();
        let pre_big = PreSnap::capture(&big, false, None, &[big.join("small.txt")]).await;
        assert!(!pre_big.can_safely_revert(), "2 MiB cap omission must disable bash/revert");
        let _ = fs::remove_dir_all(&big);
    }

    #[tokio::test]
    async fn l3_cancelled_falsifier_returns_error_before_spend_record() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = Arc::new(CancelToken::default());
        let cancel_srv = cancel.clone();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                cancel_srv.cancel();
                let body = r#"{"choices":[{"message":{"role":"assistant","content":""},"finish_reason":"cancelled"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let root = temp_dir("l3-cancel");
        let data = temp_dir("l3-cancel-data");
        fs::write(root.join("app.py"), "x = 1\n").unwrap();
        let (core, mut rx) = Core::new(data.clone()).unwrap();
        let sid = crate::sessions::create(&core, root.display().to_string()).unwrap().id;
        let mut cc = CC::new(&root);
        fs::write(root.join("app.py"), "x = 2\n").unwrap();
        cc.record("write_file", &serde_json::json!({"path": "app.py"}), true, true, "ok", None);
        cc.st.executed_rounds = 8;
        let settings = crate::config::Settings {
            base_url: format!("http://{addr}/v1"),
            model: "scripted".into(),
            context_tokens: Some(32_768),
            ..Default::default()
        };
        let ep = crate::providers::resolve(&settings, &data).unwrap();
        let client = ChatClient::from_endpoint(&ep);
        let perms = TurnPermissions::new(crate::permissions::Permissions::default());
        let hooks = Hooks::default();
        let caps = tools::OutputCaps::default();
        let est = |m: &CM| m.content.as_deref().map_or(0, str::len) / 4 + 1;
        let mut sp = RS::new(Some(100_000));
        let mut msgs = vec![CM::user("Fix app.py")];
        let ctx: FalsifyCtx<'_> = (
            &core, &sid, &root, &ep, &client, &perms, &hooks, &[], AM::Auto, caps, &cancel, 1.0, &est,
        );
        let injected = maybe_falsify(ctx, &mut cc, &mut sp, &mut msgs).await;
        assert!(!injected);
        let mut notes = Vec::new();
        while let Ok(env) = rx.try_recv() {
            if let crate::types::AgentEvent::HarnessNote { text, .. } = env.event { notes.push(text); }
        }
        assert!(notes.iter().any(|n| n.contains("[falsifier: verdict=error ")), "expected verdict=error, got {notes:?}");
        assert!(!notes.iter().any(|n| n.contains("prose_ignored")));
        // sp.record must NOT have been called for the cancelled response.
        assert!(sp.admits(100_000), "cancelled falsifier response must not charge RequestSpend::record");
        let _ = (fs::remove_dir_all(&root), fs::remove_dir_all(&data));
    }
}
