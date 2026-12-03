//! A reply the output limit cut while the model was still reasoning, on the
//! native Messages and Responses wires: what the continuation sends, and
//! what an endpoint the reasoning does not belong to receives instead.
#![allow(clippy::disallowed_methods)]
mod common;

use open_max_core::{config::ApprovalMode, state::Core, types::AgentEvent};
use serde_json::{json, Value};
use std::path::PathBuf;

const NOTE: &str = "[reply cut: it reached max_tokens (1024) before any tool call; continue from where it stopped: think briefly, then act.]";

struct Scratch(PathBuf);
impl Scratch {
    fn new(base_url: &str, wire_api: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("openmax-cut-reasoning-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("project")).unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let settings = json!({"provider":"test","model":"thinker","context_tokens":32768,"max_tokens":1024});
        std::fs::write(dir.join("data/settings.json"), settings.to_string()).unwrap();
        let providers = json!({"providers":{"test":{"base_url":base_url,"api_key":"fixture-key","wire_api":wire_api}}});
        std::fs::write(dir.join("data/providers.json"), providers.to_string()).unwrap();
        open_max_core::trust::grant_trust(&dir.join("data"), &dir.join("project"), ApprovalMode::Auto).unwrap();
        Self(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Two turns in one session: the first meets `replies` until it ends, the
/// second runs after a switch to another model, which owns none of the
/// first turn's reasoning. Returns the first turn's errors as one list, and
/// the first of them.
async fn two_turns(scratch: &Scratch) -> (String, Option<String>) {
    let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
    let project = scratch.0.join("project");
    let first = common::drive_turn(&core, &mut rx, "cut", &project, "go").await;
    let errors: Vec<_> = first.iter().filter_map(|e| match e { AgentEvent::Error { message } => Some(message.clone()), _ => None }).collect();
    core.settings.lock().unwrap().model = "another".into();
    common::drive_turn(&core, &mut rx, "cut", &project, "and now?").await;
    (format!("{errors:?}"), errors.first().cloned())
}

/// Messages: the cut reply's signed thinking goes back alone as the
/// assistant turn, then the note. After a switch, the assistant turn has
/// nothing it may carry and is left out, and the note still goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_messages_reply_cut_while_thinking_goes_back_as_its_thinking_alone() {
    let thinking = json!({"type":"thinking","thinking":"half a thought","signature":"fixture-signature"});
    let reply = |content: Value, stop: &str, used: u64| json!({"id":"msg-fixture","type":"message","role":"assistant","model":"thinker",
        "content":content,"stop_reason":stop,"usage":{"input_tokens":10,"output_tokens":used}});
    let (url, bodies) = common::recording_endpoint(vec![
        reply(json!([thinking]), "max_tokens", 1024),
        reply(json!([{"type":"text","text":"done"}]), "end_turn", 5),
        reply(json!([{"type":"text","text":"done again"}]), "end_turn", 5),
    ])
    .await;
    let scratch = Scratch::new(&url, "anthropic");
    let (errors, _) = two_turns(&scratch).await;
    assert_eq!(errors, "[]");
    let bodies: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    assert_eq!(bodies.len(), 3);
    let messages = bodies[1]["messages"].as_array().unwrap();
    let at = messages.iter().position(|m| m["role"] == "assistant").expect("the cut reply goes back");
    assert_eq!(messages[at]["content"], json!([thinking]), "{}", bodies[1]);
    assert_eq!(messages[at + 1]["role"], "user");
    assert!(messages[at + 1].to_string().contains(NOTE), "{}", bodies[1]);

    let switched = bodies[2]["messages"].as_array().unwrap();
    let text = bodies[2].to_string();
    assert!(!text.contains("half a thought") && !text.contains("fixture-signature"), "{text}");
    assert!(text.contains(NOTE), "the note still goes: {text}");
    for message in switched.iter().filter(|m| m["role"] == "assistant") {
        assert!(message["content"].as_array().is_some_and(|blocks| !blocks.is_empty()), "an empty assistant turn: {text}");
    }
    assert_eq!(switched.iter().filter(|m| m["role"] == "assistant").count(), 1, "only the answer: {text}");
}

/// Responses: a reply the limit cut while reasoning arrives either as an
/// incomplete response (`max_output_tokens`) or as a completed one that
/// carries only reasoning and spent the whole limit. Either way it is a cut:
/// its reasoning item goes back alone, then the note, and no assistant
/// message item; after a switch, neither the item nor an empty message goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_responses_reply_cut_while_reasoning_goes_back_as_its_reasoning_item_alone() {
    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque-state"});
    let completed = |output: Value, used: u64| json!({"type":"response.completed","response":{"status":"completed",
        "output":output,"usage":{"input_tokens":10,"output_tokens":used}}});
    let answer = |text: &str| json!([{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]}]);
    let incomplete = json!({"type":"response.incomplete","response":{"status":"incomplete",
        "incomplete_details":{"reason":"max_output_tokens"},"output":[reasoning],"usage":{"input_tokens":10,"output_tokens":1024}}});

    for cut in [incomplete, completed(json!([reasoning]), 1024)] {
        let (url, bodies) = common::recording_responses(vec![
            cut,
            completed(answer("done"), 5),
            completed(answer("done again"), 5),
        ])
        .await;
        let scratch = Scratch::new(&url, "responses");
        let (errors, _) = two_turns(&scratch).await;
        assert_eq!(errors, "[]");
        let bodies: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
        assert_eq!(bodies.len(), 3);
        let input = bodies[1]["input"].as_array().unwrap();
        let at = input.iter().position(|item| item == &reasoning).expect("the reasoning goes back");
        assert_eq!((&input[at + 1]["role"], &input[at + 1]["content"]), (&json!("user"), &json!(NOTE)), "{}", bodies[1]);
        for body in &bodies[1..] {
            let input = body["input"].as_array().unwrap();
            let empty = |item: &&Value| item["role"] == "assistant" && item["content"].as_str().is_none_or(str::is_empty);
            assert!(!input.iter().any(|item| empty(&item)), "an empty assistant item: {body}");
        }
        let text = bodies[2].to_string();
        assert!(!text.contains("opaque-state") && text.contains(NOTE), "{text}");
    }
}

/// One turn against a server of another vendor's on `wire`, for a model that
/// needs `needed` output tokens in one reply. With `reports` the server says
/// when it cut a reply; without, it stops at the limit and calls the reply done.
/// Returns each request's limit, the cut notes and the turn's stop reason.
async fn other_server_turn(wire: &'static str, needed: u64, reports: bool) -> (Vec<u64>, usize, String) {
    server_turn(wire, needed, reports, false).await
}

/// [`other_server_turn`], with the provider entry's `compat.reports_cuts` set
/// to `declared`: the user's word that the server reports every cut.
async fn server_turn(wire: &'static str, needed: u64, reports: bool, declared: bool) -> (Vec<u64>, usize, String) {
    let field = if wire == "responses" { "max_output_tokens" } else { "max_tokens" };
    let (url, bodies) = common::recording_http_with(10, move |body| {
        let limit = serde_json::from_str::<Value>(body).unwrap()[field].as_u64().unwrap();
        let (used, cut) = (needed.min(limit), needed > limit && reports);
        let usage = json!({"input_tokens":10,"output_tokens":used,"output_tokens_details":{"reasoning_tokens":used-1}});
        let reply = match wire {
            "responses" if cut => json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[],"usage":usage}}),
            "responses" => json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"finished"}]}],"usage":usage}}),
            "anthropic" => json!({"type":"message","role":"assistant","stop_reason":if cut { "max_tokens" } else { "end_turn" },"content":[{"type":"text","text":"finished"}],"usage":{"input_tokens":10,"output_tokens":used}}),
            _ => json!({"choices":[{"finish_reason":if cut { "length" } else { "stop" },"message":{"role":"assistant","content":"finished"}}],
                "usage":{"prompt_tokens":10,"completion_tokens":used,"completion_tokens_details":{"reasoning_tokens":used-1}}}),
        };
        if wire == "responses" { (200, "text/event-stream", format!("data: {reply}\n\n")) } else { (200, "application/json", reply.to_string()) }
    })
    .await;
    let scratch = Scratch::new(&url, wire);
    std::fs::write(scratch.0.join("data/settings.json"), r#"{"provider":"test","model":"thinker","context_tokens":131072}"#).unwrap();
    if declared {
        let providers = json!({"providers":{"test":{"base_url":url,"api_key":"fixture-key","wire_api":wire,"compat":{"reports_cuts":true}}}});
        std::fs::write(scratch.0.join("data/providers.json"), providers.to_string()).unwrap();
    }
    let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
    let events = common::drive_turn(&core, &mut rx, "limits", &scratch.0.join("project"), "go").await;
    let limits = bodies.lock().unwrap().iter().map(|b| serde_json::from_str::<Value>(b).unwrap()[field].as_u64().unwrap()).collect();
    let notes = events.iter().filter(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text.starts_with("[reply cut:"))).count();
    let Some(AgentEvent::Done { stop_reason }) = events.last() else { panic!("{events:?}") };
    (limits, notes, stop_reason.clone())
}

