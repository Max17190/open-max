#![allow(clippy::disallowed_methods)]
mod common;

use common::{
    drive_turn, error_messages, harness_notes, parse_bodies, recording_endpoint,
    recording_http_with, recording_responses, stop_reason, tool_outcomes, TempWorkspace,
};
use open_max_core::{config::ApprovalMode, sessions};
use serde_json::{json, Value};

const NOTE: &str = "[reply cut: it reached max_tokens (1024) in reasoning before any tool call; emit your tool call now with minimal extra reasoning.]";

fn thinker_workspace(url: &str, wire_api: &str, settings: Value) -> TempWorkspace {
    let ws = TempWorkspace::new("cut-reasoning");
    ws.write_settings(settings);
    ws.write_providers(json!({"providers":{"test":{"base_url":url,"api_key":"fixture-key","wire_api":wire_api}}}));
    ws.trust(ApprovalMode::Auto);
    ws
}

fn high_thinker_workspace(url: &str, effort: &str) -> TempWorkspace {
    let ws = TempWorkspace::new("cut-ladder");
    ws.write_settings(json!({"provider":"test","model":"thinker","max_tokens":4096,"reasoning_effort":effort}));
    ws.write_providers(json!({"providers":{"test":{"base_url":url,"api_key":"fixture-key","wire_api":"chat_completions","models":[{"id":"thinker","context_tokens":262_144,"max_tokens":131_072}]}}}));
    ws.trust(ApprovalMode::Auto);
    ws
}

fn limits_of(bodies: &[Value], field: &str) -> Vec<u64> {
    bodies.iter().map(|b| b[field].as_u64().unwrap()).collect()
}

fn cut_thought_reply(text: &str, used: u64) -> Value {
    json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "reasoning_content": text}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": used, "completion_tokens_details": {"reasoning_tokens": used - 1}}
    })
}

fn list_call_reply(id: &str) -> Value {
    json!({
        "choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": id, "type": "function", "function": {"name": "list_dir", "arguments": "{\"path\":\".\"}"}}]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 50}
    })
}

fn done_reply(text: &str) -> Value {
    json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": text}}], "usage": {"prompt_tokens": 100, "completion_tokens": 10}})
}

async fn two_turns(ws: &TempWorkspace) -> String {
    let (core, mut rx) = ws.core();
    let first = drive_turn(&core, &mut rx, "cut", &ws.project, "go").await;
    let errors = format!("{:?}", error_messages(&first));
    core.settings.lock().unwrap().model = "another".into();
    drive_turn(&core, &mut rx, "cut", &ws.project, "and now?").await;
    errors
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_messages_reply_cut_while_thinking_goes_back_as_its_thinking_alone() {
    let thinking = json!({"type":"thinking","thinking":"half a thought","signature":"fixture-signature"});
    let reply = |content: Value, stop: &str, used: u64| json!({"id":"msg-fixture","type":"message","role":"assistant","model":"thinker","content":content,"stop_reason":stop,"usage":{"input_tokens":10,"output_tokens":used}});
    let (url, bodies) = recording_endpoint(vec![
        reply(json!([thinking]), "max_tokens", 1024),
        reply(json!([{"type":"text","text":"done"}]), "end_turn", 5),
        reply(json!([{"type":"text","text":"done again"}]), "end_turn", 5),
    ])
    .await;
    let ws = thinker_workspace(&url, "anthropic", json!({"provider":"test","model":"thinker","context_tokens":32768,"max_tokens":1024}));
    assert_eq!(two_turns(&ws).await, "[]");
    let bodies = parse_bodies(&bodies);
    assert_eq!(bodies.len(), 3);
    let messages = bodies[1]["messages"].as_array().unwrap();
    let at = messages.iter().position(|m| m["role"] == "assistant").unwrap();
    assert_eq!(messages[at]["content"], json!([thinking]));
    assert_eq!(messages[at + 1]["role"], "user");
    assert!(messages[at + 1].to_string().contains(NOTE));

    let switched = bodies[2]["messages"].as_array().unwrap();
    let text = bodies[2].to_string();
    assert!(!text.contains("half a thought") && !text.contains("fixture-signature") && text.contains(NOTE));
    assert!(switched.iter().filter(|m| m["role"] == "assistant").all(|m| m["content"].as_array().is_some_and(|b| !b.is_empty())));
    assert_eq!(switched.iter().filter(|m| m["role"] == "assistant").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_responses_reply_cut_while_reasoning_goes_back_as_its_reasoning_item_alone() {
    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque-state"});
    let completed = |output: Value, used: u64| json!({"type":"response.completed","response":{"status":"completed","output":output,"usage":{"input_tokens":10,"output_tokens":used}}});
    let answer = |text: &str| json!([{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]}]);
    let incomplete = json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[reasoning],"usage":{"input_tokens":10,"output_tokens":1024}}});

    for cut in [incomplete, completed(json!([reasoning]), 1024)] {
        let (url, bodies) = recording_responses(vec![cut, completed(answer("done"), 5), completed(answer("done again"), 5)]).await;
        let ws = thinker_workspace(&url, "responses", json!({"provider":"test","model":"thinker","context_tokens":32768,"max_tokens":1024}));
        assert_eq!(two_turns(&ws).await, "[]");
        let bodies = parse_bodies(&bodies);
        assert_eq!(bodies.len(), 3);
        let input = bodies[1]["input"].as_array().unwrap();
        let at = input.iter().position(|item| item == &reasoning).unwrap();
        assert_eq!((&input[at + 1]["role"], &input[at + 1]["content"]), (&json!("user"), &json!(NOTE)));
        for body in &bodies[1..] {
            assert!(!body["input"].as_array().unwrap().iter().any(|i| i["role"] == "assistant" && i["content"].as_str().is_none_or(str::is_empty)));
        }
        let text = bodies[2].to_string();
        assert!(!text.contains("opaque-state") && text.contains(NOTE));
    }
}

