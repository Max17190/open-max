//! Track 3 deterministic randomized & exhaustive property tests covering:
//! Sessions, Warm Workers, Registry, Notes/ClosingCheck, Recall, Memory,
//! Skills, Templates, Doctor & Trust (`T3-01`..`T3-10`).
//! Loaded only under `#[cfg(test)]` (0 formatted non-test LOC).
#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::config::ApprovalMode;
use crate::doctor;
use crate::memory;
use crate::notes::{self, ClosingCheck};
use crate::recall;
use crate::registry::{self, Registry, ToolKind, ToolProtocol};
use crate::sessions::{self, TokenUsage};
use crate::skills;
use crate::state::{CancelToken, Core};
use crate::templates;
use crate::tools::OutputCaps;
use crate::transcript;
use crate::trust;
use crate::types::{AgentEvent, ChatMessage, ToolCall, ToolCallFunction};
use crate::worker::{self, WorkerKind};

// ---------------------------------------------------------------------------
// Deterministic SplitMix64 PRNG & TempDir RAII guard
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn gen_range(&mut self, lo: usize, hi: usize) -> usize {
        debug_assert!(lo < hi);
        lo + (self.next_u64() as usize % (hi - lo))
    }
    fn gen_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
    fn gen_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }
    fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.gen_range(0, items.len())]
    }
    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.gen_range(0, i + 1);
            slice.swap(i, j);
        }
    }
    fn gen_unicode(&mut self, max_chars: usize) -> String {
        const ALPHA: &[char] = &[
            'a', 'Z', '0', ' ', '\t', '\n', '\r', '\0', '\x1b', '/', '\\', '.', '"', '\'', '|',
            '&', ';', '>', '<', '$', '=', '(', ')', '{', '}', '#', '`', 'é', 'Ω', 'Σ', 'σ', 'ς',
            'Ж', '中', '…', '🦀',
        ];
        let len = self.gen_range(0, max_chars + 1);
        (0..len).map(|_| *self.choose(ALPHA)).collect()
    }
    fn gen_safe_text(&mut self, max_chars: usize) -> String {
        const ALPHA: &[char] = &[
            'a', 'b', 'c', 'X', '9', ' ', '-', '_', '.', ',', ':', '"', '\\', 'é', 'Σ', 'σ', 'ς',
            '中', '🦀',
        ];
        let len = self.gen_range(1, max_chars + 1);
        (0..len).map(|_| *self.choose(ALPHA)).collect()
    }
    fn gen_ident(&mut self, len: usize) -> String {
        const CH: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let mut s = String::with_capacity(len);
        s.push((b'a' + (self.next_u64() as u8 % 26)) as char);
        for _ in 1..len {
            s.push(*self.choose(CH) as char);
        }
        s
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("omx-p3-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn join(&self, p: impl AsRef<Path>) -> PathBuf {
        self.0.join(p)
    }
    fn write(&self, rel: impl AsRef<Path>, body: impl AsRef<[u8]>) -> PathBuf {
        let p = self.0.join(rel);
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(&p, body).unwrap();
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mk_tc(id: &str, name: &str, args: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: ToolCallFunction { name: name.into(), arguments: args.into() },
        extra_content: None,
    }
}

fn msg_sig(m: &ChatMessage) -> (&str, Option<&str>, Option<&str>, usize) {
    (
        m.role.as_str(),
        m.content.as_deref(),
        m.tool_call_id.as_deref(),
        m.tool_calls.as_ref().map_or(0, Vec::len),
    )
}

// ---------------------------------------------------------------------------
// T3-01: Apex v14a M5 & Session JSONL Durability, Torn-Write Healing,
//        Non-JSONL Rewrite & Index Ordering
// ---------------------------------------------------------------------------

#[test]
fn prop_t3_01_sessions_durability_torn_write_rollback_and_ordering() {
    let mut rng = Rng::new(0x5E55_1001_u64);
    let root = TempDir::new("t3-01");
    let (core, _rx) = Core::new(root.join("data")).unwrap();

    // 1. 150 randomized save / append / truncate-at-random-byte / external-replace / reload sequences.
    for iter in 0..150 {
        let proj = format!("/proj/p{}", iter % 7);
        let id = sessions::create(&core, proj).unwrap().id;
        sessions::attach(&core, &id).unwrap();

        let init_n = rng.gen_range(1, 5);
        let mut msgs: Vec<ChatMessage> = (0..init_n)
            .map(|k| {
                if k == 0 && rng.gen_bool() {
                    ChatMessage::system(format!("sys-{iter}-{}", rng.gen_safe_text(12)))
                } else if k % 2 == 1 {
                    ChatMessage::user(format!("u-{iter}-{k}-{}", rng.gen_safe_text(20)))
                } else {
                    ChatMessage::assistant(Some(format!("a-{iter}-{k}-{}", rng.gen_safe_text(20))), None)
                }
            })
            .collect();
        let mut persisted = 0usize;
        assert!(sessions::save_messages(&core, &id, &msgs, &mut persisted, false));
        assert_eq!(persisted, msgs.len());

        // Incremental appends (exercises persistent FD fast path).
        let extra = rng.gen_range(1, 4);
        for k in 0..extra {
            msgs.push(ChatMessage::user(format!("app-{iter}-{k}-{}", rng.gen_safe_text(18))));
            assert!(sessions::save_messages(&core, &id, &msgs, &mut persisted, false));
            assert_eq!(persisted, msgs.len());
        }

        let msg_path = PathBuf::from(sessions::messages_display(&core, &id));
        match iter % 5 {
            0 | 1 => {
                // Append a torn final line truncated at a random byte inside it, or NUL/UTF-8 torn bytes.
                let base_bytes = fs::read(&msg_path).unwrap();
                let victim = ChatMessage::assistant(
                    Some(format!("torn-{iter}-🦀-é-中-{}", rng.gen_safe_text(16))),
                    None,
                );
                let victim_line = serde_json::to_vec(&victim).unwrap();
                let frag: Vec<u8> = if rng.gen_bool() {
                    let cut = rng.gen_range(1, victim_line.len());
                    victim_line[..cut].to_vec()
                } else {
                    match rng.gen_range(0, 3) {
                        0 => vec![0u8; rng.gen_range(1, 16)],
                        1 => b"{\"role\":\"user\",\"content\":\"split-\xf0\x9f\x9f".to_vec(),
                        _ => b"{\"role\":\"user\",\"content\":\"half".to_vec(),
                    }
                };
                let mut combined = base_bytes.clone();
                combined.extend_from_slice(&frag);
                fs::write(&msg_path, &combined).unwrap();

                let loaded = sessions::load_messages(&core, &id)
                    .unwrap_or_else(|e| panic!("iter {iter}: torn tail must recover, got {e}; frag={frag:?}"))
                    .expect("existing transcript");
                assert_eq!(loaded.len(), msgs.len(), "iter {iter}: torn tail must be skipped");
                for (a, b) in loaded.iter().zip(&msgs) {
                    assert_eq!(msg_sig(a), msg_sig(b));
                }

                // Subsequent append heals the torn tail with 0 duplicates.
                let next_msg = ChatMessage::user(format!("healed-{iter}"));
                msgs.push(next_msg);
                assert!(sessions::save_messages(&core, &id, &msgs, &mut persisted, false));
                let healed = sessions::load_messages(&core, &id).unwrap().unwrap();
                assert_eq!(healed.len(), msgs.len(), "iter {iter}: healed transcript must have 0 duplicates");
                for (a, b) in healed.iter().zip(&msgs) {
                    assert_eq!(msg_sig(a), msg_sig(b));
                }
                let raw = fs::read_to_string(&msg_path).unwrap();
                assert_eq!(raw.lines().count(), msgs.len(), "iter {iter}: exact JSONL line count");
            }
            2 => {
                // Complete final line missing trailing newline: preserved & newline restored on append.
                let mut bytes = fs::read(&msg_path).unwrap();
                assert_eq!(bytes.pop(), Some(b'\n'));
                fs::write(&msg_path, &bytes).unwrap();
                let loaded = sessions::load_messages(&core, &id).unwrap().unwrap();
                assert_eq!(loaded.len(), msgs.len());
                msgs.push(ChatMessage::user(format!("after-nonl-{iter}")));
                assert!(sessions::save_messages(&core, &id, &msgs, &mut persisted, false));
                let reloaded = sessions::load_messages(&core, &id).unwrap().unwrap();
                assert_eq!(reloaded.len(), msgs.len());
                assert_eq!(msg_sig(reloaded.last().unwrap()), msg_sig(msgs.last().unwrap()));
            }
            3 => {
                // M5: direct write_append_rollback restores exact pre-write length & bytes on partial failure,
                // plus cached-FD events.jsonl & usage.jsonl rollback + external replacement detection.
                let rb_path = root.join(format!("rb-{iter}.jsonl"));
                let prefix = format!("{{\"init\":{iter}}}\n");
                fs::write(&rb_path, &prefix).unwrap();
                let payload = format!("{{\"rec\":\"{}\"}}\n", rng.gen_safe_text(24));
                let cut = rng.gen_range(0, payload.len() + 1);
                {
                    let mut f = OpenOptions::new().append(true).read(true).open(&rb_path).unwrap();
                    sessions::set_fail_append_after_for_test(Some(cut));
                    let res = sessions::write_append_rollback_for_test(
                        &mut f,
                        prefix.len() as u64,
                        payload.as_bytes(),
                    );
                    assert!(res.is_err(), "iter {iter}: injected partial write must fail");
                }
                assert_eq!(
                    fs::read_to_string(&rb_path).unwrap(),
                    prefix,
                    "iter {iter}: write_append_rollback must restore exact pre-write length & contents"
                );
                let _ = fs::remove_file(&rb_path);

                // Cached FD rollback & external replacement on events.jsonl and usage.jsonl.
                let ev_path = root.join(format!("data/sessions/{id}.events.jsonl"));
                sessions::record_receipts(&core, &id, vec![AgentEvent::Token { text: format!("e0-{iter}") }]);
                core.send_agent(&id, AgentEvent::Token { text: format!("e1-{iter}") });
                let cut_ev = rng.gen_range(1, 32);
                sessions::set_fail_append_after_for_test(Some(cut_ev));
                sessions::record_receipts(&core, &id, vec![AgentEvent::Token { text: format!("e2-{iter}") }]);
                let mut replayed = Vec::new();
                sessions::replay_events(&ev_path, &mut replayed).unwrap();
                let rep_s = String::from_utf8(replayed).unwrap();
                assert_eq!(rep_s.lines().count(), 3, "iter {iter}: 0 duplicates after events rollback: {rep_s}");

                // External replacement invalidates cached events FD cleanly.
                fs::remove_file(&ev_path).unwrap();
                sessions::record_receipts(&core, &id, vec![AgentEvent::Token { text: format!("e3-{iter}") }]);
                let mut rep2 = Vec::new();
                sessions::replay_events(&ev_path, &mut rep2).unwrap();
                let rep2_s = String::from_utf8(rep2).unwrap();
                assert_eq!(rep2_s.lines().count(), 1);
                assert!(rep2_s.contains(&format!("e3-{iter}")));

                let u1 = TokenUsage { ts: 1, prompt_tokens: 100, completion_tokens: 10, cached_tokens: Some(50), cache_write_tokens: None };
                let u2 = TokenUsage { ts: 2, prompt_tokens: 200, completion_tokens: 20, cached_tokens: Some(80), cache_write_tokens: None };
                let u3 = TokenUsage { ts: 3, prompt_tokens: 300, completion_tokens: 30, cached_tokens: None, cache_write_tokens: None };
                sessions::append_usage(&core, &id, &u1);
                sessions::set_fail_append_after_for_test(Some(rng.gen_range(1, 20)));
                sessions::append_usage(&core, &id, &u2);
                assert_eq!(sessions::load_usage(&core, &id), vec![u1, u2]);
                let upath = root.join(format!("data/sessions/{id}.usage.jsonl"));
                fs::remove_file(&upath).unwrap();
                sessions::append_usage(&core, &id, &u3);
                assert_eq!(sessions::load_usage(&core, &id), vec![u3]);
            }
            _ => {
                // External replacement with a valid shorter JSONL transcript + full rewrite.
                let replacement = [ChatMessage::user(format!("ext-{iter}"))];
                let line = serde_json::to_string(&replacement[0]).unwrap() + "\n";
                sessions::write_atomic(&msg_path, line.as_bytes()).unwrap();
                let loaded = sessions::load_messages(&core, &id).unwrap().unwrap();
                assert_eq!(loaded.len(), 1);
                assert_eq!(msg_sig(&loaded[0]), msg_sig(&replacement[0]));
                // Rewrite with a shorter slice succeeds on a valid existing file.
                let shrunk = vec![ChatMessage::user(format!("rewritten-{iter}"))];
                assert!(sessions::save_messages(&core, &id, &shrunk, &mut persisted, true));
                assert_eq!(persisted, 1);
                let after_rw = sessions::load_messages(&core, &id).unwrap().unwrap();
                assert_eq!(after_rw.len(), 1);
                assert_eq!(msg_sig(&after_rw[0]), msg_sig(&shrunk[0]));
            }
        }
        sessions::detach(&core, &id).unwrap();
    }

    // 2. Legacy JSON array blob prefixes fail closed & preserve original bytes on rewrite attempts.
    for (k, legacy) in [
        "[]",
        "[{\"role\":\"user\",\"content\":\"legacy\"}]",
        "[{\"role\":\"user\",\"content\":\"legacy\"}]\n",
        "[\n  {\"role\":\"user\",\"content\":\"pretty\"}\n]\n",
        "[{\"role\":\"user\",\"content\":\"truncated",
        "   [{\"role\":\"assistant\",\"content\":\"lead-space\"}]",
    ]
    .into_iter()
    .enumerate()
    {
        let id = sessions::create(&core, "/proj/legacy".into()).unwrap().id;
        let path = PathBuf::from(sessions::messages_display(&core, &id));
        fs::write(&path, legacy.as_bytes()).unwrap();
        assert!(sessions::load_messages(&core, &id).is_err(), "legacy case {k} must fail closed");
        let mut p = 0usize;
        assert!(
            !sessions::save_messages(&core, &id, &[ChatMessage::user("new")], &mut p, false),
            "legacy case {k}: append with persisted=0 must refuse"
        );
        assert!(
            !sessions::save_messages(&core, &id, &[ChatMessage::user("new")], &mut p, true),
            "legacy case {k}: rewrite over unvalidated legacy blob must refuse"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy, "legacy case {k}: original bytes must be preserved");
        sessions::detach(&core, &id).unwrap();
    }

    // 3. replace_atomic rejects empty and non-empty directory destinations & leaks zero .tmp files.
    let dir_parent = root.join("atomic-dirs");
    let empty_dest = dir_parent.join("empty-dir");
    let full_dest = dir_parent.join("full-dir");
    fs::create_dir_all(&empty_dest).unwrap();
    fs::create_dir_all(&full_dest).unwrap();
    fs::write(full_dest.join("keep.txt"), b"keep").unwrap();
    for dest in [&empty_dest, &full_dest] {
        let res = sessions::replace_atomic(dest, b"payload", 0o600, |_| Ok(()));
        assert!(res.is_err(), "replace_atomic must reject dir {}", dest.display());
        assert!(dest.is_dir(), "directory must remain intact");
    }
    assert_eq!(fs::read_to_string(full_dest.join("keep.txt")).unwrap(), "keep");
    let leaked_tmps: Vec<_> = fs::read_dir(&dir_parent)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leaked_tmps.is_empty(), "replace_atomic must clean up tmp files: {leaked_tmps:?}");

    // 4. Same-second multi-session creates: list is strictly newest-first, touch moves to front.
    let tie_proj = "/proj/same-second-order";
    let mut created = Vec::new();
    for _ in 0..12 {
        let m = sessions::create(&core, tie_proj.into()).unwrap();
        sessions::touch_at(&core, &m.id, 1_700_000_000);
        created.push(m.id);
    }
    let listed: Vec<String> = sessions::list(&core, tie_proj).unwrap().into_iter().map(|m| m.id).collect();
    let mut expected = created.clone();
    expected.reverse();
    assert_eq!(listed, expected, "same-second list must be strictly newest-first");

    let oldest = created[0].clone();
    sessions::touch(&core, &oldest);
    for id in &created {
        sessions::touch_at(&core, id, 1_700_000_000);
    }
    assert_eq!(
        sessions::latest(&core, tie_proj).unwrap().unwrap().id,
        oldest,
        "touched session must sort first even when timestamps tie"
    );

    // 5. discard_if_empty leaves 0 index entries for empty sessions, preserves backed sessions.
    let emp_proj = "/proj/discard-empty";
    let empty_id = sessions::create(&core, emp_proj.into()).unwrap().id;
    sessions::save_manifest(&core, &empty_id, &Registry::builtin_only().to_manifest());
    assert_eq!(sessions::discard_if_empty(&core, &empty_id), Ok(true));
    assert!(sessions::list(&core, emp_proj).unwrap().is_empty(), "discard_if_empty must leave 0 index entries");
    assert!(!root.join(format!("data/sessions/{empty_id}.manifest.json")).exists());
    assert!(!root.join(format!("data/sessions/{empty_id}.lock")).exists());

    let backed_id = sessions::create(&core, emp_proj.into()).unwrap().id;
    assert!(sessions::save_messages(&core, &backed_id, &[ChatMessage::user("hi")], &mut 0, false));
    assert_eq!(sessions::discard_if_empty(&core, &backed_id), Ok(false));
    assert_eq!(sessions::list(&core, emp_proj).unwrap().len(), 1);
    sessions::detach(&core, &backed_id).unwrap();

    // 6. Delete-then-attach refuses re-attach and blocks sidecar resurrection (serial + concurrent race).
    for r in 0..16 {
        let did = sessions::create(&core, "/proj/del-race".into()).unwrap().id;
        sessions::attach(&core, &did).unwrap();
        assert!(sessions::save_messages(&core, &did, &[ChatMessage::user("bye")], &mut 0, false));
        sessions::delete(&core, &did).unwrap();
        assert!(sessions::attach(&core, &did).is_err(), "round {r}: deleted session must refuse re-attach");
        // Late writes on a deleted session stay silent no-ops and MUST NOT resurrect `.lock` or owners!
        sessions::save_messages(&core, &did, &[ChatMessage::user("ghost")], &mut 0, true);
        sessions::append_usage(&core, &did, &TokenUsage { ts: 1, prompt_tokens: 1, completion_tokens: 1, ..Default::default() });
        core.send_agent(&did, AgentEvent::Token { text: "ghost".into() });
        assert!(
            sessions::attach(&core, &did).is_err(),
            "round {r}: late writes must not resurrect session ownership for subsequent attach"
        );
        for ext in ["messages.json", "manifest.json", "compaction.jsonl", "archive.jsonl", "usage.jsonl", "events.jsonl", "lock"] {
            assert!(
                !root.join(format!("data/sessions/{did}.{ext}")).exists(),
                "round {r}: deleted session resurrected {ext}"
            );
        }
    }

    // Concurrent delete vs attach on the same Core: once delete finishes, attach fails and lock stays absent.
    for _ in 0..10 {
        let cid = sessions::create(&core, "/proj/conc-del".into()).unwrap().id;
        let bar = Arc::new(std::sync::Barrier::new(2));
        let (c1, id1, b1) = (core.clone(), cid.clone(), bar.clone());
        let t_del = std::thread::spawn(move || {
            b1.wait();
            sessions::delete(&c1, &id1)
        });
        let (c2, id2, b2) = (core.clone(), cid.clone(), bar.clone());
        let t_att = std::thread::spawn(move || {
            b2.wait();
            sessions::attach(&c2, &id2)
        });
        let del_res = t_del.join().unwrap();
        let att_res = t_att.join().unwrap();
        if del_res.is_ok() {
            assert!(sessions::attach(&core, &cid).is_err(), "post-delete attach must fail");
            assert!(!root.join(format!("data/sessions/{cid}.lock")).exists());
        } else {
            assert!(att_res.is_ok(), "if delete didn't win, attach must have");
            sessions::delete(&core, &cid).unwrap();
            assert!(sessions::attach(&core, &cid).is_err());
        }
    }
}