/// A server that is not the vendor's own is not trusted to report every cut,
/// whatever wire it speaks: a reply with no call that spent 70% of the limit or
/// more on its thought is read as cut, and with no known longest reply the
/// limit grows to four times the default and no further. Every row is what
/// the same turn gets from a build before reply cuts were keyed on the server.
#[tokio::test]
async fn another_vendors_server_keeps_the_silent_cut_rules_on_every_wire() {
    let long = |limits: &[u64], notes| (limits.to_vec(), notes, "length".to_string());
    let mut got = Vec::new();
    for wire in ["chat_completions", "responses", "anthropic"] {
        got.push(other_server_turn(wire, 2872, false).await);
        for reports in [false, true] { got.push(other_server_turn(wire, u64::MAX / 4, reports).await); }
    }
    let finished = (vec![4096, 4096, 16384], 2, "stop".to_string());
    let ceiling = long(&[4096, 4096, 16384, 16384, 16384, 16384], 5);
    // A text the Messages-shaped server cut gets room once, then the rest in parts.
    assert_eq!(got, [
        finished.clone(), ceiling.clone(), ceiling.clone(),
        finished.clone(), ceiling.clone(), ceiling,
        finished, long(&[4096, 16384, 4096, 4096, 4096], 4), long(&[4096, 16384, 4096, 4096, 4096], 4),
    ]);
}