async fn server_turn(wire: &'static str, needed: u64, reports: bool, declared: bool) -> (Vec<u64>, usize, String) {
    let field = if wire == "responses" { "max_output_tokens" } else { "max_tokens" };
    let (url, bodies) = recording_http_with(10, move |body| {
        let limit = serde_json::from_str::<Value>(body).unwrap()[field].as_u64().unwrap();
        let (used, cut) = (needed.min(limit), needed > limit && reports);
        let usage = json!({"input_tokens":10,"output_tokens":used,"output_tokens_details":{"reasoning_tokens":used-1}});
        let reply = match wire {
            "responses" if cut => json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[],"usage":usage}}),
            "responses" => json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"finished"}]}],"usage":usage}}),
            "anthropic" => json!({"type":"message","role":"assistant","stop_reason":if cut { "max_tokens" } else { "end_turn" },"content":[{"type":"text","text":"finished"}],"usage":{"input_tokens":10,"output_tokens":used}}),
            _ => json!({"choices":[{"finish_reason":if cut { "length" } else { "stop" },"message":{"role":"assistant","content":"finished"}}],"usage":{"prompt_tokens":10,"completion_tokens":used,"completion_tokens_details":{"reasoning_tokens":used-1}}}),
        };
        if wire == "responses" { (200, "text/event-stream", format!("data: {reply}\n\n")) } else { (200, "application/json", reply.to_string()) }
    })
    .await;
    let ws = thinker_workspace(&url, wire, json!({"provider":"test","model":"thinker","context_tokens":131072}));
    if declared {
        ws.write_providers(json!({"providers":{"test":{"base_url":url,"api_key":"fixture-key","wire_api":wire,"compat":{"reports_cuts":true}}}}));
    }
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, "limits", &ws.project, "go").await;
    let limits = limits_of(&parse_bodies(&bodies), field);
    let notes = harness_notes(&events).into_iter().filter(|t| t.starts_with("[reply cut:")).count();
    (limits, notes, stop_reason(&events).to_string())
}

#[tokio::test]
async fn another_vendors_server_keeps_the_silent_cut_rules_on_every_wire() {
    let long = |limits: &[u64], notes| (limits.to_vec(), notes, "length".to_string());
    let mut got = Vec::new();
    for wire in ["chat_completions", "responses", "anthropic"] {
        got.push(server_turn(wire, 2872, false, false).await);
        for reports in [false, true] {
            got.push(server_turn(wire, u64::MAX / 4, reports, false).await);
        }
    }
    let finished = (vec![4096, 4096, 16384], 2, "stop".to_string());
    let ceiling = long(&[4096, 4096, 16384, 16384, 16384, 16384], 5);
    assert_eq!(got, [
        finished.clone(), ceiling.clone(), ceiling.clone(),
        finished.clone(), ceiling.clone(), ceiling,
        finished, long(&[4096, 16384, 4096, 4096, 4096], 4), long(&[4096, 16384, 4096, 4096, 4096], 4),
    ]);
}