// ---------------------------------------------------------------------------
// T3-02: Session Resume Tool-Call Graph Repair (`apply_resume_edits` / `load_messages`)
// ---------------------------------------------------------------------------

#[test]
fn prop_t3_02_session_resume_tool_call_graph_repair() {
    let mut rng = Rng::new(0x5E55_1002_u64);
    let root = TempDir::new("t3-02");
    let proj = root.join("proj");
    fs::create_dir_all(&proj).unwrap();
    let (core, _rx) = Core::new(root.join("data")).unwrap();

    // Seed one valid system prompt + manifest so most iterations run fast on the warm manifest path,
    // while ~20% omit system prompt to exercise needs_system + ResumeEdit::Insert(0).
    let seed_id = sessions::create(&core, proj.display().to_string()).unwrap().id;
    let seed_data = transcript::build_session_data(&core, &seed_id, &proj).unwrap();
    let base_sys = seed_data.messages[0].clone();
    let base_manifest = seed_data.registry.to_manifest();
    sessions::detach(&core, &seed_id).unwrap();

    let assert_graph_valid = |msgs: &[ChatMessage], ctx: &str| {
        let mut i = 0usize;
        while i < msgs.len() {
            let m = &msgs[i];
            assert_ne!(m.role, "tool", "{ctx}: orphan tool message at idx {i}: {m:?}");
            let calls: Vec<&str> = if m.role == "assistant" {
                m.tool_calls.iter().flatten().map(|c| c.id.as_str()).collect()
            } else {
                Vec::new()
            };
            i += 1;
            if calls.is_empty() {
                continue;
            }
            let start = i;
            while msgs.get(i).is_some_and(|x| x.role == "tool") {
                i += 1;
            }
            let run = &msgs[start..i];
            assert_eq!(
                run.len(),
                calls.len(),
                "{ctx}: assistant tool_calls ({calls:?}) vs immediately following tool replies ({run:?})"
            );
            let mut seen = HashSet::new();
            for tm in run {
                let tid = tm.tool_call_id.as_deref().unwrap_or_else(|| panic!("{ctx}: tool reply missing id"));
                assert!(calls.contains(&tid), "{ctx}: unexpected tool_call_id {tid} not in {calls:?}");
                assert!(seen.insert(tid), "{ctx}: duplicate tool_call_id {tid} in run");
            }
            for cid in &calls {
                assert!(seen.contains(cid), "{ctx}: missing tool reply for call id {cid}");
            }
        }
    };

    // 1. 300 random transcripts with partial, reordered, duplicate, and orphan tool replies.
    for case in 0..300 {
        let mut msgs = Vec::new();
        let has_sys = case % 5 != 0;
        if has_sys {
            msgs.push(base_sys.clone());
        }
        let mut next_call_num = 0usize;
        let mut user_markers: Vec<(usize, String)> = Vec::new();
        // Track runs that were already valid so we can verify they remain untouched.
        let mut valid_runs: Vec<(String, Vec<(String, String)>)> = Vec::new();

        let steps = rng.gen_range(1, 9);
        for s in 0..steps {
            let kind = rng.gen_range(0, 5);
            match kind {
                0 => {
                    let tag = format!("user-{case}-{s}");
                    user_markers.push((msgs.len(), tag.clone()));
                    msgs.push(ChatMessage::user(tag));
                }
                1 => {
                    // Orphan tool reply after non-assistant or assistant-without-calls.
                    let orphan_id = format!("orphan-{case}-{s}");
                    let mut tm = ChatMessage::tool(&orphan_id, format!("stray-{s}"));
                    if rng.gen_bool() {
                        tm.tool_call_id = None;
                    }
                    msgs.push(tm);
                }
                _ => {
                    let n_calls = rng.gen_range(0, 6);
                    let mut call_ids = Vec::with_capacity(n_calls);
                    let mut calls = Vec::with_capacity(n_calls);
                    for _ in 0..n_calls {
                        let cid = format!("c_{case}_{next_call_num}");
                        next_call_num += 1;
                        calls.push(mk_tc(&cid, "read_file", "{}"));
                        call_ids.push(cid);
                    }
                    let asst_tag = format!("asst-{case}-{s}");
                    msgs.push(ChatMessage::assistant(
                        Some(asst_tag.clone()),
                        (!calls.is_empty()).then_some(calls),
                    ));
                    if call_ids.is_empty() {
                        if rng.gen_bool() {
                            msgs.push(ChatMessage::tool(format!("stray-no-call-{s}"), "stray"));
                        }
                        continue;
                    }
                    let mode = rng.gen_range(0, 5);
                    if mode == 0 {
                        // Already-paired valid run (possibly reordered) — must stay untouched!
                        let mut perm = call_ids.clone();
                        rng.shuffle(&mut perm);
                        let mut expected = Vec::new();
                        for cid in perm {
                            let body = format!("ok-valid-{cid}");
                            expected.push((cid.clone(), body.clone()));
                            msgs.push(ChatMessage::tool(cid, body));
                        }
                        valid_runs.push((asst_tag, expected));
                    } else {
                        // Partial / reordered / duplicate / orphan mix.
                        let mut pool: Vec<String> = Vec::new();
                        for cid in &call_ids {
                            match rng.gen_range(0, 4) {
                                0 => {} // dropped (missing)
                                1 => pool.push(cid.clone()),
                                2 => {
                                    // duplicate reply
                                    pool.push(cid.clone());
                                    pool.push(cid.clone());
                                }
                                _ => pool.push(cid.clone()),
                            }
                        }
                        if rng.gen_bool() {
                            pool.push(format!("rogue-{case}-{s}"));
                        }
                        rng.shuffle(&mut pool);
                        for tid in pool {
                            msgs.push(ChatMessage::tool(tid.clone(), format!("reply-{tid}")));
                        }
                    }
                }
            }
        }

        let id = sessions::create(&core, proj.display().to_string()).unwrap().id;
        if has_sys {
            sessions::save_manifest(&core, &id, &base_manifest);
        }
        assert!(sessions::save_messages(&core, &id, &msgs, &mut 0, true));

        // Record a subset of user_markers as resume_points to verify apply_resume_edits tracking.
        let mut tracked_users = Vec::new();
        for &(idx, ref tag) in &user_markers {
            if idx > 0 && rng.gen_bool() {
                sessions::record_resume_point(&core, &id, idx as u64);
                tracked_users.push(tag.clone());
            }
        }
        sessions::detach(&core, &id).unwrap();

        let data = transcript::build_session_data(&core, &id, &proj)
            .unwrap_or_else(|e| panic!("case {case}: build_session_data failed: {e}"));
        let ctx = format!("case {case}");
        assert_graph_valid(&data.messages, &ctx);

        // Persisted transcript on disk also satisfies graph invariant.
        let on_disk = sessions::load_messages(&core, &id).unwrap().unwrap();
        assert_graph_valid(&on_disk, &format!("{ctx} on_disk"));
        assert_eq!(on_disk.len(), data.messages.len());

        // Already-paired valid runs remain completely untouched (same IDs, content, and order).
        for (asst_tag, expected_run) in &valid_runs {
            let pos = data
                .messages
                .iter()
                .position(|m| m.role == "assistant" && m.content.as_deref() == Some(asst_tag.as_str()))
                .unwrap_or_else(|| panic!("{ctx}: missing assistant {asst_tag}"));
            let actual: Vec<(String, String)> = data.messages[pos + 1..pos + 1 + expected_run.len()]
                .iter()
                .map(|m| (m.tool_call_id.clone().unwrap(), m.content.clone().unwrap()))
                .collect();
            assert_eq!(&actual, expected_run, "{ctx}: already-paired valid run mutated");
        }

        // Every recorded resume_point still points to its exact surviving user message.
        let meta = sessions::meta(&core, &id).unwrap();
        assert_eq!(meta.resume_points.len(), tracked_users.len(), "{ctx}: resume_points count");
        for (&rp, tag) in meta.resume_points.iter().zip(&tracked_users) {
            let m = &data.messages[rp as usize];
            assert_eq!(m.role, "user", "{ctx}: resume_point {rp} should point to user");
            assert_eq!(m.content.as_deref(), Some(tag.as_str()), "{ctx}: resume_point drifted");
        }

        // Idempotence: second resume produces identical messages and zero extra edits.
        sessions::detach(&core, &id).unwrap();
        let data2 = transcript::build_session_data(&core, &id, &proj).unwrap();
        assert_eq!(data2.messages.len(), data.messages.len(), "{ctx}: repair must be idempotent");
        assert!(data2.deferred_resume_edits.is_empty());
        sessions::detach(&core, &id).unwrap();
    }

    // 2. Missing vs empty & wholly-corrupt JSONL files.
    let missing_id = sessions::create(&core, proj.display().to_string()).unwrap().id;
    assert!(
        sessions::load_messages(&core, &missing_id).unwrap().is_none(),
        "missing transcript must return Ok(None)"
    );
    sessions::detach(&core, &missing_id).unwrap();

    for c in 0..40 {
        let cid = sessions::create(&core, proj.display().to_string()).unwrap().id;
        let path = PathBuf::from(sessions::messages_display(&core, &cid));
        let corrupt: Vec<u8> = match c % 6 {
            0 => Vec::new(),
            1 => b"   \n\t\n  ".to_vec(),
            2 => b"{\"role\":\"user\",\"content\":\"torn".to_vec(),
            3 => b"not json at all\nstill broken\n".to_vec(),
            4 => vec![0xff, 0xfe, 0xfd, b'\n'],
            _ => format!("{{\"role\":{}}}\n", rng.gen_range(0, 100)).into_bytes(),
        };
        fs::write(&path, &corrupt).unwrap();
        let res = sessions::load_messages(&core, &cid);
        assert!(
            res.is_err() && res.ok().flatten().is_none(),
            "corrupt case {c}: empty/corrupt JSONL must fail closed (never Ok(Some))"
        );
        assert_eq!(fs::read(&path).unwrap(), corrupt, "corrupt case {c}: bytes must be preserved");
        sessions::detach(&core, &cid).unwrap();
    }
}