/// A provider entry that declares `compat.reports_cuts`, such as a pass-through
/// proxy in front of a vendor's own server, gets that server's rules on
/// Responses and native Messages: a completed reply is the answer however much
/// of the limit its thought spent, and reported cuts raise an unknown limit up
/// to a quarter of the window. The same server undeclared keeps the silent cut
/// rules. On Chat Completions the declaration changes nothing.
#[tokio::test]
async fn a_server_declared_to_report_cuts_gets_the_vendor_rules_on_responses_and_messages() {
    let mut got = Vec::new();
    for wire in ["responses", "anthropic", "chat_completions"] {
        for declared in [false, true] {
            for needed in [2872, 4096] { got.push(server_turn(wire, needed, true, declared).await); }
            got.push(server_turn(wire, u64::MAX / 4, true, declared).await);
        }
    }
    let row = |limits: &[u64], notes, stop: &str| (limits.to_vec(), notes, stop.to_string());
    let finished = row(&[4096, 4096, 16384], 2, "stop");
    // Undeclared, every wire: a reply that spent 70% of the limit or all of it
    // is read as cut, and the limit grows to four times the default.
    let silent = [finished.clone(), finished.clone(), row(&[4096, 4096, 16384, 16384, 16384, 16384], 5, "length")];
    // Declared: both completed replies stand, and a thought that never ends is
    // raised to a quarter of the window, as on the vendor's own server.
    let declared = |never_ends| vec![row(&[4096], 0, "stop"), row(&[4096], 0, "stop"), never_ends];
    // The Messages-shaped server cuts inside its text, which gets room once.
    let messages = [finished.clone(), row(&[4096, 16384], 1, "stop"), row(&[4096, 16384, 4096, 4096, 4096], 4, "length")];
    assert_eq!(got, [
        silent.to_vec(), declared(row(&[4096, 4096, 16384, 32768, 32768, 32768, 32768], 6, "length")),
        messages.to_vec(), declared(row(&[4096, 16384, 32768, 32768, 32768, 32768], 5, "length")),
        silent.to_vec(), silent.to_vec(),
    ].concat());
}

/// A multi-cut thought chain jumps to reply_room on cut #2 and retains that
/// base limit across subsequent tool rounds in the same turn, while a single
/// cut keeps the base limit at 4096.
#[tokio::test]
async fn multi_cut_chain_raises_base_limit_for_later_rounds_while_single_cut_does_not() {
    let cut_reply = json!({"choices":[{"finish_reason":"length","message":{"role":"assistant","content":"","reasoning_content":"thinking..."}}],"usage":{"prompt_tokens":10,"completion_tokens":4096,"completion_tokens_details":{"reasoning_tokens":4095}}});
    let call_reply = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"list_dir","arguments":"{\"path\":\".\"}"}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":50}});
    let done_reply = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"done"}}],"usage":{"prompt_tokens":10,"completion_tokens":10}});
    // Single cut before a tool call: base limit stays 4096.
    let (url, bodies) = common::recording_endpoint(vec![cut_reply.clone(), call_reply.clone(), done_reply.clone()]).await;
    let scratch = Scratch::new(&url, "chat_completions");
    std::fs::write(scratch.0.join("data/settings.json"), r#"{"provider":"test","model":"thinker","context_tokens":131072}"#).unwrap();
    let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
    common::drive_turn(&core, &mut rx, "single", &scratch.0.join("project"), "go").await;
    let limits: Vec<u64> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap()).collect();
    assert_eq!(limits, vec![4096, 4096, 4096]);
    // Two cuts before a tool call: jumps to 16384 and keeps 16384 on the follow-up round.
    let (url, bodies) = common::recording_endpoint(vec![cut_reply.clone(), cut_reply, call_reply, done_reply]).await;
    let scratch = Scratch::new(&url, "chat_completions");
    std::fs::write(scratch.0.join("data/settings.json"), r#"{"provider":"test","model":"thinker","context_tokens":131072}"#).unwrap();
    let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
    common::drive_turn(&core, &mut rx, "multi", &scratch.0.join("project"), "go").await;
    let limits: Vec<u64> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap()).collect();
    assert_eq!(limits, vec![4096, 4096, 16384, 16384]);
}