#[tokio::test]
async fn a_server_declared_to_report_cuts_gets_the_vendor_rules_on_responses_and_messages() {
    let mut got = Vec::new();
    for wire in ["responses", "anthropic", "chat_completions"] {
        for declared in [false, true] {
            for needed in [2872, 4096] {
                got.push(server_turn(wire, needed, true, declared).await);
            }
            got.push(server_turn(wire, u64::MAX / 4, true, declared).await);
        }
    }
    let row = |limits: &[u64], notes, stop: &str| (limits.to_vec(), notes, stop.to_string());
    let finished = row(&[4096, 4096, 16384], 2, "stop");
    let silent = [finished.clone(), finished.clone(), row(&[4096, 4096, 16384, 16384, 16384, 16384], 5, "length")];
    let declared = |never_ends| vec![row(&[4096], 0, "stop"), row(&[4096], 0, "stop"), never_ends];
    let messages = [finished.clone(), row(&[4096, 16384], 1, "stop"), row(&[4096, 16384, 4096, 4096, 4096], 4, "length")];
    assert_eq!(got, [
        silent.to_vec(), declared(row(&[4096, 4096, 16384, 32768, 32768, 32768, 32768], 6, "length")),
        messages.to_vec(), declared(row(&[4096, 16384, 32768, 32768, 32768, 32768], 5, "length")),
        silent.to_vec(), silent.to_vec(),
    ].concat());
}

#[tokio::test]
async fn multi_cut_chain_raises_base_limit_for_later_rounds_while_single_cut_does_not() {
    let cut = cut_thought_reply("thinking...", 4096);
    for (replies, expected) in [
        (vec![cut.clone(), list_call_reply("c1"), done_reply("done")], vec![4096, 4096, 4096]),
        (vec![cut.clone(), cut, list_call_reply("c1"), done_reply("done")], vec![4096, 4096, 16384, 16384]),
    ] {
        let (url, bodies) = recording_endpoint(replies).await;
        let ws = thinker_workspace(&url, "chat_completions", json!({"provider":"test","model":"thinker","context_tokens":131072}));
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "cut-chain", &ws.project, "go").await;
        assert_eq!(limits_of(&parse_bodies(&bodies), "max_tokens"), expected);
    }
}

#[tokio::test]
async fn refused_jump_tries_intermediate_raise_before_falling_back() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let (url, bodies) = recording_http_with(10, move |body| {
        let limit = serde_json::from_str::<Value>(body).unwrap()["max_tokens"].as_u64().unwrap();
        if limit > 10_000 {
            return (400, "application/json", json!({"error":{"message":"max_tokens must be <= 10000"}}).to_string());
        }
        let reply = if limit < 8192 {
            cut_thought_reply("thinking...", limit)
        } else if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            list_call_reply("c1")
        } else {
            done_reply("done")
        };
        (200, "application/json", reply.to_string())
    })
    .await;
    let ws = thinker_workspace(&url, "chat_completions", json!({"provider":"test","model":"thinker","context_tokens":131072}));
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, "cap-10k", &ws.project, "go").await;
    assert_eq!(limits_of(&parse_bodies(&bodies), "max_tokens"), vec![4096, 4096, 16384, 8192, 8192]);
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test]
async fn non_consecutive_cuts_in_a_turn_raise_base_limit_without_breaking_single_cut() {
    let cut = cut_thought_reply("thinking...", 4096);
    let (url, bodies) = recording_endpoint(vec![cut.clone(), list_call_reply("c1"), cut, list_call_reply("c2"), done_reply("done")]).await;
    let ws = thinker_workspace(&url, "chat_completions", json!({"provider":"test","model":"thinker","context_tokens":131072}));
    let (core, mut rx) = ws.core();
    drive_turn(&core, &mut rx, "non-consec", &ws.project, "go").await;
    assert_eq!(limits_of(&parse_bodies(&bodies), "max_tokens"), vec![4096, 4096, 4096, 4096, 8192]);
}

