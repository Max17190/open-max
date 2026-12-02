//! A reply the output limit cut while the model was still reasoning, on the
//! native Messages and Responses wires: what the continuation sends, and
//! what an endpoint the reasoning does not belong to receives instead.
#![allow(clippy::disallowed_methods)]
mod common;

use open_max_core::{config::ApprovalMode, state::Core, types::AgentEvent};
use serde_json::{json, Value};
use std::path::PathBuf;

const NOTE: &str = "[reply cut: it reached max_tokens (1024) before any tool call; continue from where it stopped, then act.]";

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

/// Bounded pure-thought cut ladder at High and Medium effort:
/// - Cut #1 opens at 12,288, keeps the reasoning block, and emits a calm continuation note.
/// - Cut #2 keeps the reasoning block (24,576 < 49,152) and escalates step 1 to 24,576.
/// - Cut #3 hits 49,152 cumulative thought tokens, evicts circular cut thoughts, and escalates step 2 to 49,152.
/// - Cut #4+ evicts/withholds circular cut thoughts and stays hard-capped at 49,152 (never 98k),
///   stopping cleanly after 2 evicted retries (`stop_reason = "length"`).
#[tokio::test]
async fn high_effort_thought_cuts_escalate_to_49k_and_evict_from_cut_three() {
    let thought = |text: &str, used: u64| {
        json!({
            "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "reasoning_content": text}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": used, "completion_tokens_details": {"reasoning_tokens": used - 1}}
        })
    };
    let done = json!({
        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "final answer"}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 12}
    });
    let (url, bodies) = common::recording_endpoint(vec![
        thought("first-thought-anchor", 12_288),
        thought("second-thought-anchor", 12_288),
        thought("circular-thought-three", 24_576),
        thought("circular-thought-four", 49_152),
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
    assert_eq!(bodies.len(), 5);
    let limits: Vec<u64> = bodies.iter().map(|b| b["max_tokens"].as_u64().unwrap()).collect();
    assert_eq!(limits, vec![12_288, 12_288, 24_576, 49_152, 49_152]);

    // After cut #1: kept reasoning, stayed at 12,288, calm continuation note.
    let req2 = bodies[1].to_string();
    assert!(req2.contains("first-thought-anchor"), "cut #1 must keep reasoning: {req2}");
    assert!(req2.contains("continue from where it stopped, then act."), "cut #1 emits calm continuation note: {req2}");
    assert!(!req2.contains("stop re-deriving in prose"), "cut #1 must not use panic wording: {req2}");

    // After cut #2: cumulative 24,576 < 49,152 keeps reasoning and escalates step 1 to 24,576.
    let req3 = bodies[2].to_string();
    assert!(req3.contains("first-thought-anchor") && req3.contains("second-thought-anchor"), "cut #2 must retain reasoning below 49,152: {req3}");
    assert!(!req3.contains("circular thought was not retained"), "cut #2 must not evict below 49,152: {req3}");
    assert!(req3.contains("24576"), "cut #2 advertises 24,576 ask: {req3}");

    // After cut #3: reached 49,152 cumulative thought tokens, evicted circular cut thoughts, escalated step 2 to 49,152.
    let req4 = bodies[3].to_string();
    assert!(!req4.contains("first-thought-anchor") && !req4.contains("second-thought-anchor") && !req4.contains("circular-thought-three"), "cut #3 must evict circular thoughts: {req4}");
    assert!(req4.contains("circular thought was not retained"), "cut #3 emits eviction note: {req4}");
    assert!(req4.contains("49152") && req4.contains("stop deliberating and immediately emit a concrete tool call or final answer now."), "cut #3 emits firm action note with 49,152 ask: {req4}");
    assert!(!req4.contains("98304"), "cut #3 must never advertise >49k: {req4}");

    // After cut #4: withholds circular thought and stays hard-capped at 49,152 (never 98k).
    let req5 = bodies[4].to_string();
    assert!(!req5.contains("circular-thought-four"), "cut #4 must withhold circular thought: {req5}");
    assert!(!req5.contains("98304"), "cut #4 must never advertise >49k: {req5}");
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"), "{events:?}");

    // Repeated pure-thought cuts escalate 12,288 -> 24,576 -> 49,152, never uncap past 49,152, and stop cleanly after 2 evicted retries with stop_reason = "length".
    let (stall_url, stall_bodies) = common::recording_endpoint(vec![
        thought("t1", 12_288),
        thought("t2", 12_288),
        thought("t3", 24_576),
        thought("t4", 49_152),
        thought("t5", 49_152),
        thought("t6", 49_152),
    ])
    .await;
    let stall_scratch = Scratch::new(&stall_url, "chat_completions");
    std::fs::write(
        stall_scratch.0.join("data/settings.json"),
        json!({"provider": "test", "model": "thinker", "max_tokens": 4096, "reasoning_effort": "high"}).to_string(),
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
    assert_eq!(stall_limits, vec![12_288, 12_288, 24_576, 49_152, 49_152]);
    assert!(matches!(stall_events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "length"), "{stall_events:?}");

    // Medium (12,288): keeps cuts #1/#2 (12,288 -> 24,576), evicts at cut #3 (49,152) and escalates to 49,152, grants 2 evicted retries, then stops `length`.
    let (med_url, med_bodies) = common::recording_endpoint(vec![
        thought("m1", 12_288),
        thought("m2", 12_288),
        thought("m3", 24_576),
        thought("m4", 49_152),
        thought("m5", 49_152),
        thought("m6", 49_152),
    ])
    .await;
    let med_scratch = Scratch::new(&med_url, "chat_completions");
    std::fs::write(
        med_scratch.0.join("data/settings.json"),
        json!({"provider": "test", "model": "thinker", "max_tokens": 4096, "reasoning_effort": "medium"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        med_scratch.0.join("data/providers.json"),
        json!({"providers": {"test": {
            "base_url": med_url,
            "api_key": "fixture-key",
            "wire_api": "chat_completions",
            "models": [{"id": "thinker", "context_tokens": 262_144, "max_tokens": 131_072}]
        }}})
        .to_string(),
    )
    .unwrap();
    let (med_core, mut med_rx) = Core::new(med_scratch.0.join("data")).unwrap();
    let med_events = common::drive_turn(&med_core, &mut med_rx, "med-stalled-ladder", &med_scratch.0.join("project"), "solve").await;
    let med_limits: Vec<u64> = med_bodies
        .lock()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(med_limits, vec![12_288, 12_288, 24_576, 49_152, 49_152]);
    assert!(matches!(med_events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "length"), "{med_events:?}");
}