/// A server with an unknown cap between the base ask and the 4x jump refuses
/// 16384; stepping down tries the skipped 8192 instead of locking the turn at
/// 4096, keeps 8192 as the ceiling for later rounds, and never retries 16384.
#[tokio::test]
async fn refused_jump_tries_intermediate_raise_before_falling_back() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let (url, bodies) = common::recording_http_with(10, move |body| {
        let limit = serde_json::from_str::<Value>(body).unwrap()["max_tokens"].as_u64().unwrap();
        if limit > 10_000 {
            return (400, "application/json", json!({"error":{"message":"max_tokens must be <= 10000"}}).to_string());
        }
        let reply = if limit < 8192 {
            json!({"choices":[{"finish_reason":"length","message":{"role":"assistant","content":"","reasoning_content":"thinking..."}}],
                "usage":{"prompt_tokens":10,"completion_tokens":limit,"completion_tokens_details":{"reasoning_tokens":limit - 1}}})
        } else if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"list_dir","arguments":"{\"path\":\".\"}"}}]}}],
                "usage":{"prompt_tokens":10,"completion_tokens":50}})
        } else {
            json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"done"}}],"usage":{"prompt_tokens":10,"completion_tokens":10}})
        };
        (200, "application/json", reply.to_string())
    })
    .await;
    let scratch = Scratch::new(&url, "chat_completions");
    std::fs::write(scratch.0.join("data/settings.json"), r#"{"provider":"test","model":"thinker","context_tokens":131072}"#).unwrap();
    let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
    let events = common::drive_turn(&core, &mut rx, "cap-10k", &scratch.0.join("project"), "go").await;
    let limits: Vec<u64> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap()).collect();
    assert_eq!(limits, vec![4096, 4096, 16384, 8192, 8192]);
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"), "{events:?}");
}

/// Two non-consecutive cuts across separate tool rounds in the same turn raise
/// the base reply limit to 8192 so later rounds do not keep snapping back to 4096.
#[tokio::test]
async fn non_consecutive_cuts_in_a_turn_raise_base_limit_without_breaking_single_cut() {
    let cut_reply = json!({"choices":[{"finish_reason":"length","message":{"role":"assistant","content":"","reasoning_content":"thinking..."}}],"usage":{"prompt_tokens":10,"completion_tokens":4096,"completion_tokens_details":{"reasoning_tokens":4095}}});
    let call_reply = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"list_dir","arguments":"{\"path\":\".\"}"}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":50}});
    let call_reply_2 = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[{"id":"c2","type":"function","function":{"name":"list_dir","arguments":"{\"path\":\".\"}"}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":50}});
    let done_reply = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"done"}}],"usage":{"prompt_tokens":10,"completion_tokens":10}});
    let (url, bodies) = common::recording_endpoint(vec![cut_reply.clone(), call_reply, cut_reply, call_reply_2, done_reply]).await;
    let scratch = Scratch::new(&url, "chat_completions");
    std::fs::write(scratch.0.join("data/settings.json"), r#"{"provider":"test","model":"thinker","context_tokens":131072}"#).unwrap();
    let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
    common::drive_turn(&core, &mut rx, "non-consec", &scratch.0.join("project"), "go").await;
    let limits: Vec<u64> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap()).collect();
    assert_eq!(limits, vec![4096, 4096, 4096, 4096, 8192]);
}