#[tokio::test]
async fn substantial_finished_summary_is_not_intercepted_as_near_cut() {
    let summary = format!("Completed all requested edits and checks. {}", "Verified module output. ".repeat(14));
    assert!(summary.len() >= 256);
    for (limit, reply) in [
        (4096usize, json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":summary}}],"usage":{"prompt_tokens":100,"completion_tokens":3500,"completion_tokens_details":{"reasoning_tokens":3200}}})),
        (4096usize, json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":summary}}],"usage":{"prompt_tokens":100,"completion_tokens":3500}})),
        (200usize, json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"x".repeat(200)}}],"usage":{"prompt_tokens":100,"completion_tokens":180}})),
    ] {
        let (url, bodies) = recording_endpoint(vec![reply]).await;
        let ws = thinker_workspace(&url, "chat_completions", json!({"provider":"test","model":"thinker","context_tokens":131072,"max_tokens":limit}));
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "summary", &ws.project, "go").await;
        assert_eq!(bodies.lock().unwrap().len(), 1);
        assert!(!harness_notes(&events).iter().any(|t| t.starts_with("[reply cut:")));
        assert_eq!(stop_reason(&events), "stop");
    }
}

#[tokio::test]
async fn xml_tool_call_leak_recovers_and_malformed_json_slices_error_column() {
    let bad_args = format!(r#"{{"path":"big.txt","content":"{}\q{}"}}"#, "a".repeat(200), "b".repeat(120));
    let xml_leak = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"<tool_call>bash\n<arg_key>command</arg_key><arg_value>echo ok</arg_value>\n</tool_call>"}}],"usage":{"prompt_tokens":10,"completion_tokens":20}});
    let bad_call = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"write_file","arguments":bad_args}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":90}});
    let (url, bodies) = recording_endpoint(vec![xml_leak, bad_call, done_reply("done")]).await;
    let ws = thinker_workspace(&url, "chat_completions", json!({"provider":"test","model":"thinker","context_tokens":32768,"max_tokens":1024}));
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, "recover", &ws.project, "go").await;
    let bodies = parse_bodies(&bodies);
    assert_eq!(bodies.len(), 3);
    let second_last = bodies[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(second_last["role"], "user");
    assert!(second_last["content"].as_str().unwrap().contains("[tool call written as text: nothing ran. The arguments were not valid JSON."));
    let (_, _, tool_err) = tool_outcomes(&events).into_iter().find(|(_, ok, _)| !ok).expect("error ToolEnd");
    assert!(tool_err.contains("invalid JSON") && tool_err.contains("Arguments sent: ...") && tool_err.contains(r"\q") && !tool_err.contains("big.txt"), "{tool_err}");
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test]
async fn soft_checkpoint_16k_thought_cuts_step_32k_64k_evict_at_48k_and_promote_sticky_32k() {
    let (url, bodies) = recording_endpoint(vec![
        cut_thought_reply("first-thought-anchor", 16_384),
        cut_thought_reply("second-thought-anchor", 32_768),
        cut_thought_reply("circular-thought-three", 65_536),
        list_call_reply("c1"),
        done_reply("final answer"),
    ])
    .await;
    let ws = high_thinker_workspace(&url, "high");
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, "capped-ladder", &ws.project, "solve").await;
    let bodies = parse_bodies(&bodies);
    assert_eq!(limits_of(&bodies, "max_tokens"), vec![16_384, 32_768, 65_536, 65_536, 32_768]);

    let req2 = bodies[1].to_string();
    assert!(req2.contains("first-thought-anchor") && req2.contains("max_tokens (16384) in reasoning before any tool call; emit your tool call now with minimal extra reasoning."));
    assert!(!req2.contains("32768 tokens") && !req2.contains("16384 tokens") && !req2.contains("circular thought was not retained"));

    let req3 = bodies[2].to_string();
    assert!(!req3.contains("first-thought-anchor") && !req3.contains("second-thought-anchor"));
    assert!(req3.contains("circular thought was not retained") && req3.contains("without emitting a tool call") && req3.contains("short script or tool call"));
    assert!(!req3.contains("65536 tokens") && !req3.contains("131072"));

    let req4 = bodies[3].to_string();
    assert!(!req4.contains("circular-thought-three") && !req4.contains("131072"));
    assert_eq!(stop_reason(&events), "stop");

    for effort in ["high", "medium"] {
        let (url, bodies) = recording_endpoint(vec![
            cut_thought_reply("t1", 16_384),
            cut_thought_reply("t2", 32_768),
            cut_thought_reply("t3", 65_536),
            cut_thought_reply("t4", 65_536),
            cut_thought_reply("t5", 65_536),
        ])
        .await;
        let ws = high_thinker_workspace(&url, effort);
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "stalled-ladder", &ws.project, "solve").await;
        assert_eq!(limits_of(&parse_bodies(&bodies), "max_tokens"), vec![16_384, 32_768, 65_536, 65_536], "{effort}");
        assert_eq!(stop_reason(&events), "length", "{effort}");
    }
}