// ---------------------------------------------------------------------------
// T3-03: Apex v14a H1/L4 & v13 Greptile Warm Worker Nonce, CR/LF Framing
//        Guard & Python Isolation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t3_03_warm_worker_nonce_crlf_guard_and_python_isolation() {
    let mut rng = Rng::new(0x5E55_1003_u64);

    // 1. 200 calls to shell_nonce(): 32 lowercase hex, UUIDv4 [12]=='4', RFC 4122 [16] in 8/9/a/b, all unique.
    let mut seen_nonces = HashSet::with_capacity(200);
    for i in 0..200 {
        let n = worker::shell_nonce();
        assert_eq!(n.len(), 32, "nonce {i} len: {n}");
        assert!(
            n.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "nonce {i} must be lowercase hex: {n}"
        );
        assert_eq!(n.as_bytes()[12], b'4', "nonce {i} must be UUIDv4: {n}");
        assert!(
            matches!(n.as_bytes()[16], b'8' | b'9' | b'a' | b'b'),
            "nonce {i} must have RFC 4122 variant: {n}"
        );
        assert!(seen_nonces.insert(n), "nonce {i} collided");
    }

    // 2. 400 random (cwd, path, image_dir, stdin) tuples for shell_framing_bad.
    for i in 0..400 {
        let mut fields: [String; 4] = std::array::from_fn(|_| {
            // Strip CR/LF first so we get ~50% clean and ~50% dirty tuples.
            rng.gen_unicode(20).replace(['\n', '\r'], "_")
        });
        let inject = rng.gen_bool();
        if inject {
            let slot = rng.gen_range(0, 4);
            let bad_ch = if rng.gen_bool() { '\n' } else { '\r' };
            let chars: Vec<char> = fields[slot].chars().collect();
            let pos = rng.gen_range(0, chars.len() + 1);
            let mut s = String::new();
            for (idx, ch) in chars.into_iter().enumerate() {
                if idx == pos {
                    s.push(bad_ch);
                }
                s.push(ch);
            }
            if pos == fields[slot].chars().count() {
                s.push(bad_ch);
            }
            fields[slot] = s;
        }
        let expected = fields.iter().any(|f| f.contains(['\n', '\r']));
        assert_eq!(expected, inject, "tuple {i} construction");
        let got = worker::shell_framing_bad_for_test(
            Path::new(&fields[0]),
            &fields[1],
            &fields[2],
            &fields[3],
        );
        assert_eq!(got, expected, "tuple {i}: fields={fields:?}");
    }

    // Live check through worker::call_tool(WorkerKind::Shell) rejects CR/LF framing without spawning.
    let cancel = Arc::new(CancelToken::default());
    let caps = OutputCaps::default();
    let root = TempDir::new("t3-03");
    let (data, proj) = (root.join("data"), root.join("proj"));
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(proj.join("sub")).unwrap();
    for (cwd_s, script_s) in [("/tmp/a\nb", "ok.sh"), ("/tmp/a\rb", "ok.sh"), ("/tmp", "bad\n.sh"), ("/tmp", "bad\r.sh")] {
        let res = worker::call_tool(
            WorkerKind::Shell,
            "sh_bad",
            Path::new(script_s),
            "sha",
            &json!({}),
            &[],
            &data,
            Path::new(cwd_s),
            2,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await;
        assert!(res.is_err(), "CR/LF shell framing must trigger fallback Err(()): ({cwd_s:?}, {script_s:?})");
    }

    // 3. Warm Python worker multi-call mutating sys.path & logging.disable(CRITICAL) resets cleanly on SAME PID.
    root.write(
        "proj/.openmax/tools/mutator.py",
        concat!(
            "# @openmax {\"description\":\"mutates sys.path, logging, env, cwd\"}\n",
            "import logging, os, sys\n",
            "def run(tag: str) -> str:\n",
            "    sys.path.append(f'/omx-bogus-{tag}')\n",
            "    logging.disable(logging.CRITICAL)\n",
            "    os.environ['OMX_POLLUTED'] = tag\n",
            "    os.chdir('sub')\n",
            "    return f'{os.getpid()}|{len(sys.path)}'\n",
        ),
    );
    root.write(
        "proj/.openmax/tools/probe.py",
        concat!(
            "# @openmax {\"description\":\"verifies clean restore on warm worker\"}\n",
            "import logging, os, sys\n",
            "def run() -> str:\n",
            "    bogus = [p for p in sys.path if p.startswith('/omx-bogus-')]\n",
            "    env_leaked = 'OMX_POLLUTED' in os.environ\n",
            "    logging.basicConfig(level=logging.INFO, format='LOGALIVE:%(message)s')\n",
            "    logging.info('ok')\n",
            "    return f'{os.getpid()}|{len(sys.path)}|{len(bogus)}|{env_leaked}|{os.path.basename(os.getcwd())}'\n",
        ),
    );

    // 4. "invalid worker JSON" executes strictly once (never cold-retried) on both ndjson & PythonBin workers.
    let tick_ndjson = proj.join("ndjson_ticks.log");
    root.write(
        "proj/bad_ndjson.py",
        format!(
            "import sys\n_ = sys.stdin.readline()\nopen({:?}, 'a').write('tick\\n')\nsys.stdout.write('NOT_JSON\\n')\nsys.stdout.flush()\n",
            tick_ndjson.display().to_string()
        ),
    );
    root.write(
        "proj/.openmax/tools/bad_ndjson.toml",
        "name = \"bad_ndjson\"\ndescription = \"emits invalid JSON\"\nprotocol = \"ndjson\"\ncommand = \"python3\"\nargs = [\"bad_ndjson.py\"]\n",
    );

    let tick_py = proj.join("py_ticks.log");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_py = root.write(
            "proj/fake_py.sh",
            format!(
                "#!/bin/sh\nprintf '{{\"ready\":1}}\\n'\nIFS= read -r _line\nprintf 'pytick\\n' >> '{}'\nprintf 'CORRUPT_JSON\\n'\n",
                tick_py.display()
            ),
        );
        fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();
        root.write("proj/noop.py", "print('should never cold retry')\n");
        root.write(
            "proj/.openmax/tools/bad_py_json.toml",
            "name = \"bad_py_json\"\ndescription = \"bad worker json\"\ncommand = \"./fake_py.sh\"\nargs = [\"noop.py\"]\n",
        );
    }

    let reg = Registry::build(&data, &proj);
    let mut first_pid: Option<String> = None;
    let mut base_path_len: Option<String> = None;
    let proj_base = proj.file_name().unwrap().to_str().unwrap();

    for round in 0..3 {
        let m = reg
            .execute("mutator", &json!({"tag": format!("r{round}")}), &data, &proj, caps, cancel.clone())
            .await;
        assert!(m.ok, "round {round} mutator failed: {}", m.output);
        let m_pid = m.output.trim().split('|').next().unwrap().to_string();

        let p = reg
            .execute("probe", &json!({}), &data, &proj, caps, cancel.clone())
            .await;
        assert!(p.ok, "round {round} probe failed: {}", p.output);
        assert!(
            p.output.contains("LOGALIVE:ok"),
            "round {round}: logging.disable(CRITICAL) must reset cleanly: {}",
            p.output
        );
        let last_line = p.output.lines().find(|l| l.contains('|')).unwrap();
        let parts: Vec<&str> = last_line.trim().split('|').collect();
        assert_eq!(parts.len(), 5, "unexpected probe output: {}", p.output);
        assert_eq!(parts[0], m_pid, "round {round}: probe must reuse same warm Python PID");
        assert_eq!(parts[2], "0", "round {round}: bogus sys.path entry leaked");
        assert_eq!(parts[3], "False", "round {round}: os.environ mutation leaked");
        assert_eq!(parts[4], proj_base, "round {round}: os.chdir mutation leaked");
        if let Some(ref pid0) = first_pid {
            assert_eq!(pid0, parts[0], "round {round}: worker PID must stay warm across rounds");
            assert_eq!(base_path_len.as_deref(), Some(parts[1]), "round {round}: sys.path length grew");
        } else {
            first_pid = Some(parts[0].to_string());
            base_path_len = Some(parts[1].to_string());
        }
    }

    let bad = reg
        .execute("bad_ndjson", &json!({}), &data, &proj, caps, cancel.clone())
        .await;
    assert!(!bad.ok && bad.output.contains("invalid worker JSON"), "bad={:?}", bad.output);
    assert_eq!(
        fs::read_to_string(&tick_ndjson).unwrap().lines().count(),
        1,
        "invalid worker JSON (ndjson) must execute strictly once, never cold-retried"
    );

    #[cfg(unix)]
    {
        let bad_py = worker::call_tool(
            WorkerKind::PythonBin("./fake_py.sh".into()),
            "bad_py_json",
            Path::new("noop.py"),
            "sha1",
            &json!({}),
            &[],
            &data,
            &proj,
            5,
            caps,
            cancel.clone(),
            Some(&[]),
            None,
        )
        .await;
        let out = bad_py.expect("invalid worker JSON must return Ok(ToolOutcome::err), not Err(()) cold-retry");
        assert!(!out.ok && out.output.contains("invalid worker JSON"), "out={:?}", out.output);
        assert_eq!(
            fs::read_to_string(&tick_py).unwrap().lines().count(),
            1,
            "invalid worker JSON (PythonScript) must execute strictly once, never cold-retried"
        );
    }
}