/// Substantial finished summaries and visible-text-heavy replies on non-reporting
/// Chat Completions endpoints are not intercepted as near-limit cut thoughts.
#[tokio::test]
async fn substantial_finished_summary_is_not_intercepted_as_near_cut() {
    let summary = format!("Completed all requested edits and checks. {}", "Verified module output. ".repeat(14));
    assert!(summary.len() >= 256);
    let cases = [
        (4096usize, json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":summary}}],"usage":{"prompt_tokens":100,"completion_tokens":3500,"completion_tokens_details":{"reasoning_tokens":3200}}})),
        (4096usize, json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":summary}}],"usage":{"prompt_tokens":100,"completion_tokens":3500}})),
        (200usize, json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"x".repeat(200)}}],"usage":{"prompt_tokens":100,"completion_tokens":180}})),
    ];
    for (limit, reply) in cases {
        let (url, bodies) = common::recording_endpoint(vec![reply]).await;
        let scratch = Scratch::new(&url, "chat_completions");
        std::fs::write(scratch.0.join("data/settings.json"), json!({"provider":"test","model":"thinker","context_tokens":131072,"max_tokens":limit}).to_string()).unwrap();
        let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
        let events = common::drive_turn(&core, &mut rx, "summary", &scratch.0.join("project"), "go").await;
        assert_eq!(bodies.lock().unwrap().len(), 1, "must not add a continuation turn at limit {limit}");
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text.starts_with("[reply cut:"))));
        assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"), "{events:?}");
    }
}

/// Non-JSON XML tool-call leaks recover cleanly, and malformed JSON arguments
/// past column 80 report a snippet centered on the error offset.
#[tokio::test]
async fn xml_tool_call_leak_recovers_and_malformed_json_slices_error_column() {
    let bad_args = format!(r#"{{"path":"big.txt","content":"{}\q{}"}}"#, "a".repeat(200), "b".repeat(120));
    let xml_leak = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"<tool_call>bash\n<arg_key>command</arg_key><arg_value>echo ok</arg_value>\n</tool_call>"}}],"usage":{"prompt_tokens":10,"completion_tokens":20}});
    let bad_call = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"write_file","arguments":bad_args}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":90}});
    let done = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"done"}}],"usage":{"prompt_tokens":10,"completion_tokens":10}});
    let (url, bodies) = common::recording_endpoint(vec![xml_leak, bad_call, done]).await;
    let scratch = Scratch::new(&url, "chat_completions");
    let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
    let events = common::drive_turn(&core, &mut rx, "recover", &scratch.0.join("project"), "go").await;
    let bodies: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    assert_eq!(bodies.len(), 3);
    let second_last = bodies[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(second_last["role"], "user");
    assert!(second_last["content"].as_str().unwrap().contains("[tool call written as text: nothing ran. The arguments were not valid JSON."));
    let tool_err = events.iter().find_map(|e| match e {
        AgentEvent::ToolEnd { ok: false, output, .. } => Some(output.as_str()),
        _ => None,
    }).expect("malformed tool call produces an error ToolEnd");
    assert!(tool_err.contains("invalid JSON") && tool_err.contains("Arguments sent: ...") && tool_err.contains(r"\q") && !tool_err.contains("big.txt"), "{tool_err}");
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"), "{events:?}");
}