#[tokio::test]
async fn split_cut_ladder_thought_and_partial_call_step_16k_32k_64k_and_promote_after_two_cuts() {
    let partial_call = json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "c_cut", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"big.txt\",\"content\":\"half"}}]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 16_384}
    });
    let (url, bodies) = recording_endpoint(vec![
        cut_thought_reply("thinking...", 16_384),
        list_call_reply("c1"),
        partial_call.clone(),
        partial_call,
        list_call_reply("c2"),
        done_reply("done"),
    ])
    .await;
    let ws = high_thinker_workspace(&url, "high");
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, "split-ladder", &ws.project, "solve").await;
    // After 1 cut -> snaps back to 16_384; after >=2 cuts -> sticky base_raise=1 (32_768)!
    assert_eq!(limits_of(&parse_bodies(&bodies), "max_tokens"), vec![16_384, 32_768, 16_384, 32_768, 65_536, 32_768]);
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test]
async fn post_recovery_gc_keeps_cut_for_turn_t_plus_1_and_splices_cleanly_for_turn_t_plus_2() {
    let big_thought = "R".repeat(6_000);
    let (url, bodies) = recording_endpoint(vec![cut_thought_reply(&big_thought, 4_096), list_call_reply("c1"), done_reply("all done")]).await;
    let ws = thinker_workspace(&url, "chat_completions", json!({"provider":"test","model":"thinker","context_tokens":131_072,"max_tokens":4096,"reasoning_effort":"high"}));
    let (core, mut rx, sid) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &sid, &ws.project, "solve").await;
    assert_eq!(stop_reason(&events), "stop");
    let reqs = parse_bodies(&bodies);
    assert_eq!(reqs.len(), 3);
    assert!(reqs[1].to_string().contains(&big_thought) && reqs[1].to_string().contains("[reply cut:"));
    assert!(reqs[2].to_string().contains(&big_thought));
    let (p0, p2) = (reqs[0]["messages"].as_array().unwrap(), reqs[2]["messages"].as_array().unwrap());
    assert_eq!(&p2[..p0.len()], p0.as_slice());
    assert!(p2.iter().any(|m| m["role"] == "tool" && m["tool_call_id"] == "c1"));
    assert!(serde_json::to_string(&sessions::load_messages(&core, &sid).unwrap().unwrap()).unwrap().contains(&big_thought));

    let big_call_thought = "C".repeat(5_000);
    let cut_call = json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "reasoning_content": big_call_thought, "tool_calls": [{"id": "c_cut", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"big.txt\",\"content\":\"half"}}]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 4_096}
    });
    let (url2, bodies2) = recording_endpoint(vec![cut_call, list_call_reply("c2"), done_reply("all done")]).await;
    let ws2 = thinker_workspace(&url2, "chat_completions", json!({"provider":"test","model":"thinker","context_tokens":131_072,"max_tokens":4096,"reasoning_effort":"high","request_budget":2}));
    let (core2, mut rx2, sid2) = ws2.core_session();
    let ev2 = drive_turn(&core2, &mut rx2, &sid2, &ws2.project, "write file").await;
    assert_eq!(stop_reason(&ev2), "stop");
    let reqs2 = parse_bodies(&bodies2);
    assert_eq!(reqs2.len(), 3);
    let c1 = reqs2[1].to_string();
    assert!(c1.contains("Not run: your reply reached the output limit") && c1.contains(&big_call_thought));
    let c2 = reqs2[2].to_string();
    assert!(!c2.contains(&big_call_thought) && !c2.contains("Not run: your reply reached the output limit") && !c2.contains("c_cut"));
    assert!(c2.contains("[harness: request budget: 1 of 2 requests used (50%)"));
    let (pre0, pre2) = (reqs2[0]["messages"].as_array().unwrap(), reqs2[2]["messages"].as_array().unwrap());
    assert_eq!(&pre2[..pre0.len()], pre0.as_slice());
    assert!(!serde_json::to_string(&sessions::load_messages(&core2, &sid2).unwrap().unwrap()).unwrap().contains(&big_call_thought));
}
