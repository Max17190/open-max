use crate::client::{strip_leading_think, ChatClient, StreamDelta};
use crate::compaction::{request_overhead, take_note_bytes, to_real, RequestSpend as RS};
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
    &'a TurnPermissions, AM, tools::OutputCaps, &'a Arc<CancelToken>, f64, EstFn<'a>,
);
type CC<'a> = ClosingCheck<'a>;
enum PreSnap { Git(PathBuf, String), Mem(PathBuf, MemFiles, BTreeSet<PathBuf>) }
impl PreSnap {
    fn capture(root: &Path, is_git: bool, top: Option<&Path>, muts: &[PathBuf]) -> Self {
        let gt = || top.map(Path::to_path_buf).or_else(|| git_top(root));
        if let Some((t, o)) = is_git.then(gt).flatten().and_then(|t| Some((t.clone(), capture_git_tree_oid(&t)?))) {
            return Self::Git(t, o);
        }
        let it = walk_nongit(root).0.into_keys().chain(muts.iter().cloned());
        let (f, p) = capture_mem_files(it, 2 << 20);
        Self::Mem(root.to_path_buf(), f, p)
    }
    fn revert_if_mutated(&self) -> bool {
        match self {
            Self::Git(top, oid) => {
                let po = capture_git_tree_oid(top);
                let chg = po.as_deref() != Some(oid.as_str());
                let _ = chg.then(|| revert_git_tree(top, oid, po.as_deref()));
                chg
            }
            Self::Mem(r, fs, ps) => {
                let ks = walk_nongit(r).0.into_keys();
                let xs: Vec<_> = ks.filter(|p| !ps.contains(p)).collect();
                xs.iter().for_each(|p| remove_file_and_empty_parents(r, p));
                !xs.is_empty() | (restore_mem_files(fs).unwrap_or(0) > 0)
            }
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
    has_unhandled_crash_output(out) || diff || kws.split('|').any(|k| out.contains(k))
}
fn classify_verdict(reply: &str, (ran, bf, fo, obs): (usize, bool, bool, bool)) -> &'static str {
    let t = reply.trim();
    let lo = t.to_ascii_lowercase();
    let kws = "expected|observed|actual|mismatch|missing|wrong|violat|line |!=| vs ";
    let cited = obs && t.len() >= 16 && (t.contains('`') || kws.split('|').any(|k| lo.contains(k)));
    match () {
        _ if t.is_empty() => "prose_ignored",
        _ if is_pass_reply(t) => "pass",
        _ if ran > 0 && (bf || fo || cited) => "counterexample",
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
fn build_diff_text(root: &Path, git: bool, hd: Opt<&str>, pre: &PreSnap, muts: &[PathBuf]) -> Os {
    let (mut out, mut skip) = (String::new(), None::<&Path>);
    if let (true, Some(b), PreSnap::Git(top, oid)) = (git, hd, pre) {
        skip = Some(top);
        let st = git_out(top, &["diff", "--stat", b, oid]);
        let df = git_out(top, &["diff", b, oid]);
        let (st, df) = (st.trim(), df.trim());
        let both = format!("{st}\n\n{df}");
        out = if df.is_empty() { st.into() } else { both };
    }
    if out.is_empty() {
        for p in muts {
            if skip.is_some_and(|t| p.starts_with(t)) { continue; }
            let rel = p.strip_prefix(root).unwrap_or(p).display();
            let s = match fs::read_to_string(p) {
                Ok(b) => format!("=== {rel} ===\n{}\n", take_note_bytes(&b, 2048)),
                Err(_) => format!("=== {rel} (deleted or binary) ===\n"),
            };
            out.push_str(&s);
            let true = out.len() < DIFF_CAP else { break };
        }
    }
    (!out.trim().is_empty()).then_some(())?;
    let c = take_note_bytes(&out, DIFF_CAP);
    let tr = format!("{c}\n...[diff truncated at 12 KiB]");
    Some(if out.len() > DIFF_CAP { tr } else { out })
}
fn tool_allowed(n: &str, args: &Value, m: AM, p: &TurnPermissions) -> Result<(), String> {
    let ro = matches!(n, "read_file" | "grep" | "glob") || (m != AM::Readonly && n == "bash");
    match tools::evaluate_permissions(p, n, args) {
        _ if !ro => Err("falsifier is read-only; tool not allowed".into()),
        PD::Deny { reason } => Err(reason),
        PD::Ask if m != AM::Auto => Err("falsifier cannot prompt for approval".into()),
        PD::Default if m == AM::Ask && n == "bash" => Err("bash requires approval in ask mode".into()),
        _ => Ok(()),
    }
}
pub(crate) async fn maybe_falsify(c: FalsifyCtx<'_>, cl: &mut CC<'_>, sp: &mut RS, m: &mut Vec<CM>) -> bool {
    let (core, sid, root, ep, client, perms, mode, caps, cancel, factor, est) = c;
    let dis = std::env::var_os("OPENMAX_DISABLE_FALSIFIER");
    let chk = std::env::var("OPENMAX_CHECK").ok();
    let ok_env = should_run_with_env(cl, dis.as_deref(), chk.as_deref());
    let true = (ok_env && (cl.is_git || cl.has_nongit_changes())) else { return false };
    let u = m.iter().find(|m| m.role == "user" && !m.harness_note);
    let orig = u.and_then(|m| m.content.as_deref()).unwrap_or("").to_owned();
    let muts: Vec<_> = cl.st.mutated.keys().cloned().collect();
    let (rc, ig, hd) = (cl.root_canon.clone(), cl.is_git, cl.initial_head.clone());
    let gt = cl.git_top_path().map(Path::to_path_buf);
    let prep = tokio::task::spawn_blocking(move || {
        let pre = PreSnap::capture(&rc, ig, gt.as_deref(), &muts);
        let diff = build_diff_text(&rc, ig, hd.as_deref(), &pre, &muts);
        (pre, diff)
    });
    let res = tokio::time::timeout(Duration::from_secs(3), prep).await;
    let Ok(Ok((pre, Some(diff)))) = res else { return false };
    let oid_s = match &pre { PreSnap::Git(_, o) => o.clone(), PreSnap::Mem(..) => "nongit".into() };
    let pre = Arc::new(pre);
    cl.st.falsifier_ran = true;
    let cut_u = take_note_bytes(&orig, 8192);
    let pb = if orig.len() > 8192 { format!("{cut_u}\n...[truncated]") } else { orig.clone() };
    let p2p = if cl.st.narrow_only { P2P_WARN } else { "" };
    let allow_bash = mode != AM::Readonly;
    let mut fcaps = caps;
    fcaps.images = false;
    let wire = readonly_schemas_wire(allow_bash);
    let prompt = format!("Original request:\n{pb}\n\nWorkspace diff:\n{diff}{p2p}");
    let mut fmsgs = vec![CM::system(SYS_PROMPT), CM::user(prompt)];
    let (mut ev, mut rounds, mut reply_s) = ((0usize, false, false, false), 0usize, String::new());
    let dl = Instant::now() + Duration::from_secs(45);
    let verdict = tokio::time::timeout(Duration::from_secs(45), async {
        for r in 0..3 {
            let false = cancel.is_cancelled() else { return "error" };
            let used = to_real(request_overhead(&wire) + fmsgs.iter().map(est).sum::<usize>(), factor);
            let true = sp.admits(used) else { return "error" };
            let (lim, mut us) = (sp.cap_reply(ep.reply_limit(used)), Vec::new());
            let on_d = |d| { if let StreamDelta::Usage(u) = d { us.push(u); } };
            let res = client.stream_chat(&fmsgs, lim, &wire, cancel.clone(), on_d).await;
            us.into_iter().for_each(|u| sp.charge(core, sid, u));
            rounds = r + 1;
            let Ok(rep) = res else { return "error" };
            sp.record(core, sid, used, &rep);
            let txt = strip_leading_think(&rep.content).unwrap_or_else(|| rep.content.clone());
            if rep.tool_calls.is_empty() || r == 2 {
                reply_s = txt;
                return classify_verdict(&reply_s, ev);
            }
            let atxt = (!txt.is_empty()).then_some(txt);
            fmsgs.push(CM::assistant(atxt, Some(rep.tool_calls.clone())));
            for tc in &rep.tool_calls {
                let false = cancel.is_cancelled() else { return "error" };
                let mut args: Value = serde_json::from_str(&tc.function.arguments).unwrap_or(Value::Null);
                let n = tc.function.name.as_str();
                let out_s = match tool_allowed(n, &args, mode, perms) {
                    Err(e) => format!("Error: {e}"),
                    Ok(()) => {
                        let rem = dl.saturating_duration_since(Instant::now()).as_secs().max(1);
                        if let Some(o) = (n == "bash").then(|| args.as_object_mut()).flatten() {
                            let c = o.get("timeout_secs").and_then(Value::as_u64).unwrap_or(rem);
                            o.insert("timeout_secs".into(), Value::from(c.min(rem)));
                        }
                        let o = tools::execute(n, &args, &core.data_dir, root, fcaps, cancel.clone()).await;
                        ev.0 += 1;
                        let body = if o.ok { o.output } else { format!("Error: {}", o.output) };
                        ev.3 |= !body.trim().is_empty() && (n == "bash" || o.ok);
                        if n == "bash" {
                            (ev.1, ev.2) = (ev.1 || !o.ok, ev.2 || has_failure_signal(&body));
                            let p = pre.clone();
                            let rev = tokio::task::spawn_blocking(move || p.revert_if_mutated()).await.unwrap_or(false);
                            let note = "[falsifier: workspace mutation detected and reverted; keep checks read-only]";
                            if rev { format!("{body}\n{note}") } else { body }
                        } else { body }
                    }
                };
                fmsgs.push(CM::tool(&tc.id, out_s));
            }
            if let Some(l) = (r == 1).then(|| fmsgs.last_mut()?.content.as_mut()).flatten() {
                l.push_str("\n[Final round: do not call tools; reply PASS or the verified counterexample now.]");
            }
        }
        "prose_ignored"
    }).await.unwrap_or("timeout");
    if allow_bash && matches!(verdict, "timeout" | "error") {
        let rev = tokio::task::spawn_blocking(move || pre.revert_if_mutated());
        let _ = tokio::time::timeout(Duration::from_secs(3), rev).await;
    }
    let (oid12, tools) = (take_note_bytes(&oid_s, 12), ev.0);
    let diag = format!("[falsifier: verdict={verdict} pre_oid={oid12} rounds={rounds} tools={tools}]");
    emit_note(core, sid, diag);
    let hit = verdict == "counterexample";
    let true = hit else { return false };
    let ce = take_note_bytes(reply_s.trim(), 1500);
    save_note(core, sid, m, format!("[verifier counterexample: {ce}]")).await;
    true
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
        assert!(tool_allowed("write_file", &empty, AM::Auto, &perms).is_err());
        assert!(tool_allowed("edit_file", &empty, AM::Auto, &perms).is_err());
        assert!(tool_allowed("read_file", &empty, AM::Readonly, &perms).is_ok());
        assert!(tool_allowed("bash", &empty, AM::Readonly, &perms).is_err());
        assert!(tool_allowed("bash", &empty, AM::Ask, &perms).is_err());
        assert!(tool_allowed("bash", &empty, AM::Auto, &perms).is_ok());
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

    #[test]
    fn presnap_revert_and_diff_builder_git_and_nongit() {
        // 1. Git repo: revert tracked edit + nested untracked file + deleted file, keeping .git/index intact.
        let repo = temp_dir("git-rev");
        let git = |a: &[&str]| {
            let o = std::process::Command::new("git").current_dir(&repo).args(a).output().unwrap();
            assert!(o.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "T"]);
        fs::write(repo.join("keep.txt"), "base\n").unwrap();
        fs::write(repo.join("delme.txt"), "stay\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);
        let hd = git_head(&repo);
        let idx_before = fs::read(repo.join(".git/index")).unwrap();

        // Empty diff against HEAD returns None even if path was previously mutated and reverted.
        let clean_pre = PreSnap::capture(&repo, true, Some(&repo), &[repo.join("keep.txt")]);
        assert_eq!(build_diff_text(&repo, true, hd.as_deref(), &clean_pre, &[repo.join("keep.txt")]), None);

        // Make a real change, capture pre-falsifier snapshot, verify diff text, then mutate and revert.
        fs::write(repo.join("keep.txt"), "edited\n").unwrap();
        let pre = PreSnap::capture(&repo, true, Some(&repo), &[repo.join("keep.txt")]);
        let diff = build_diff_text(&repo, true, hd.as_deref(), &pre, &[repo.join("keep.txt")]).unwrap();
        assert!(diff.contains("keep.txt") && diff.contains("+edited"));
        assert!(!pre.revert_if_mutated(), "unmutated repo must report false");

        fs::write(repo.join("keep.txt"), "corrupted_by_falsifier\n").unwrap();
        fs::create_dir_all(repo.join("nested/sub")).unwrap();
        fs::write(repo.join("nested/sub/stray.txt"), "junk\n").unwrap();
        fs::remove_file(repo.join("delme.txt")).unwrap();
        assert!(pre.revert_if_mutated(), "mutated repo must revert and report true");
        assert_eq!(fs::read_to_string(repo.join("keep.txt")).unwrap(), "edited\n");
        assert_eq!(fs::read_to_string(repo.join("delme.txt")).unwrap(), "stay\n");
        assert!(!repo.join("nested").exists(), "empty parent dirs of stray file must be cleaned");
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), idx_before, ".git/index must remain untouched");
        assert!(!pre.revert_if_mutated(), "second revert check must report false");
        let _ = fs::remove_dir_all(&repo);

        // 2. Non-git workspace: revert modified, deleted, and newly created nested files + diff cap.
        let ng = temp_dir("nongit-rev");
        fs::write(ng.join("a.txt"), "hello\n").unwrap();
        fs::write(ng.join("b.txt"), "world\n").unwrap();
        let pre_ng = PreSnap::capture(&ng, false, None, &[ng.join("a.txt")]);
        let ng_diff = build_diff_text(&ng, false, None, &pre_ng, &[ng.join("a.txt")]).unwrap();
        assert!(ng_diff.contains("=== a.txt ==="));
        assert!(!pre_ng.revert_if_mutated());

        fs::write(ng.join("a.txt"), "tampered\n").unwrap();
        fs::remove_file(ng.join("b.txt")).unwrap();
        fs::create_dir_all(ng.join("tmp_dir")).unwrap();
        fs::write(ng.join("tmp_dir/extra.txt"), "stray\n").unwrap();
        assert!(pre_ng.revert_if_mutated());
        assert_eq!(fs::read_to_string(ng.join("a.txt")).unwrap(), "hello\n");
        assert_eq!(fs::read_to_string(ng.join("b.txt")).unwrap(), "world\n");
        assert!(!ng.join("tmp_dir").exists());
        assert!(!pre_ng.revert_if_mutated());
        let _ = fs::remove_dir_all(&ng);
    }
}