/// Bounded non-sticky 4,096 soft-checkpoint pure-thought ladder at High and Medium effort:
/// - Opens at 4,096; Cut #1 jumps immediately 4,096 -> 16,384 keeping reasoning;
/// - Cut #2 (20,480 < 28,672) escalates 16,384 -> 32,768 keeping reasoning;
/// - Cut #3 hits >= 28,672 cumulative (53,248), evicts circular thoughts, emits an action-oriented
///   recovery steer, and stays at 32,768 for 2 evicted recovery retries;
/// - Cut #4+ withholds circular thought and stops cleanly after 2 evicted retries (`stop_reason = "length"`);
/// - Any uncut tool call immediately snaps base ask back to 4,096 (non-sticky).
#[tokio::test]
async fn soft_checkpoint_4k_thought_cuts_jump_to_16k_then_32k_evict_and_snap_back() {
    let thought = |text: &str, used: u64| {
        json!({
            "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "reasoning_content": text}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": used, "completion_tokens_details": {"reasoning_tokens": used - 1}}
        })
    };
    let ok_call = json!({
        "choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "list_dir", "arguments": "{\"path\":\".\"}"}}]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 40}
    });
    let done = json!({
        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "final answer"}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 12}
    });
    let (url, bodies) = common::recording_endpoint(vec![
        thought("first-thought-anchor", 4_096),
        thought("second-thought-anchor", 16_384),
        thought("circular-thought-three", 32_768),
        thought("circular-thought-four", 32_768),
        ok_call,
        done,
    ])
    .await;
    let scratch = Scratch::new(&url, "chat_completions");
    std::fs::write(
        scratch.0.join("data/settings.json"),
        json!({"provider": "test", "model": "thinker", "max_tokens": 4096, "reasoning_effort": "high"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        scratch.0.join("data/providers.json"),
        json!({"providers": {"test": {
            "base_url": url,
            "api_key": "fixture-key",
            "wire_api": "chat_completions",
            "models": [{"id": "thinker", "context_tokens": 262_144, "max_tokens": 131_072}]
        }}})
        .to_string(),
    )
    .unwrap();
    let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
    let events = common::drive_turn(&core, &mut rx, "capped-ladder", &scratch.0.join("project"), "solve").await;
    let bodies: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    assert_eq!(bodies.len(), 6);
    let limits: Vec<u64> = bodies.iter().map(|b| b["max_tokens"].as_u64().unwrap()).collect();
    assert_eq!(limits, vec![4_096, 16_384, 32_768, 32_768, 32_768, 4_096]);

    // After cut #1: kept reasoning, jumped immediately 4,096 -> 16,384.
    let req2 = bodies[1].to_string();
    assert!(req2.contains("first-thought-anchor"), "cut #1 must keep reasoning: {req2}");
    assert!(req2.contains("max_tokens (4096) before any tool call; the next reply may be up to 16384 tokens: continue from where it stopped: think briefly, then act."), "cut #1 jumps immediately to 16k: {req2}");
    assert!(!req2.contains("circular thought was not retained"), "cut #1 must not evict: {req2}");

    // After cut #2: kept reasoning (20,480 < 28,672), escalated 16,384 -> 32,768.
    let req3 = bodies[2].to_string();
    assert!(req3.contains("second-thought-anchor"), "cut #2 must keep reasoning: {req3}");
    assert!(req3.contains("max_tokens (16384) before any tool call; the next reply may be up to 32768 tokens: continue from where it stopped: think briefly, then act."), "cut #2 escalates cleanly to 32k: {req3}");
    assert!(!req3.contains("circular thought was not retained"), "cut #2 must not evict: {req3}");

    // After cut #3: reached >= 28,672 cumulative thought tokens (53,248), evicted circular thoughts,
    // emitted crisp action-oriented recovery steering note, and stayed capped at 32,768.
    let req4 = bodies[3].to_string();
    assert!(
        !req4.contains("first-thought-anchor")
            && !req4.contains("second-thought-anchor")
            && !req4.contains("circular-thought-three"),
        "cut #3 must evict circular thoughts: {req4}"
    );
    assert!(req4.contains("circular thought was not retained"), "cut #3 emits eviction note: {req4}");
    assert!(req4.contains("without emitting a tool call") && req4.contains("short script or tool call"), "cut #3 emits crisp action-oriented steer: {req4}");
    assert!(!req4.contains("65536"), "cut #3 must never advertise >32k: {req4}");

    // After cut #4: withholds circular thought and stays capped at 32,768 (never 65k).
    let req5 = bodies[4].to_string();
    assert!(!req5.contains("circular-thought-four"), "cut #4 must withhold circular thought: {req5}");
    assert!(!req5.contains("65536"), "cut #4 must never advertise >32k: {req5}");
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"), "{events:?}");

    // Repeated unrecoverable pure-thought cuts at High & Medium follow [4k, 16k, 32k, 32k, 32k] and stop cleanly with stop_reason = "length".
    for effort in ["high", "medium"] {
        let (stall_url, stall_bodies) = common::recording_endpoint(vec![
            thought("t1", 4_096),
            thought("t2", 16_384),
            thought("t3", 32_768),
            thought("t4", 32_768),
            thought("t5", 32_768),
            thought("t6", 32_768),
        ])
        .await;
        let stall_scratch = Scratch::new(&stall_url, "chat_completions");
        std::fs::write(
            stall_scratch.0.join("data/settings.json"),
            json!({"provider": "test", "model": "thinker", "max_tokens": 4096, "reasoning_effort": effort}).to_string(),
        )
        .unwrap();
        std::fs::write(
            stall_scratch.0.join("data/providers.json"),
            json!({"providers": {"test": {
                "base_url": stall_url,
                "api_key": "fixture-key",
                "wire_api": "chat_completions",
                "models": [{"id": "thinker", "context_tokens": 262_144, "max_tokens": 131_072}]
            }}})
            .to_string(),
        )
        .unwrap();
        let (stall_core, mut stall_rx) = Core::new(stall_scratch.0.join("data")).unwrap();
        let stall_events = common::drive_turn(&stall_core, &mut stall_rx, "stalled-ladder", &stall_scratch.0.join("project"), "solve").await;
        let stall_limits: Vec<u64> = stall_bodies
            .lock()
            .unwrap()
            .iter()
            .map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap())
            .collect();
        assert_eq!(stall_limits, vec![4_096, 16_384, 32_768, 32_768, 32_768], "{effort}");
        assert!(matches!(stall_events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "length"), "{effort}: {stall_events:?}");
    }
}