// ---------------------------------------------------------------------------
// T3-04: Apex v14a H5, v10 #10 & v12.2 Python/Shell Warm-Safety Lexer,
//        Single-File Scripts & `.toml > .json` Precedence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t3_04_warm_safety_lexer_single_file_scripts_and_toml_precedence() {
    let mut rng = Rng::new(0x5E55_1004_u64);

    // 1. 250 fuzzed Python scripts for python_src_is_warm_safe.
    const PY_SAFE_BLOCKS: &[&str] = &[
        "# def run(x): os.system('rm -rf /')\n",
        "'''subprocess.Popen(['sh']) os.read(0)'''\n",
        "\"\"\"ctypes.CDLL('libc') os.fork()\"\"\"\n",
        "msg = f'escaped {{os.read(0)}} and {{subprocess}}'\n",
        "import os, sys\nos.chdir('.')\n",
        "if __name__ == '__main__':\n    sys.exit(0)\n",
        "async def run(x: int) -> str:\n    return f'val={x} 🦀 é 中'\n",
        "s = r\"raw string \\\" os.execv('a', [])\"\n",
        "name_os = 'os.read(0)'\n",
        "class Foo:\n    read = 1\n    def m(self): return self.read\n",
    ];
    const PY_UNSAFE_SNIPPETS: &[&str] = &[
        "os.read(0)\n",
        "os.write(1, b'x')\n",
        "os.system('true')\n",
        "os.popen('true')\n",
        "os.fork()\n",
        "os.execvp('sh', ['sh'])\n",
        "os.spawnl(0, 'sh')\n",
        "os.dup2(1, 2)\n",
        "import subprocess\n",
        "import multiprocessing\n",
        "import ctypes\n",
        "import pty\n",
        "import os as o\n",
        "import sys, os as o\n",
        "from os import read\n",
        "from os import (\n    system,\n)\n",
        "from os import *\n",
        "x = f\"{os.read(0)}\"\n",
        "x = f\"{f'{os.read(0)}'}\"\n",
        "x = f\"{1:{os.fork()}}\"\n",
        "x = f\"\"\"{os.system('x')}\"\"\"\n",
        "x = f'{1}' + os.read(0)\n",
    ];

    for i in 0..250 {
        let mut src = String::new();
        let n_parts = rng.gen_range(1, 6);
        for _ in 0..n_parts {
            src.push_str(rng.choose(PY_SAFE_BLOCKS));
        }
        let inject_unsafe = rng.gen_bool();
        if inject_unsafe {
            src.push_str(rng.choose(PY_UNSAFE_SNIPPETS));
            src.push_str(rng.choose(PY_SAFE_BLOCKS));
        }
        let safe = registry::python_src_is_warm_safe(&src);
        if inject_unsafe {
            assert!(!safe, "py case {i}: unsafe script must return false:\n{src}");
        } else {
            assert!(safe, "py case {i}: safe script must return true:\n{src}");
        }
    }

    // 2. 250 fuzzed Shell scripts for shell_src_is_warm_safe.
    const SH_SAFE_BLOCKS: &[&str] = &[
        "IFS= read -r line\n",
        "printf 'ok:%s\\n' \"${line:-empty}\"\n",
        "len=${#line}\n",
        "echo \"$len\" 2>&1\n",
        "# eval 'rm -rf /' && exec /bin/sh && [[ 1 -eq 1 ]]\n",
        "msg='eval exec trap source ${x/a/b} $(bad)'\n",
        "case \"$line\" in *ok*) echo yes ;; *) echo no ;; esac\n",
        "x=\"${foo:+bar}\"\n",
    ];
    const SH_UNSAFE_SNIPPETS: &[&str] = &[
        "eval 'echo hi'\n",
        "exec /bin/true\n",
        "trap 'echo x' EXIT\n",
        "source ./helper.sh\n",
        ". ./helper.sh\n",
        "set -o pipefail\n",
        "set -euo pipefail\n",
        "[[ -n \"$x\" ]] && echo ok\n",
        "(( x = 1 + 2 ))\n",
        "echo \"${x/a/b}\"\n",
        "echo ${x:0:2}\n",
        "echo ${x,,}\n",
        "echo $BASH_VERSION\n",
        "echo $$\n",
        "echo $0\n",
        "echo hi &> out.txt\n",
        "echo \"$(sleep 1 &)\"\n",
        "echo \"`id`\"\n",
        "\\eval echo pwn\n",
        "read -a arr\n",
        "printf -v out '%s' hi\n",
        "echo {1..5}\n",
        "echo $'hello'\n",
        "echo ok >&3\n",
        "sleep 1 &\n",
        "echo 'unclosed quote\n",
    ];

    for i in 0..250 {
        let mut src = String::new();
        let bad_shebang = i % 10 == 0;
        if bad_shebang {
            src.push_str(rng.choose(&["#!/bin/bash\n", "#!/usr/bin/env bash\n", "#!/bin/sh -e\n"]));
        } else if rng.gen_bool() {
            src.push_str(rng.choose(&["#!/bin/sh\n", "#!/usr/bin/env sh\n"]));
        }
        for _ in 0..rng.gen_range(1, 5) {
            src.push_str(rng.choose(SH_SAFE_BLOCKS));
        }
        let inject_unsafe = bad_shebang || rng.gen_bool();
        if inject_unsafe && !bad_shebang {
            src.push_str(rng.choose(SH_UNSAFE_SNIPPETS));
        }
        let safe = registry::shell_src_is_warm_safe(&src);
        if inject_unsafe {
            assert!(!safe, "sh case {i}: unsafe script must return false:\n{src}");
        } else {
            assert!(safe, "sh case {i}: safe script must return true:\n{src}");
        }
    }

    // Random Unicode fuzz on both lexers: zero panics guaranteed.
    for _ in 0..100 {
        let fuzz = rng.gen_unicode(80);
        let _ = registry::python_src_is_warm_safe(&fuzz);
        let _ = registry::shell_src_is_warm_safe(&fuzz);
    }

    // 3. Multi-byte UTF-8 straddling byte 256 after #! on non-exec (0644) scripts + explicit header & isolate=true.
    let root = TempDir::new("t3-04");
    let (data, proj) = (root.join("data"), root.join("proj"));
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&proj).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for off in 0..24 {
            let shebang = if off % 2 == 0 { "#!/usr/bin/env bash\n" } else { "#!/usr/bin/env python3\n" };
            let want_interp = if off % 2 == 0 { "bash" } else { "python3" };
            let mut body = String::from(shebang);
            body.push_str("# ");
            for _ in 0..(off % 6) {
                body.push('a');
            }
            let ch = *rng.choose(&["é", "中", "🦀"]);
            while body.len() < 270 {
                body.push_str(ch);
            }
            body.push_str("\necho ok\n");
            let rel = format!("scripts/u256_{off}.sh");
            let p = root.write(format!("proj/{rel}"), &body);
            fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
            let resolved = registry::resolve_nonexec_local_script_for_test(&proj, &format!("./{rel}"))
                .unwrap_or_else(|| panic!("off {off}: must resolve shebang across byte-256 UTF-8"));
            assert_eq!(resolved.0, want_interp, "off {off}: wrong interpreter");
        }
    }

    // Single-file .py with explicit command/args, # def run + __main__, async def run, and isolate=true at 0644.
    root.write(
        "proj/.openmax/tools/explicit_hdr.py",
        concat!(
            "# @openmax {\"description\":\"explicit cmd\",\"command\":\"/bin/echo\",\"args\":[\"HDR_EXPLICIT\"]}\n",
            "raise RuntimeError('must not run py body')\n",
        ),
    );
    let once_log = proj.join("once_main.log");
    root.write(
        "proj/.openmax/tools/comment_def_run.py",
        format!(
            concat!(
                "# @openmax {{\"description\":\"comment def run\",\"isolate\":true}}\n",
                "# def run(): pass\n",
                "import sys\n",
                "_ = sys.stdin.read()\n",
                "if __name__ == '__main__':\n",
                "    open({:?}, 'a').write('once\\n')\n",
                "    print('MAIN_OK')\n",
            ),
            once_log.display().to_string()
        ),
    );
    root.write(
        "proj/.openmax/tools/async_tool.py",
        concat!(
            "# @openmax {\"description\":\"async run\"}\n",
            "async def run(x: int) -> str:\n",
            "    return f'async:{x + 1}'\n",
        ),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let iso_p = root.write(
            "proj/scripts/iso_644.py",
            "#!/usr/bin/env python3\nimport os, sys\n_ = sys.stdin.read()\nprint(os.getpid())\n",
        );
        fs::set_permissions(&iso_p, fs::Permissions::from_mode(0o644)).unwrap();
        root.write(
            "proj/.openmax/tools/iso_644.toml",
            "description = \"iso 0644\"\ncommand = \"./scripts/iso_644.py\"\nisolate = true\n",
        );
    }

    let reg = Registry::build(&data, &proj);
    let caps = OutputCaps::default();
    let cancel = Arc::new(CancelToken::default());

    let ToolKind::External(ref eh) = reg.get("explicit_hdr").unwrap().kind else { panic!() };
    assert_eq!(eh.protocol, ToolProtocol::Oneshot);
    assert_eq!(eh.command, "/bin/echo");
    let r_eh = reg.execute("explicit_hdr", &json!({}), &data, &proj, caps, cancel.clone()).await;
    assert!(r_eh.ok && r_eh.output.trim() == "HDR_EXPLICIT", "r_eh={:?}", r_eh.output);

    let r_main = reg.execute("comment_def_run", &json!({}), &data, &proj, caps, cancel.clone()).await;
    assert!(r_main.ok && r_main.output.trim() == "MAIN_OK", "r_main={:?}", r_main.output);
    assert_eq!(fs::read_to_string(&once_log).unwrap().lines().count(), 1);

    let r_async = reg.execute("async_tool", &json!({"x": 41}), &data, &proj, caps, cancel.clone()).await;
    assert!(r_async.ok && r_async.output.trim() == "async:42", "r_async={:?}", r_async.output);

    #[cfg(unix)]
    {
        let restored = Registry::from_manifest(reg.to_manifest());
        let p1 = restored.execute("iso_644", &json!({}), &data, &proj, caps, cancel.clone()).await;
        let p2 = restored.execute("iso_644", &json!({}), &data, &proj, caps, cancel.clone()).await;
        assert!(p1.ok && p2.ok && p1.output.trim() != p2.output.trim(), "isolate=true 0644 must spawn fresh PIDs");
    }

    // 4. Same-dir (foo.toml [valid/broken], foo.json) precedence across 24 randomized cases.
    for c in 0..24 {
        let sub = TempDir::new("t3-04-prec");
        let (d, p) = (sub.join("data"), sub.join("proj"));
        fs::create_dir_all(&d).unwrap();
        let tname = format!("tool_{}", rng.gen_ident(6));
        let toml_valid = rng.gen_bool();
        let json_valid = rng.gen_bool();
        let json_body = if json_valid {
            format!(r#"{{"name":"{tname}","description":"from_json","command":"/bin/true"}}"#)
        } else {
            format!(r#"{{"name":"{tname}","description":"broken_json"}}"#)
        };
        let toml_body = if toml_valid {
            format!("name = \"{tname}\"\ndescription = \"from_toml\"\ncommand = \"/bin/true\"\n")
        } else {
            format!("name = \"{tname}\"\ndescription = \"broken_toml\"\n")
        };
        sub.write(format!("proj/.openmax/tools/{tname}.json"), &json_body);
        sub.write(format!("proj/.openmax/tools/{tname}.toml"), &toml_body);

        let snap = registry::capture_extensions(&d, &p);
        let found = snap.external_for_test().iter().find(|t| t.name == tname);
        match (toml_valid, json_valid) {
            (true, _) => {
                assert_eq!(found.map(|t| t.description.as_str()), Some("from_toml"), "case {c}: valid .toml must win");
            }
            (false, true) => {
                assert!(found.is_none(), "case {c}: broken .toml must shadow/withhold valid .json");
                assert!(
                    snap.broken.iter().any(|(bp, msg)| bp.ends_with(format!("{tname}.toml")) && msg.contains("withheld")),
                    "case {c}: broken .toml must explain withholding: {:?}",
                    snap.broken
                );
            }
            (false, false) => {
                assert!(found.is_none(), "case {c}: both broken must load nothing");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T3-05: Deep Params JSON Schema Validation, `doctor::shell_quote` &
//        Single-Line Report Hygiene
// ---------------------------------------------------------------------------

fn gen_valid_schema(rng: &mut Rng, depth: usize) -> Value {
    if depth <= 1 {
        let ty = *rng.choose(&["string", "integer", "number", "boolean", "null"]);
        let mut m = Map::new();
        m.insert("type".into(), json!(ty));
        if rng.gen_bool() {
            m.insert("description".into(), json!("leaf"));
        }
        return Value::Object(m);
    }
    match rng.gen_range(0, 3) {
        0 => json!({"type": "array", "items": gen_valid_schema(rng, depth - 1)}),
        1 => {
            let k1 = format!("p{}", rng.gen_range(0, 9));
            let k2 = format!("q{}", rng.gen_range(0, 9));
            let mut props = Map::new();
            props.insert(k1.clone(), gen_valid_schema(rng, depth - 1));
            if rng.gen_bool() && depth <= 5 {
                props.insert(k2.clone(), json!({"type": "string"}));
            }
            let mut m = Map::new();
            m.insert("type".into(), json!("object"));
            m.insert("properties".into(), Value::Object(props));
            if rng.gen_bool() {
                m.insert("required".into(), json!([k1]));
            }
            Value::Object(m)
        }
        _ => json!({"enum": ["a", "b"]}),
    }
}

fn inject_schema_fault(rng: &mut Rng, target_depth: usize) -> Value {
    if target_depth <= 1 {
        return match rng.gen_range(0, 9) {
            0 => json!({"type": "int"}),
            1 => json!({"type": 42}),
            2 => json!({"description": "missing type"}),
            3 => json!({"type": "array"}),
            4 => json!({"type": "array", "items": "string"}),
            5 => json!({"type": "object", "properties": "bad"}),
            6 => json!({"type": "object", "properties": {"a": {"type": "string"}}, "required": ["missing\nline"]}),
            7 => json!({"type": "string", "enum": []}),
            _ => json!({"type": "string", "description": 123}),
        };
    }
    if rng.gen_bool() {
        json!({"type": "array", "items": inject_schema_fault(rng, target_depth - 1)})
    } else {
        json!({
            "type": "object",
            "properties": { "nested": inject_schema_fault(rng, target_depth - 1) },
            "required": ["nested"]
        })
    }
}

fn posix_unquote_single(quoted: &str) -> Option<String> {
    let inner = quoted.strip_prefix('\'')?.strip_suffix('\'')?;
    let mut out = String::new();
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if inner[i..].starts_with("'\\''") {
                out.push('\'');
                i += 4;
                continue;
            }
            return None; // unescaped single quote outside '\'' sequence!
        }
        let ch = inner[i..].chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    Some(out)
}

#[test]
fn prop_t3_05_deep_params_schema_shell_quote_and_doctor_hygiene() {
    let mut rng = Rng::new(0x5E55_1005_u64);

    // 1. 300 randomly generated JSON schemas (depth 1..=12): valid accepted, invalid rejected at any depth.
    for i in 0..300 {
        let depth = rng.gen_range(1, 13);
        let is_valid = i % 2 == 0;
        let inner = if is_valid {
            gen_valid_schema(&mut rng, depth)
        } else {
            inject_schema_fault(&mut rng, depth)
        };
        let root_schema = json!({
            "type": "object",
            "properties": { "root": inner },
            "required": ["root"]
        });
        let res = registry::validate_properties_for_test(root_schema.as_object().unwrap(), "params");
        if is_valid {
            assert!(res.is_ok(), "schema {i} (depth {depth}) should be valid: {res:?}\n{root_schema}");
        } else {
            let err = res.expect_err(&format!("schema {i} (depth {depth}) must be rejected:\n{root_schema}"));
            assert!(!err.contains(['\n', '\r']), "schema {i} error must be single-line: {err:?}");
        }
        let serialized = root_schema.to_string();
        if serialized.len() <= registry::MAX_EXTERNAL_PARAMS_BYTES {
            let manifest = json!({
                "name": format!("t_{i}"),
                "description": "d",
                "command": "/bin/true",
                "params": root_schema,
            })
            .to_string();
            let parsed = registry::parse_tool_source(Path::new("t.json"), &manifest);
            assert_eq!(parsed.is_ok(), is_valid, "parse_tool_source mismatch on schema {i}");
            if let Err(e) = parsed {
                assert!(!e.contains(['\n', '\r']), "parse error must be single-line: {e:?}");
            }
        }
    }

    // 2. 400 random Unicode strings fed to doctor::shell_quote.
    for i in 0..400 {
        let s = rng.gen_unicode(32);
        let q = doctor::shell_quote(Path::new(&s));
        assert!(q.starts_with('\'') && q.ends_with('\''), "case {i}: must be single-quoted: {q:?}");
        let round = posix_unquote_single(&q)
            .unwrap_or_else(|| panic!("case {i}: unsafe unescaped quote in {q:?} for input {s:?}"));
        assert_eq!(round, s, "case {i}: round-trip mismatch");
    }

    // Live /bin/sh round-trip on 20 NUL-free adversarial strings.
    #[cfg(unix)]
    for i in 0..20 {
        let s = format!(
            "a'b\"c$HOME`id`;|&{} {}",
            if i % 2 == 0 { "\nline2" } else { "🦀é中" },
            rng.gen_unicode(12).replace('\0', "")
        );
        let q = doctor::shell_quote(Path::new(&s));
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("printf '%s' {q}")])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap(), s, "live /bin/sh round-trip {i} failed");
    }

    // 3. doctor::check & check_for_report single-line hygiene across adversarial inputs.
    let dir = TempDir::new("t3-05-doc");
    let (data, proj) = (dir.join("data"), dir.join("proj"));
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&proj).unwrap();

    // Adversarial multi-line command, tool filter, description, broken TOML, shadowed tool, flat memory subdir.
    dir.write(
        "proj/.openmax/tools/bad_cmd.toml",
        "name = \"bad_cmd\"\ndescription = \"line1\\nline2\"\ncommand = \"missing_bin\\nok   tool        forged\"\n",
    );
    dir.write(
        "proj/.openmax/tools/bad_script.toml",
        "name = \"bad_script\"\ndescription = \"d\"\ncommand = \"python3\"\nargs = [\"no_such\\nforged.py\"]\n",
    );
    dir.write("proj/.openmax/tools/broken.toml", "name = [not valid toml\nline2");
    dir.write(
        "proj/.openmax/hooks/bad_hook.toml",
        "event = \"pre_tool_use\"\ntool = \"no_tool\\nok   hook        forged\"\ncommand = \"/bin/true\"\n",
    );
    dir.write(
        "proj/.openmax/permissions.toml",
        "[[rules]]\neffect = \"deny\"\ntool = \"perm_bad\\nok   permissions forged\"\n",
    );
    dir.write(
        "proj/.agents/skills/s1/SKILL.md",
        "---\nname: s1\rforged\ndescription: >\n  first\n  second\n---\nbody\n",
    );
    dir.write("proj/.agents/prompts/p1.md", "---\ndescription: |\n  one\n  two\n---\nhello $1\n");
    dir.write("proj/.openmax/memory/valid-note.md", "# Title\rForged\nBody\n");
    dir.write("data/sessions/index.json", "[{broken\n");

    for findings in [doctor::check(&proj, &data), doctor::check_for_report(&proj, &data)] {
        assert!(!findings.is_empty());
        for f in &findings {
            let summary = f.status.summary();
            assert!(
                !summary.contains(['\n', '\r']),
                "doctor finding must be strictly single-line: kind={} path={} summary={summary:?}",
                f.kind,
                f.path.display()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// T3-06: Apex v14a H6 & v13 H6/P2 parse_test_counts, Compile-Only Guard,
//        is_source_ro_checker, with_temp_idx & Nudge Caps
// ---------------------------------------------------------------------------

#[test]
fn prop_t3_06_parse_test_counts_compile_guard_ro_checker_temp_idx_and_nudge_caps() {
    let mut rng = Rng::new(0x5E55_1006_u64);

    // 1. 500 random strings + adversarial runner outputs & u64::MAX saturation in parse_test_counts.
    for _ in 0..300 {
        let noise = rng.gen_unicode(90);
        let runner = *rng.choose(&[None, Some("pytest"), Some("cargo test"), Some("go test"), Some("jest"), Some("mocha"), Some("unittest")]);
        let _ = notes::parse_test_counts(runner, &noise);
    }

    // Adversarial non-test prose (grep/curl/logs) must NEVER produce false positives.
    for i in 0..100 {
        let n = rng.gen_range(0, 10_000);
        let sec = rng.gen_range(1, 120);
        let prose = match i % 5 {
            0 => format!("{n} failed requests in {sec} seconds"),
            1 => format!("curl: {n} failed connections in {sec}.12s"),
            2 => format!("grep: {n} passing checks found"),
            3 => format!("status: {n} errors in {sec} minutes"),
            _ => format!("HTTP 200 ok ({n} passed items)"),
        };
        assert_eq!(notes::parse_test_counts(None, &prose), None, "false positive on {prose:?}");
        assert_eq!(notes::parse_test_counts(Some("pytest"), &prose), None, "pytest false positive on {prose:?}");
    }

    // Pytest with embedded "1 passing (1ms)" & large saturating counts (0..=u64::MAX).
    for i in 0..100 {
        let p = (rng.next_u64() % 5000) as u32;
        let f = (rng.next_u64() % 500) as u32;
        let fake_m = rng.gen_range(1, 50);
        let out = format!(
            "  {fake_m} passing (1ms)\n  1 failing\n=== {p} passed, {f} failed in 0.{:02}s ===",
            i % 99
        );
        assert_eq!(
            notes::parse_test_counts(Some("pytest"), &out),
            Some(("pytest".into(), p, f)),
            "pytest priority failed on {out:?}"
        );
    }
    for (runner, out, want) in [
        (Some("pytest"), "=== 4000000000 passed 1000000000 passed in 0.12s ===", Some(("pytest".into(), u32::MAX, 0))),
        (Some("pytest"), "=== 4000000000 failed 1000000000 errors in 0.12s ===", Some(("pytest".into(), 0, u32::MAX))),
        (Some("cargo test"), "test result: ok. 4294967295 passed; 0 failed\ntest result: ok. 5 passed; 0 failed", Some(("cargo test".into(), u32::MAX, 0))),
        (Some("unittest"), "Ran 4294967295 tests in 0.10s\n\nFAILED (failures=4294967295, errors=10)", Some(("unittest".into(), 0, u32::MAX))),
        (Some("pytest"), &format!("=== {} passed in 0.10s ===", u64::MAX), None),
        (Some("mocha"), &format!("  {} passing (1ms)", u64::MAX), None),
    ] {
        assert_eq!(notes::parse_test_counts(runner, out), want, "overflow case {out:?}");
    }

    // 2. Compile-only guard (gcc -o, rustc, javac) keeps is_dirty()==true; compile+run clears dirty.
    let ws = TempDir::new("t3-06-cc");
    let rec_edit = |cc: &mut ClosingCheck<'_>, path: &str| {
        cc.record("write_file", &json!({"path": path}), true, true, "ok", None);
    };
    let rec_bash = |cc: &mut ClosingCheck<'_>, cmd: &str, ok: bool, out: &str, f: &dyn Fn()| {
        let args = json!({"command": cmd});
        let pre = cc.before_bash("bash", &args);
        f();
        cc.record("bash", &args, true, ok, out, pre);
    };

    for (src_file, compile_ws, compile_ext, chain_compile, compile_and_run, artifact_name, artifact_bytes) in [
        ("main.c", "gcc main.c -o app", "gcc main.c -o /tmp/omx-app", "cat > main.c && gcc main.c -o app > build.log", "gcc main.c -o app && ./app", "app", &b"\x7fELF\x02\x01\x01\x00"[..]),
        ("main.rs", "rustc main.rs -o app_rs", "rustc main.rs -o /tmp/omx-rs", "cat > main.rs && rustc main.rs -o app_rs > build.log", "rustc main.rs -o app_rs && ./app_rs", "app_rs", &b"\x7fELF\x02\x01\x01\x01"[..]),
        ("Main.java", "javac Main.java", "javac -d /tmp Main.java", "cat > Main.java && javac Main.java", "javac Main.java && java Main", "Main.class", &b"\xca\xfe\xba\xbe\x00\x00\x00\x3d"[..]),
    ] {
        let sub = TempDir::new("t3-06-comp");
        let src_path = sub.write(src_file, "v1\n");
        let mut cc = ClosingCheck::new(sub.path());
        fs::write(&src_path, "v2\n").unwrap();
        rec_edit(&mut cc, src_file);
        assert!(cc.is_dirty(), "{src_file}: edit must dirty");

        // Compile emitting binary/class into workspace stays dirty.
        let art_path = sub.join(artifact_name);
        rec_bash(&mut cc, compile_ws, true, "", &|| {
            fs::write(&art_path, artifact_bytes).unwrap();
        });
        assert!(cc.is_dirty(), "compile-only `{compile_ws}` emitting artifact must stay dirty");

        // Compile emitting output outside workspace (no workspace file delta) MUST also stay dirty!
        rec_bash(&mut cc, compile_ext, true, "", &|| {});
        assert!(cc.is_dirty(), "compile-only `{compile_ext}` with unchanged workspace must stay dirty");

        // Compile+run clears dirty!
        rec_bash(&mut cc, compile_and_run, true, "ok\n", &|| {
            let mut b = artifact_bytes.to_vec();
            b.push(1);
            fs::write(&art_path, b).unwrap();
        });
        assert!(!cc.is_dirty(), "compile+run `{compile_and_run}` must clear dirty");

        // Chained write + compile-only (without run) MUST stay dirty!
        let mut cc2 = ClosingCheck::new(sub.path());
        rec_bash(&mut cc2, chain_compile, true, "", &|| {
            fs::write(&src_path, "v3\n").unwrap();
            fs::write(&art_path, artifact_bytes).unwrap();
            if chain_compile.contains("build.log") {
                fs::write(sub.join("build.log"), "ok\n").unwrap();
            }
        });
        assert!(cc2.is_dirty(), "chained compile-only `{chain_compile}` must stay dirty");
    }

    // 3. is_source_ro_checker accepts pure read-only checkers and rejects mutating flags / redirs.
    const RO_BASE: &[&str] = &[
        "cargo check",
        "tsc --noEmit",
        "mypy src/",
        "ruff check .",
        "pyright",
        "go vet ./...",
        "eslint src/",
    ];
    const MUT_FLAGS: &[&str] = &[
        "--fix",
        "--unsafe-fixes",
        "--write",
        "-w",
        "--output-file out.txt",
        "-o out.txt",
        "-oout.txt",
        "> out.txt",
        "$(touch x)",
        "&",
    ];
    for base in RO_BASE {
        assert!(notes::is_source_ro_checker(base), "expected RO checker: {base}");
        for flag in MUT_FLAGS {
            let cmd = format!("{base} {flag}");
            assert!(!notes::is_source_ro_checker(&cmd), "mutating variant must be rejected: {cmd}");
        }
    }
    for mut_specific in ["tsc", "tsc -b", "tsc --noEmit --emitDeclarationOnly", "ruff format .", "mypy --html-report r src/", "pyright --createstub foo", "cargo fmt"] {
        assert!(!notes::is_source_ro_checker(mut_specific), "must reject {mut_specific}");
    }

    // 4. with_temp_idx creates 0o700 UUID dir and cleans up on normal return & panic unwind.
    let mut seen_idx = HashSet::new();
    for _ in 0..16 {
        let (dir, idx) = notes::with_temp_idx(|p| {
            let d = p.parent().unwrap().to_path_buf();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(&d).unwrap().permissions().mode() & 0o777, 0o700);
            }
            fs::write(p, b"idx").unwrap();
            fs::write(format!("{}.lock", p.display()), b"lock").unwrap();
            (d, p.to_path_buf())
        })
        .unwrap();
        assert!(!dir.exists() && !idx.exists(), "with_temp_idx must clean up on return");
        assert!(seen_idx.insert(idx), "with_temp_idx must generate unique paths");
    }
    for _ in 0..8 {
        let leaked = Arc::new(std::sync::Mutex::new(None::<PathBuf>));
        let lref = Arc::clone(&leaked);
        let res = std::panic::catch_unwind(move || {
            let _ = notes::with_temp_idx(|p| {
                *lref.lock().unwrap() = Some(p.parent().unwrap().to_path_buf());
                fs::write(p, b"panic-idx").unwrap();
                panic!("simulated panic");
            });
        });
        assert!(res.is_err());
        let d = leaked.lock().unwrap().clone().unwrap();
        assert!(!d.exists(), "with_temp_idx Drop must clean up dir on panic unwind");
    }

    // 5. Nudge caps (ClosingCheck::note_if_due <= 2/turn; loop_hint dedup; iter_wrapup_note at >=95% or rem<=3).
    // Note: BASH_EDIT_BYPASS_NOTE was retired in Apex v14a (bef4d4b); test active nudge caps & wrapup bounds.
    for t in 0..30 {
        let fpath = ws.write(format!("f_{t}.py"), "x = 0\n");
        let mut cc = ClosingCheck::new(ws.path());
        cc.st.executed_rounds = 6;
        let mut emitted = 0usize;
        for step in 0..10 {
            fs::write(&fpath, format!("x = {step}\n")).unwrap();
            rec_edit(&mut cc, &format!("f_{t}.py"));
            if step % 2 == 0 {
                rec_bash(&mut cc, "pytest", false, "=== 1 failed in 0.05s ===", &|| {});
            }
            if cc.note_if_due_with_env(step + 3, 25, false, None).is_some() {
                emitted += 1;
            }
        }
        assert!(emitted <= 2, "turn {t}: ClosingCheck emitted {emitted} notes (cap is 2)");
    }

    for max in 0..=120 {
        let mut noted = 0usize;
        let mut fires = Vec::new();
        for used in 0..=(max + 2) {
            if let Some(msg) = notes::iter_wrapup_note(max, used, &mut noted) {
                fires.push((used, noted, msg));
            }
        }
        if max < 20 {
            assert!(fires.is_empty(), "max={max} < 20 must never fire");
        } else {
            assert!(fires.len() <= 2, "max={max}: at most 2 wrapup notes (85% and 95%)");
            let has_final = fires.iter().any(|(_, st, m)| *st == 95 && m.contains("Finish final verification now"));
            assert!(has_final, "max={max}: must fire final wrapup at >=95% or rem<=3");
            for &(used, st, _) in &fires {
                let rem = max.saturating_sub(used);
                assert!(rem > 0, "max={max} used={used}: must not fire when rem==0");
                if st == 95 {
                    assert!(used * 100 >= max * 95 || rem <= 3, "max={max} used={used}: premature 95% fire");
                } else {
                    assert_eq!(st, 85);
                    assert!(used * 100 >= max * 85 && used * 100 < max * 95 && rem > 3);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T3-07: Written-Text Tool-Call Fallback Recovery (`notes::written_call_recovery`)
// ---------------------------------------------------------------------------

#[test]
fn prop_t3_07_written_call_recovery() {
    let mut rng = Rng::new(0x5E55_1007_u64);
    let reg = Registry::builtin_only();
    let schemas = reg.tool_schemas_json();
    let offered = ["bash", "read_file", "edit_file", "write_file", "grep", "glob", "list_dir"];

    // 1. 120 plain ```json fences with non-tool-call JSON or extra/bad fields -> MUST return None.
    for i in 0..120 {
        let tool = *rng.choose(&offered);
        let reply = match i % 6 {
            0 => format!("```json\n{{\"key\":\"{}\",\"n\":{i}}}\n```", rng.gen_safe_text(8)),
            1 => format!("```json\n{{\"name\":\"{tool}\",\"arguments\":{{}},\"extra\":{i}}}\n```"),
            2 => format!("```json\n{{\"name\":\"{tool}\",\"arguments\":\"not_obj\"}}\n```"),
            3 => format!("```json\n{{\"name\":\"unoffered_{i}\",\"arguments\":{{}}}}\n```"),
            4 => format!("Here is the config:\n```json\n{{\"name\":\"{tool}\",\"arguments\":{{}}}}\n```"),
            _ => format!("```JSON\n{{\"name\":\"{tool}\",\"arguments\":{{}}}}\n```"),
        };
        assert_eq!(
            notes::written_call_recovery(&reply, schemas),
            None,
            "plain/non-call fence {i} must return None: {reply:?}"
        );
    }

    // 2. 120 quoted <tool_call> / <function=...> replies -> MUST return None.
    for i in 0..120 {
        let tool = *rng.choose(&offered);
        let call = format!(r#"{{"name":"{tool}","arguments":{{"k":"v{i}"}}}}"#);
        let reply = match i % 6 {
            0 => format!("Example:\n<tool_call>\n{call}\n</tool_call>"),
            1 => format!("Look at this:\n```xml\n<tool_call>\n{call}\n</tool_call>"),
            2 => format!("Look at this:\n~~~\n<tool_call>\n{call}\n</tool_call>"),
            3 => format!("> <tool_call>\n{call}\n</tool_call>"),
            4 => format!("<tool_call>\n{call}\n</tool_call> trailing prose {i}"),
            _ => format!("<function={tool}>\n<parameter=command>echo {i}</parameter>\n</function>"),
        };
        assert_eq!(
            notes::written_call_recovery(&reply, schemas),
            None,
            "quoted/function case {i} must return None: {reply:?}"
        );
    }

    // 3. 120 valid trailing tagged calls (standalone, after unclosed tags, targeting unoffered tools, kv style) -> Some.
    for i in 0..120 {
        let tool = *rng.choose(&offered);
        let reply = match i % 5 {
            0 => format!("<tool_call>\n{{\"name\":\"{tool}\",\"arguments\":{{\"x\":{i}}}}}\n</tool_call>"),
            1 => format!(
                "Checking <thinking> unclosed tag {i}:\n<tool_call>\n{{\"name\":\"{tool}\",\"arguments\":{{}}}}\n</tool_call>"
            ),
            2 => format!(
                "Saw <tool_call> in log {i}, running now:\n<tool_call>\n{{\"name\":\"{tool}\",\"arguments\":{{}}}}\n</tool_call>"
            ),
            3 => format!(
                "Let me try:\n<tool_call>\n{{\"name\":\"unoffered_tool_{i}\",\"arguments\":{{}}}}\n</tool_call>"
            ),
            _ => format!("<tool_call>\n{tool}\n<arg_key>k</arg_key><arg_value>v{i}</arg_value>\n</tool_call>"),
        };
        let got = notes::written_call_recovery(&reply, schemas);
        assert!(got.is_some(), "valid trailing tagged call {i} must return Some: {reply:?}");
        if i % 5 == 3 {
            assert!(
                got.unwrap().contains("not offered"),
                "unoffered tool case {i} must report not offered"
            );
        }
    }

    // 4. 160 random Unicode / XML fuzz strings -> zero panics.
    const FRAGS: &[&str] = &[
        "<tool_call>", "</tool_call>", "<function=bash>", "</function>", "```json\n", "\n```",
        "~~~", "Example:\n", "{\"name\":\"bash\",\"arguments\":{}}", "{\"name\":\"x\"", "\n", "\r",
        "🦀", "Σς", "中", "> ", "\\u006e",
    ];
    for _ in 0..160 {
        let mut s = String::new();
        for _ in 0..rng.gen_range(1, 9) {
            if rng.gen_bool() {
                s.push_str(rng.choose(FRAGS));
            } else {
                s.push_str(&rng.gen_unicode(14));
            }
        }
        let _ = notes::written_call_recovery(&s, schemas);
    }
}

// ---------------------------------------------------------------------------
// T3-08: `recall.rs` Search, Paging, Greek Final Sigma Case-Folding &
//        Citation Hygiene
// ---------------------------------------------------------------------------

#[test]
fn prop_t3_08_recall_search_paging_greek_sigma_and_citation_hygiene() {
    let mut rng = Rng::new(0x5E55_1008_u64);

    // 1. 150 Greek Σ/σ/ς case-folding tests on find_ci & excerpt_around + 150 random Unicode pairs.
    const GREEK_WORDS: &[(&str, &str)] = &[
        ("ΑλφαΟΣ", "αλφαος"),
        ("ΟΡΟΣ", "ορος"),
        ("ΟΡΟΣ", "οροσ"),
        ("ορος", "οροσ"),
        ("οροσ", "ορος"),
        ("ΣΩΣΤΟΣ", "σωστος"),
        ("κόσμος", "κόσμοσ"),
        ("ΚΟΣΜΟΣ", "κοσμος"),
        ("λόγος", "λόγος"),
        ("Σ", "ς"),
        ("ς", "σ"),
        ("σ", "ς"),
    ];
    for i in 0..150 {
        let (hay_word, needle) = *rng.choose(GREEK_WORDS);
        let pad_len = rng.gen_range(0, 80);
        let pre: String = (0..pad_len).map(|_| *rng.choose(&['a', ' ', 'İ', '🦀', '中', 'Ω'])).collect();
        let suf = rng.gen_safe_text(20);
        let text = format!("{pre} {hay_word} {suf}");
        let idx = recall::find_ci_for_test(&text, needle).unwrap_or_else(|| {
            panic!("case {i}: find_ci must match Greek sigma {hay_word:?} vs {needle:?} in {text:?}")
        });
        assert!(text.is_char_boundary(idx), "case {i}: idx {idx} not char boundary");
        assert!(
            text[idx..].starts_with(hay_word),
            "case {i}: idx {idx} pointed to {:?}, expected {hay_word:?}",
            &text[idx..text.len().min(idx + 24)]
        );
        // Round-trip via tokenize -> find_ci -> excerpt_around.
        for tok in recall::tokenize_for_test(hay_word) {
            assert!(
                recall::find_ci_for_test(&text, &tok).is_some(),
                "case {i}: tokenized {tok:?} from {hay_word:?} must match back via find_ci"
            );
        }
        let ex = recall::excerpt_around_for_test(&text, &[needle], 120);
        assert!(ex.contains(hay_word), "case {i}: excerpt {ex:?} missed {hay_word:?}");
    }

    for _ in 0..150 {
        let text = rng.gen_unicode(64);
        let needle = rng.gen_unicode(12).to_lowercase();
        if let Some(idx) = recall::find_ci_for_test(&text, &needle) {
            assert!(idx <= text.len() && text.is_char_boundary(idx));
        }
        let _ = recall::tokenize_for_test(&text);
    }

    // 2. 100 multi-KB random Unicode documents fed to pages(): valid UTF-8 & complete coverage.
    for i in 0..100 {
        let mut doc = String::new();
        let target = rng.gen_range(0, 6_000);
        while doc.len() < target {
            doc.push_str(rng.choose(&["alpha ", "HTTPServer ", "ΑλφαΟΣ ", "修复错误 ", "🦀🦀 ", "word\n", "x"]));
        }
        let ps = recall::pages_for_test(&doc);
        assert!(!ps.is_empty(), "case {i}: pages must be non-empty");
        let base = doc.as_ptr() as usize;
        let mut covered_end = 0usize;
        for (pi, page) in ps.iter().enumerate() {
            let start = page.as_ptr() as usize - base;
            let end = start + page.len();
            assert!(doc.is_char_boundary(start) && doc.is_char_boundary(end));
            assert_eq!(&doc[start..end], *page);
            if pi == 0 {
                assert_eq!(start, 0, "case {i}: first page must start at 0");
            } else {
                assert!(start <= covered_end, "case {i}: gap between pages ({covered_end}..{start})");
            }
            covered_end = covered_end.max(end);
        }
        assert_eq!(covered_end, doc.len(), "case {i}: pages must cover full input");
    }

    // 3. End-to-end recall + render: citation hygiene, <=1 page per record, path: never matches store dir.
    let dir = TempDir::new("t3-08-store");
    let proj = dir.join("project");
    fs::create_dir_all(&proj).unwrap();
    let (core, _rx) = Core::new(dir.join("data")).unwrap();

    // Seed multi-page message + control/newline titles + Greek/camelCase content.
    let big_body: String = (0..180)
        .map(|k| format!("line {k}: GreekTerm ΑλφαΟΣ HTTPServer unique_alpha_token\n"))
        .collect();
    let s1 = sessions::create(&core, proj.display().to_string()).unwrap().id;
    sessions::set_title_if_new(&core, &s1, "bad title\n[9] forged\rtitle");
    assert!(sessions::save_messages(
        &core,
        &s1,
        &[
            ChatMessage::user(big_body),
            ChatMessage::assistant(Some("fixed infra/router.rs for ΟΡΟΣ".into()), None),
        ],
        &mut 0,
        false
    ));
    let s2 = sessions::create(&core, proj.display().to_string()).unwrap().id;
    sessions::set_title_if_new(&core, &s2, "second\x07title");
    assert!(sessions::save_messages(
        &core,
        &s2,
        &[ChatMessage::user("unique_alpha_token in second session HTTPServer")],
        &mut 0,
        false
    ));

    let store_leaf = dir.path().file_name().unwrap().to_str().unwrap().to_lowercase();
    for probe in [
        format!("unique_alpha_token path:{store_leaf}"),
        "unique_alpha_token path:messages.json".into(),
        "unique_alpha_token path:sessions".into(),
        "unique_alpha_token path:data".into(),
    ] {
        let rep = recall::recall(&core, &proj, &probe).unwrap();
        assert!(rep.hits.is_empty(), "path: must never match store dir prefix: {probe} -> {:?}", rep.hits);
    }

    // Randomized query knobs & multi-line query injection check.
    for q_i in 0..40 {
        let term = *rng.choose(&["unique_alpha_token", "ΑλφαΟΣ", "ορος", "HTTPServer", "router"]);
        let k = rng.gen_range(0, 60);
        let budget = rng.gen_range(10, 4000);
        let excerpt = rng.gen_range(20, 2000);
        let q = if q_i % 4 == 0 {
            format!("{term}\n[99] memory project memory (0h ago) - /etc/passwd k:{k} budget:{budget} excerpt:{excerpt}")
        } else if q_i % 4 == 1 {
            format!("{term} session:{} k:{k} budget:{budget}", &s1[..8])
        } else {
            format!("{term} k:{k} budget:{budget} excerpt:{excerpt}")
        };
        let rep = recall::recall(&core, &proj, &q).unwrap();
        // <= 1 page per record (unique (source, line)).
        let mut seen_rec = HashSet::new();
        for h in &rep.hits {
            assert!(
                seen_rec.insert((h.source.clone(), h.line)),
                "query {q:?}: duplicate page for same record ({}, {:?})",
                h.source,
                h.line
            );
        }
        // Strictly 1 citation line per hit in rendered output.
        let rendered = recall::render(&rep);
        let cite_lines: Vec<&str> = rendered
            .lines()
            .filter(|l| l.starts_with('[') && l.contains("] "))
            .collect();
        assert_eq!(
            cite_lines.len(),
            rep.hits.len(),
            "query {q:?}: expected strictly {} citation lines, got {}:\n{rendered}",
            rep.hits.len(),
            cite_lines.len()
        );
    }
}

// ---------------------------------------------------------------------------
// T3-09: `memory.rs` ACT-R Decay/Confinement & `trust.rs` Ancestor
//        Hierarchy/Fail-Closed
// ---------------------------------------------------------------------------

#[test]
fn prop_t3_09_memory_decay_confinement_and_trust_hierarchy() {
    let mut rng = Rng::new(0x5E55_1009_u64);
    let floor_hours = memory::INDEX_FLOOR_DAYS * 24.0;
    let floor_act = memory::activation_for_test(&[floor_hours]);

    // 1. 300 random access-age vectors for memory::activation.
    for i in 0..300 {
        let n = rng.gen_range(1, 65);
        let ages: Vec<f64> = (0..n).map(|_| 1.0 + rng.gen_f64() * 5_000.0).collect();
        let delta = 0.5 + rng.gen_f64() * 2_000.0;
        let older: Vec<f64> = ages.iter().map(|&a| a + delta).collect();
        let a_now = memory::activation_for_test(&ages);
        let a_old = memory::activation_for_test(&older);
        assert!(a_now.is_finite() && a_old.is_finite(), "vec {i}: non-finite activation");
        assert!(
            a_old < a_now,
            "vec {i}: activation must strictly decrease as ages shift older ({a_old} !< {a_now})"
        );

        // Adding another access strictly increases activation.
        let mut more = ages.clone();
        more.push(1.0 + rng.gen_f64() * 1_000.0);
        assert!(memory::activation_for_test(&more) > a_now, "vec {i}: extra access must raise activation");

        // Eventually falls below floor regardless of n.
        let far_shift = (n as f64).powi(2) * floor_hours * 2.0 + 10.0;
        let ancient: Vec<f64> = ages.iter().map(|&a| a + far_shift).collect();
        let a_far = memory::activation_for_test(&ancient);
        assert!(
            a_far < floor_act,
            "vec {i} (n={n}): activation must fall below floor ({a_far} !< {floor_act})"
        );
    }

    // 2. Memory confinement (escaping symlinks, non-regular files, byte budget).
    let root = TempDir::new("t3-09-mem");
    let proj = root.join("proj");
    let outside = root.join("outside");
    let mem_dir = proj.join(memory::MEMORY_DIR);
    fs::create_dir_all(&mem_dir).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let secret = root.write("outside/secret.md", "# TOP SECRET OUTSIDE\n");
    root.write("proj/.openmax/memory/good-note.md", "# Safe project memory\n");
    fs::create_dir_all(mem_dir.join("subdir.md")).unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret, mem_dir.join("escape.md")).unwrap();
        std::os::unix::fs::symlink(outside.join("nonexistent.md"), mem_dir.join("dangling.md")).unwrap();
        let fifo = mem_dir.join("fifo-note.md");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let canon_proj = fs::canonicalize(&proj).unwrap();
        assert!(memory::local_path(&canon_proj, &mem_dir.join("escape.md")).is_none());
        assert!(memory::local_path(&canon_proj, &mem_dir.join("dangling.md")).is_none());

        // Escaping memory directory symlink itself returns empty scan.
        let esc_proj = root.join("esc-proj");
        fs::create_dir_all(esc_proj.join(".openmax")).unwrap();
        std::os::unix::fs::symlink(&outside, esc_proj.join(memory::MEMORY_DIR)).unwrap();
        assert!(memory::project_memory_dir(&esc_proj).is_none());
        assert!(memory::scan(&esc_proj, memory::unix_now()).entries.is_empty());
    }

    let now = memory::unix_now();
    let sc = memory::scan(&proj, now);
    let names: Vec<&str> = sc.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["good-note"], "only regular in-project .md must be scanned: {names:?}");

    // Byte budget across 25 randomized note sets.
    for b in 0..25 {
        let bp = TempDir::new("t3-09-budget");
        let n_notes = rng.gen_range(5, 45);
        for k in 0..n_notes {
            let desc_len = rng.gen_range(10, 220);
            let desc: String = (0..desc_len).map(|_| 'a').collect();
            bp.write(format!(".openmax/memory/note-{k:02}.md"), format!("# {desc}\n"));
        }
        let frozen = memory::freeze_snapshot(bp.path(), now);
        if let Some((sec, _)) = frozen.section {
            assert!(
                sec.len() <= memory::MAX_MEMORY_BYTES,
                "budget {b}: section len {} > {}",
                sec.len(),
                memory::MAX_MEMORY_BYTES
            );
        }
        // Advancing past 21 days drops all untouched notes from index.
        let stale = memory::scan(bp.path(), now + 30 * 24 * 3600);
        assert!(stale.entries.iter().all(|e| !e.in_index), "budget {b}: stale notes must fade out");
    }

    // 3. 250 random directory hierarchies for trust::nearest_approval_mode & corrupt trust.json fail-closed.
    const MODES: [ApprovalMode; 3] = [ApprovalMode::Auto, ApprovalMode::Ask, ApprovalMode::Readonly];
    for i in 0..250 {
        let depth = rng.gen_range(1, 9);
        let mut chain = Vec::with_capacity(depth + 1);
        let mut cur = PathBuf::from("/root");
        chain.push(cur.clone());
        for d in 0..depth {
            cur = cur.join(format!("d{d}_{}", rng.gen_ident(3)));
            chain.push(cur.clone());
        }
        let target = chain.last().unwrap().clone();
        let mut modes = BTreeMap::new();
        let mut expected = None;
        for anc in &chain {
            if rng.gen_bool() {
                let m = *rng.choose(&MODES);
                modes.insert(anc.clone(), m);
                expected = Some(m); // deepest ancestor wins
            }
        }
        // Inject siblings, prefix-colliding siblings (/a/d0 vs /a/d0-evil), and children (must never bleed!).
        for anc in &chain[1..] {
            let par = anc.parent().unwrap();
            let leaf = anc.file_name().unwrap().to_str().unwrap();
            modes.insert(par.join(format!("{leaf}-evil")), *rng.choose(&MODES));
            modes.insert(par.join(format!("sib_{leaf}")), *rng.choose(&MODES));
        }
        modes.insert(target.join("child"), *rng.choose(&MODES));
        modes.insert(target.join("child").join("grandchild"), *rng.choose(&MODES));

        let got = trust::nearest_approval_mode(&modes, &target);
        assert_eq!(got, expected, "hierarchy {i}: target={} modes={modes:?}", target.display());
    }

    // Corrupt trust.json fails closed across all trust operations.
    let td = TempDir::new("t3-09-trust");
    let (tdata, tproj) = (td.join("data"), td.join("proj"));
    fs::create_dir_all(&tdata).unwrap();
    fs::create_dir_all(&tproj).unwrap();
    for (k, bad) in [
        "",
        "{",
        "[]",
        "null",
        r#"{"version":0,"projects":[]}"#,
        r#"{"version":2,"projects":[]}"#,
        r#"{"version":999,"projects":[]}"#,
        r#"{"version":1,"projectz":[]}"#,
        r#"{"version":1,"projects":"not-array"}"#,
        r#"{"version":1,"projects":[],"approval_modes":{"/tmp":"bogus"}}"#,
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(trust::trust_path(&tdata), bad).unwrap();
        assert!(trust::is_trusted(&tdata, &tproj).is_err(), "corrupt {k}: is_trusted");
        assert!(trust::trust_project(&tdata, &tproj).is_err(), "corrupt {k}: trust_project");
        assert!(trust::grant_trust(&tdata, &tproj, ApprovalMode::Auto).is_err(), "corrupt {k}: grant_trust");
        assert!(trust::approval_mode(&tdata, &tproj, ApprovalMode::Ask).is_err(), "corrupt {k}: approval_mode");
        assert!(trust::set_approval_mode(&tdata, &tproj, ApprovalMode::Auto).is_err(), "corrupt {k}: set_approval_mode");
    }
}

// ---------------------------------------------------------------------------
// T3-10: `skills.rs` & `templates.rs` YAML Frontmatter & `$` Unicode Substitution
// ---------------------------------------------------------------------------

fn reference_substitute(body: &str, args: &str) -> String {
    let pos: Vec<&str> = args.split_whitespace().collect();
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::new();
    let mut used = false;
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if chars.get(i + 1) == Some(&'$') {
            out.push('$');
            i += 2;
        } else if chars[i + 1..].starts_with(&['A', 'R', 'G', 'U', 'M', 'E', 'N', 'T', 'S']) {
            out.push_str(args);
            used = true;
            i += 1 + "ARGUMENTS".len();
        } else if let Some(&d @ '1'..='9') = chars.get(i + 1) {
            if !chars.get(i + 2).is_some_and(char::is_ascii_digit) {
                out.push_str(pos.get((d as usize) - ('1' as usize)).copied().unwrap_or(""));
                used = true;
                i += 2;
            } else {
                out.push('$');
                i += 1;
            }
        } else {
            out.push('$');
            i += 1;
        }
    }
    if !used && !args.is_empty() {
        out = format!("{}\n\n{args}", out.trim_end());
    }
    out
}

#[test]
fn prop_t3_10_skills_templates_frontmatter_and_unicode_substitution() {
    let mut rng = Rng::new(0x5E55_1010_u64);

    // 1. 600 random template bodies ($0..$9, $ARGUMENTS, $$, $🦀/$é/$中, trailing $) + arbitrary args.
    const TOKENS: &[&str] = &[
        "$0", "$1", "$2", "$3", "$9", "$10", "$12", "$ARGUMENTS", "$$", "$$1", "$$ARGUMENTS",
        "$$$$", "$🦀", "$é", "$中", "$Σ", "$1é", "$1🦀", "$", "plain ", "🦀", "\n", " ",
    ];
    const ARG_PARTS: &[&str] = &[
        "alpha", "$1", "$2", "$ARGUMENTS", "$$", "🦀", "é", "中", "beta_gamma", "42",
    ];
    for i in 0..600 {
        let mut body = String::new();
        for _ in 0..rng.gen_range(1, 14) {
            body.push_str(rng.choose(TOKENS));
        }
        if rng.gen_bool() {
            body.push('$'); // explicit trailing $
        }
        let n_args = rng.gen_range(0, 5);
        let args: String = (0..n_args)
            .map(|_| *rng.choose(ARG_PARTS))
            .collect::<Vec<_>>()
            .join(" ");

        let got = templates::substitute_for_test(&body, &args);
        let want = reference_substitute(&body, &args);
        assert_eq!(got, want, "tmpl case {i}: body={body:?} args={args:?}");
    }

    // Explicit invariants: $$ -> $ with no double expansion, non-ASCII after $ stays literal.
    assert_eq!(templates::substitute_for_test("$$1 $$ARGUMENTS $1", "$2 $ARGUMENTS"), "$1 $ARGUMENTS $2");
    assert_eq!(templates::substitute_for_test("$🦀 $é $中 $0 $12 $", ""), "$🦀 $é $中 $0 $12 $");

    // 2. 400 random YAML frontmatter blocks (quotes, >/| scalars, wrapped lines, nested decoys).
    const SCALARS: &[&str] = &[">", ">-", ">+", "|", "|-", "|+", ">2", "|-2", ">2+"];
    for i in 0..400 {
        let real_name = format!("skill-{}", rng.gen_ident(6));
        let real_tok = format!("REAL_{i}");
        let decoy_tok = format!("DECOY_{i}");
        let style = i % 5;
        let desc_block = match style {
            0 => format!("description: '{real_tok} it''s quoted'"),
            1 => format!("description: \"{real_tok} double quoted\""),
            2 => {
                let hdr = *rng.choose(SCALARS);
                format!("description: {hdr}\n    {real_tok} line1\rctrl\n\n    line2 🦀")
            }
            3 => format!("description: {real_tok} wrapped\n  cont1\n\n  cont2"),
            _ => format!("description: '{real_tok} unclosed"),
        };
        let fm = format!(
            "---\nname: {real_name}\n{desc_block}\nmetadata:\n  name: {decoy_tok}\n  description: {decoy_tok}\nextra:\n    description: {decoy_tok}\n---\nBody $1\n"
        );

        let sk = skills::parse_skill_source(Path::new("SKILL.md"), &fm)
            .unwrap_or_else(|e| panic!("fm case {i}: skill parse failed: {e}\n{fm}"));
        assert_eq!(sk.name, real_name, "fm case {i}: nested name decoy leaked");
        assert!(sk.description.contains(&real_tok), "fm case {i}: missing real desc: {:?}", sk.description);
        assert!(!sk.description.contains(&decoy_tok), "fm case {i}: nested description decoy leaked: {:?}", sk.description);
        assert!(!sk.description.chars().any(char::is_control), "fm case {i}: skill desc has control char: {:?}", sk.description);
        assert!(sk.description.chars().count() <= skills::MAX_SKILL_DESC_CHARS + 1);

        let tp = templates::parse_template_source(Path::new(&format!("{real_name}.md")), &fm)
            .unwrap_or_else(|e| panic!("fm case {i}: template parse failed: {e}\n{fm}"));
        assert!(tp.description.contains(&real_tok), "fm case {i}: template desc missing real: {:?}", tp.description);
        assert!(!tp.description.contains(&decoy_tok), "fm case {i}: template desc leaked decoy: {:?}", tp.description);
        assert!(!tp.description.chars().any(char::is_control), "fm case {i}: template desc has control char");
        assert!(tp.description.chars().count() <= templates::MAX_TEMPLATE_DESC_CHARS + 1);

        // Also fuzz completely arbitrary frontmatter lines for zero panics.
        let rand_fm = format!("---\nname: {}\n{}\n---\nbody\n", rng.gen_unicode(12), rng.gen_unicode(48));
        let _ = skills::parse_skill_source(Path::new("SKILL.md"), &rand_fm);
        let _ = templates::parse_template_source(Path::new("t.md"), &rand_fm);
        for d in skills::frontmatter_descriptions(&rand_fm) {
            assert!(!d.chars().any(char::is_control), "frontmatter_descriptions returned control char: {d:?}");
        }
    }
}