/// Control-theoretic 2-turn exponential cooldown hysteresis on soft-checkpoint cuts:
/// - Turn 1 always starts at 4,096 (`first_max_tokens` unchanged);
/// - Rambling cut (recovery <= 4,096 tokens) snaps IMMEDIATELY back to 4,096 (`[4096, 16384, 4096]`);
/// - Genuine deep-reasoning cut (recovery > 4,096 tokens) holds 8,192 for strictly 2 turns then drops
///   cleanly to 4,096 (`[4096, 16384, 8192, 8192, 4096]`) with zero sticky latch even if burst turns
///   exceed 4,096 tokens;
/// - Quick tool turn (<= 2,048 tokens) during cooldown exits IMMEDIATELY to 4,096 (`[4096, 16384, 8192, 4096]`);
/// - A cut during cooldown clears prior cooldown so a rambling recovery snaps back to 4,096;
/// - A cut tool-call recovery > 4,096 also gets bounded 8,192 cooldown;
/// - Provider refusal (`no_room` / `on_refused`) clears cooldown and NEVER asks for 8,192 again;
/// - A subsequent user turn in the same session always opens fresh at 4,096.
#[tokio::test]
async fn soft_checkpoint_cut_hysteresis_cooldown_early_exit_and_refusal_safety() {
    let thought_cut = |used: u64| {
        json!({
            "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "reasoning_content": "deep thought..."}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": used, "completion_tokens_details": {"reasoning_tokens": used - 1}}
        })
    };
    let call_cut = |id: &str, used: u64| {
        json!({
            "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": id, "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"a.txt\",\"content\":\"cut"}}]}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": used}
        })
    };
    let tool_turn = |id: &str, used: u64| {
        json!({
            "choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": id, "type": "function", "function": {"name": "list_dir", "arguments": "{\"path\":\".\"}"}}]}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": used}
        })
    };
    let done = |used: u64| {
        json!({
            "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": used}
        })
    };

    let run_script = |replies: Vec<(u16, &'static str, String)>| async move {
        let (url, bodies) = common::recording_http_script(replies).await;
        let scratch = Scratch::new(&url, "chat_completions");
        std::fs::write(
            scratch.0.join("data/settings.json"),
            json!({"provider": "test", "model": "thinker", "max_tokens": 4096, "reasoning_effort": "high"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            scratch.0.join("data/providers.json"),
            json!({"providers": {"test": {
                "base_url": url,
                "api_key": "fixture-key",
                "wire_api": "chat_completions",
                "models": [{"id": "thinker", "context_tokens": 262_144, "max_tokens": 131_072}]
            }}})
            .to_string(),
        )
        .unwrap();
        let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
        let events = common::drive_turn(&core, &mut rx, "hyst", &scratch.0.join("project"), "solve").await;
        let limits: Vec<u64> = bodies
            .lock()
            .unwrap()
            .iter()
            .map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap())
            .collect();
        (limits, events)
    };
    let ok = |v: Value| (200u16, "application/json", v.to_string());

    // Test 5 (turn 1): fresh turn opens at 4,096.
    let (first_limits, first_events) = run_script(vec![ok(done(12))]).await;
    assert_eq!(first_limits, vec![4_096]);
    assert!(matches!(first_events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));

    // Test 1: Rambling cut (recovery uses 2,200 <= 4,096) snaps IMMEDIATELY back to 4,096.
    let (rambling_limits, rambling_events) = run_script(vec![
        ok(thought_cut(4_096)),
        ok(tool_turn("c1", 2_200)),
        ok(done(12)),
    ])
    .await;
    assert_eq!(rambling_limits, vec![4_096, 16_384, 4_096]);
    assert!(matches!(rambling_events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));

    // Test 2: Genuine deep-reasoning cut (recovery 5,500 > 4,096, burst turns 3,200 > 2,048) -> [4096, 16384, 8192, 8192, 4096].
    let (burst_limits, burst_events) = run_script(vec![
        ok(thought_cut(4_096)),
        ok(tool_turn("c1", 5_500)),
        ok(tool_turn("c2", 3_200)),
        ok(tool_turn("c3", 3_200)),
        ok(done(12)),
    ])
    .await;
    assert_eq!(burst_limits, vec![4_096, 16_384, 8_192, 8_192, 4_096]);
    assert!(matches!(burst_events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));

    // Test 2b: Strictly bounded 2-turn cooldown (zero sticky latch even when burst turns themselves exceed 4,096).
    let (bounded_limits, _) = run_script(vec![
        ok(thought_cut(4_096)),
        ok(tool_turn("c1", 5_500)),
        ok(tool_turn("c2", 5_500)),
        ok(tool_turn("c3", 5_500)),
        ok(done(12)),
    ])
    .await;
    assert_eq!(bounded_limits, vec![4_096, 16_384, 8_192, 8_192, 4_096]);

    // Test 3: Early exit on quick tool turn (800 <= 2,048) snaps IMMEDIATELY to 4,096.
    let (early_limits, early_events) = run_script(vec![
        ok(thought_cut(4_096)),
        ok(tool_turn("c1", 5_500)),
        ok(tool_turn("c2", 800)),
        ok(done(12)),
    ])
    .await;
    assert_eq!(early_limits, vec![4_096, 16_384, 8_192, 4_096]);
    assert!(matches!(early_events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));

    // Bonus: Cut during cooldown clears prior cooldown so a rambling recovery (2,200 <= 4,096) snaps to 4,096.
    let (cut_during_cd_limits, _) = run_script(vec![
        ok(thought_cut(4_096)),
        ok(tool_turn("c1", 5_500)),
        ok(thought_cut(8_192)),
        ok(tool_turn("c2", 2_200)),
        ok(done(12)),
    ])
    .await;
    assert_eq!(cut_during_cd_limits, vec![4_096, 16_384, 8_192, 16_384, 4_096]);

    // Bonus: Cut tool-call recovery > 4,096 also enters bounded 8,192 cooldown and exits early on quick turn.
    let (call_cut_limits, _) = run_script(vec![
        ok(call_cut("c1", 4_096)),
        ok(tool_turn("c2", 5_500)),
        ok(tool_turn("c3", 800)),
        ok(done(12)),
    ])
    .await;
    assert_eq!(call_cut_limits, vec![4_096, 16_384, 8_192, 4_096]);

    // Test 4: Provider refusal (no_room = true / on_refused()) clears cooldown and NEVER asks for 8,192 again.
    let refused_4k = (400u16, "application/json", json!({"error": {"message": "max_tokens must be <= 4096"}}).to_string());
    let (refused_thought_limits, refused_thought_events) = run_script(vec![
        ok(thought_cut(4_096)),
        refused_4k.clone(),
        refused_4k.clone(),
        ok(tool_turn("c1", 5_500)),
        ok(done(12)),
    ])
    .await;
    assert_eq!(refused_thought_limits, vec![4_096, 16_384, 8_192, 4_096, 4_096]);
    assert!(matches!(refused_thought_events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));

    // Test 4b: Refused cut tool-call room (skips step_down, trips on_refused + no_room) never asks for 8,192.
    let (refused_call_limits, refused_call_events) = run_script(vec![
        ok(call_cut("c1", 4_096)),
        refused_4k,
        ok(tool_turn("c2", 5_500)),
        ok(done(12)),
    ])
    .await;
    assert_eq!(refused_call_limits, vec![4_096, 16_384, 4_096, 4_096]);
    assert!(matches!(refused_call_events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));

    // Test 5b: Turn 2 of a multi-turn session opens fresh at 4,096 even when Turn 1 ended in cooldown.
    let (url, bodies) = common::recording_http_script(vec![
        ok(thought_cut(4_096)),
        ok(done(5_500)),
        ok(done(12)),
    ])
    .await;
    let scratch = Scratch::new(&url, "chat_completions");
    std::fs::write(
        scratch.0.join("data/settings.json"),
        json!({"provider": "test", "model": "thinker", "max_tokens": 4096, "reasoning_effort": "high"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        scratch.0.join("data/providers.json"),
        json!({"providers": {"test": {
            "base_url": url,
            "api_key": "fixture-key",
            "wire_api": "chat_completions",
            "models": [{"id": "thinker", "context_tokens": 262_144, "max_tokens": 131_072}]
        }}})
        .to_string(),
    )
    .unwrap();
    let (core, mut rx) = Core::new(scratch.0.join("data")).unwrap();
    common::drive_turn(&core, &mut rx, "two-turns", &scratch.0.join("project"), "turn 1").await;
    common::drive_turn(&core, &mut rx, "two-turns", &scratch.0.join("project"), "turn 2").await;
    let multi_turn_limits: Vec<u64> = bodies
        .lock()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(multi_turn_limits, vec![4_096, 16_384, 4_096]);
}
