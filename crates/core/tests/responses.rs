#![allow(clippy::disallowed_methods)]
mod common;

use std::sync::{Arc, Mutex};

use common::{
    chat_text, close, drive_turn, error_messages, recording_endpoint, serve_requests, sse_event,
    TempWorkspace,
};
use open_max_core::{config::ApprovalMode, sessions, types::AgentEvent};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn done(output: Value) -> String {
    sse_event(json!({
        "type": "response.completed",
        "response": {"status": "completed", "output": output, "usage": {"input_tokens": 120, "output_tokens": 15, "input_tokens_details": {"cached_tokens": 90}}}
    }))
}

fn message(text: &str) -> Value {
    json!({"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]})
}

fn call(name: &str, args: Value) -> Value {
    json!({"type":"function_call","status":"completed","call_id":"call-1","name":name,"arguments":args.to_string()})
}

fn configure(ws: &TempWorkspace, url: &str, model: &str, mode: Option<ApprovalMode>) {
    ws.write_settings(json!({"provider":"test","model":model,"context_tokens":32768}));
    ws.write_providers(json!({"providers":{"test":{"base_url":url,"wire_api":"responses"}}}));
    if let Some(m) = mode {
        ws.trust(m);
    }
}

async fn server(replies: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
    let (url, job) = serve_requests(
        replies.into_iter().map(|r| (200, "text/event-stream", r)).collect(),
        "",
        7,
        30,
    )
    .await;
    let parsed = tokio::spawn(async move {
        job.await
            .unwrap()
            .into_iter()
            .map(|r| {
                assert!(r.head.starts_with("POST /responses "));
                serde_json::from_slice(&r.body).unwrap()
            })
            .collect()
    });
    (url, parsed)
}

async fn serve_strict(replies: Vec<String>) -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let records = Arc::new(Mutex::new(Vec::<Value>::new()));
    let out = records.clone();
    let job = tokio::spawn(async move {
        for reply in replies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            loop {
                let mut buf = [0; 8192];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buf[..n]);
                if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..end]);
                    assert!(headers.starts_with("POST /responses "));
                    let len: usize = headers.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|s| s.trim().parse().unwrap())).unwrap();
                    if bytes.len() >= end + 4 + len {
                        out.lock().unwrap().push(serde_json::from_slice(&bytes[end + 4..end + 4 + len]).unwrap());
                        break;
                    }
                }
            }
            let req = out.lock().unwrap().last().unwrap().clone();
            let defined = |item: &Value| matches!(item.get("type").and_then(Value::as_str), None | Some("message" | "function_call" | "function_call_output" | "reasoning"));
            if !req["input"].as_array().unwrap().iter().all(defined) {
                let refusal = json!({"error":"Failed to deserialize the JSON body into the target type: data did not match any variant of untagged enum ModelInput"}).to_string();
                let head = format!("HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", refusal.len());
                socket.write_all((head + &refusal).as_bytes()).await.unwrap();
                continue;
            }
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len()).as_bytes()).await.unwrap();
            for chunk in reply.as_bytes().chunks(7) {
                if socket.write_all(chunk).await.is_err() { break; }
            }
        }
    });
    (url, records, job)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_round_and_resume_preserve_instructions_tools_reasoning_and_approvals() {
    for (streamed_items, terminal_output) in [(false, true), (true, false), (true, true)] {
        let ws = TempWorkspace::new("responses");
        let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque-test-state"});
        let first = done(json!([reasoning, call("write_file", json!({"path":"result.txt","content":"hello"}))]));
        let second = sse_event(json!({"type":"response.output_text.delta","delta":"Done ✓"})) + &done(json!([message("Done ✓")]));
        let mut replies = vec![first, second, done(json!([message("Resumed")]))];
        if streamed_items {
            replies = replies
                .into_iter()
                .map(|reply| {
                    reply
                        .split("\n\n")
                        .filter_map(|frame| {
                            let data = frame.lines().find_map(|l| l.strip_prefix("data: "))?;
                            let mut val: Value = serde_json::from_str(data).unwrap();
                            if val["type"] != "response.completed" {
                                return Some(sse_event(val));
                            }
                            let output = val["response"]["output"].take();
                            let items: String = output
                                .as_array()
                                .unwrap()
                                .iter()
                                .enumerate()
                                .filter(|(i, _)| !terminal_output || *i > 0)
                                .map(|(i, item)| sse_event(json!({"type":"response.output_item.done","output_index":i,"item":item})))
                                .collect();
                            if terminal_output {
                                val["response"]["output"] = output;
                            } else {
                                val["response"].as_object_mut().unwrap().remove("output");
                            }
                            Some(items + &sse_event(val))
                        })
                        .collect()
                })
                .collect();
        }
        let (url, job) = server(replies).await;
        configure(&ws, &url, "test-model", Some(ApprovalMode::Ask));
        let (core, mut rx, session) = ws.core_session();
        let events = drive_turn(&core, &mut rx, &session, &ws.project, "write result").await;
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ApprovalRequest { .. })));
        let visible: String = events.iter().filter_map(|e| match e { AgentEvent::Token { text } => Some(text.as_str()), _ => None }).collect();
        assert_eq!(visible, "Done ✓");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Usage { prompt_tokens: 120, completion_tokens: 15, cached_tokens: Some(90) })));
        assert_eq!(std::fs::read_to_string(ws.project.join("result.txt")).unwrap(), "hello");
        close(&core, &session).await;
        drop(core);

        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, &session, &ws.project, "continue").await;
        assert!(error_messages(&events).is_empty(), "{events:?}");
        let requests = job.await.unwrap();
        assert_eq!(requests.len(), 3);
        for req in &requests {
            assert_eq!((&req["store"], &req["stream"], &req["input"][0]["role"]), (&json!(false), &json!(true), &json!("developer")));
            assert_eq!((&req["input"][0], &req["input"][1]), (&requests[0]["input"][0], &requests[0]["input"][1]));
            assert!(req.get("previous_response_id").is_none());
        }
        assert_eq!(requests[0]["input"][1]["tools"].as_array().unwrap().len(), open_max_core::tools::TOOL_NAMES.len());
        for req in &requests[1..] {
            let items = req["input"].as_array().unwrap();
            assert!(items.contains(&reasoning));
            assert!(items.iter().any(|i| i["type"] == "function_call_output" && i["call_id"] == "call-1"));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_without_the_tools_item_runs_the_tool_round() {
    let ws = TempWorkspace::new("responses-strict");
    let (url, requests, job) = serve_strict(vec![done(json!([call("list_dir", json!({"path":"."}))])), done(json!([message("listed")]))]).await;
    configure(&ws, &url, "grok-4.7", Some(ApprovalMode::Ask));
    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "list").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { ok: true, .. })));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Token { text } if text == "listed")));
    job.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for req in requests.iter() {
        let tools = req["tools"].as_array().unwrap();
        assert_eq!(tools.len(), open_max_core::tools::TOOL_NAMES.len());
        assert!(tools.iter().all(|t| t["type"] == "function" && t["name"].is_string()));
        assert_eq!(req["tools"], requests[0]["tools"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_conversation_sends_one_prompt_cache_key_on_every_request() {
    let ws = TempWorkspace::new("responses-cache-key");
    let replies = vec![
        done(json!([call("list_dir", json!({"path":"."}))])),
        done(json!([message("listed")])),
        done(json!([message("other")])),
        done(json!([message("noted")])),
        done(json!([message("summary")])),
        done(json!([message("resumed")])),
        done(json!([message("branched")])),
        done(json!([message("rewound")])),
    ];
    let (url, job) = server(replies).await;
    configure(&ws, &url, "test-model", Some(ApprovalMode::Ask));
    let (core, mut rx, first) = ws.core_session();
    let other = sessions::create(&core, ws.project.display().to_string()).unwrap().id;
    drive_turn(&core, &mut rx, &first, &ws.project, "list").await;
    drive_turn(&core, &mut rx, &other, &ws.project, "other").await;
    drive_turn(&core, &mut rx, &first, &ws.project, &"note ".repeat(17_000)).await;
    open_max_core::agent::compact_session(&core, &first, &ws.project).unwrap();
    loop {
        let env = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv()).await.unwrap().unwrap();
        match env.event {
            AgentEvent::Compacted { compacted_messages, .. } => break assert!(compacted_messages > 0),
            AgentEvent::Error { message } => panic!("/compact failed: {message}"),
            _ => {}
        }
    }
    close(&core, &first).await;
    drop(core);

    let (core, mut rx) = ws.core();
    drive_turn(&core, &mut rx, &first, &ws.project, "resume").await;
    let branch = sessions::fork(&core, &first, sessions::ForkAt::End).unwrap().id;
    close(&core, &first).await;
    drive_turn(&core, &mut rx, &branch, &ws.project, "branch").await;
    let rewound = sessions::fork(&core, &branch, sessions::ForkAt::Turn(1)).unwrap().id;
    close(&core, &branch).await;
    drive_turn(&core, &mut rx, &rewound, &ws.project, "rewind").await;

    let requests = job.await.unwrap();
    assert_eq!(requests[4]["input"][0], requests[0]["input"][0]);
    let keys: Vec<&str> = requests.iter().map(|r| r["prompt_cache_key"].as_str().unwrap()).collect();
    assert_eq!(keys.len(), 8);
    for (i, key) in keys.iter().enumerate().filter(|&(i, _)| i != 2) {
        assert_eq!(*key, keys[0], "request {i}");
    }
    assert_ne!(keys[2], keys[0]);
    for id in [&first, &other, &branch, &rewound] {
        let hex = id.replace('-', "");
        assert!(keys.iter().all(|k| !id.contains(k) && !hex.contains(k)));
    }
    assert!(keys.iter().all(|k| k.len() == 16 && k.bytes().all(|b| b.is_ascii_hexdigit())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untrusted_project_never_reaches_responses() {
    let ws = TempWorkspace::new("responses-untrusted");
    let (url, job) = server(vec![done(json!([message("unreachable")]))]).await;
    configure(&ws, &url, "test-model", None);
    let (core, _) = ws.core();
    let err = open_max_core::agent::start_turn(core, "untrusted".into(), ws.project.clone(), "go".into()).unwrap_err();
    assert!(err.contains("not trusted"));
    job.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_and_deny_rules_still_gate_responses_calls() {
    for mode in [ApprovalMode::Readonly, ApprovalMode::Auto] {
        let ws = TempWorkspace::new("responses-gate");
        if mode == ApprovalMode::Auto {
            ws.write_project(".openmax/permissions.toml", "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\n");
        }
        let (url, job) = server(vec![done(json!([call("write_file", json!({"path":"forbidden","content":"bad"}))])), done(json!([message("blocked")]))]).await;
        configure(&ws, &url, "test-model", Some(mode));
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "blocked", &ws.project, "write").await;
        assert!(!ws.project.join("forbidden").exists());
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { ok: false, .. })));
        job.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_incomplete_and_interrupted_streams_never_run_partial_calls() {
    for (ending, sends) in [
        (sse_event(json!({"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"limit"}}})), 1),
        (sse_event(json!({"type":"response.incomplete","response":{"status":"incomplete"}})), 1),
        (String::new(), 3),
    ] {
        let ws = TempWorkspace::new("responses-cut");
        let payload = sse_event(json!({"type":"response.output_text.delta","delta":"Working"}))
            + &sse_event(json!({"type":"response.output_item.done","output_index":0,"item":call("write_file", json!({"path":"forbidden","content":"bad"}))}))
            + &ending;
        let (url, job) = server(vec![payload; sends]).await;
        configure(&ws, &url, "test-model", Some(ApprovalMode::Auto));
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "cut", &ws.project, "write").await;
        assert!(!ws.project.join("forbidden").exists());
        assert!(!error_messages(&events).is_empty());
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::ToolStart { .. })));
        if ending.is_empty() {
            assert!(error_messages(&events).iter().any(|m| m.contains("the reply above is incomplete")));
        }
        let reqs = job.await.unwrap();
        assert_eq!(reqs.len(), sends);
        assert!(reqs.iter().all(|r| r == &reqs[0]));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_switch_withholds_opaque_responses_reasoning() {
    let ws = TempWorkspace::new("responses-switch");
    let (url, job) = server(vec![done(json!([{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"private-state"}, message("first")]))]).await;
    configure(&ws, &url, "test-model", Some(ApprovalMode::Auto));
    let (core, mut rx) = ws.core();
    drive_turn(&core, &mut rx, "switch", &ws.project, "first").await;
    let (other, requests) = recording_endpoint(vec![chat_text("second")]).await;
    {
        let mut s = core.settings.lock().unwrap();
        s.provider = None;
        s.base_url = other;
    }
    drive_turn(&core, &mut rx, "switch", &ws.project, "second").await;
    job.await.unwrap();
    let body = &requests.lock().unwrap()[0];
    assert!(!body.contains("private-state") && !body.contains("prompt_cache_key"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_and_invalid_completed_calls_fail_without_execution_or_retry() {
    let mut unfinished = call("write_file", json!({"path":"forbidden","content":"bad"}));
    unfinished["status"] = json!("incomplete");
    let mut foreign = call("write_file", json!({"path":"forbidden","content":"bad"}));
    foreign["namespace"] = json!("unknown");
    let cases = [
        (sse_event(json!({"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"App limit"}}})), "https://chatgpt.com/settings/usage"),
        (done(json!([unfinished])), "unfinished output"),
        (done(json!([foreign])), "unknown tool namespace"),
        (done(json!([call("list_dir", json!({"path":"."})), call("list_dir", json!({"path":"."}))])), "duplicate call"),
        (sse_event(json!({"type":"response.output_item.done","output_index":1,"item":call("write_file", json!({"path":"forbidden","content":"bad"}))})) + &done(json!([])), "missing output"),
        (format!("{0}{0}{1}", sse_event(json!({"type":"response.output_item.done","output_index":0,"item":call("write_file", json!({"path":"forbidden","content":"bad"}))})), done(json!([]))), "duplicate output"),
    ];
    for (payload, expected) in cases {
        let ws = TempWorkspace::new("responses-invalid");
        let (url, job) = server(vec![payload]).await;
        configure(&ws, &url, "test-model", Some(ApprovalMode::Auto));
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "invalid", &ws.project, "go").await;
        assert!(error_messages(&events).iter().any(|m| m.contains(expected)), "{events:?}");
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::ToolStart { .. })));
        assert_eq!(job.await.unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_stream_failures_retry_frozen_requests_without_running_abandoned_calls() {
    for ending in [
        sse_event(json!({"type":"error","code":"server_error","message":"temporarily busy"})),
        sse_event(json!({"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_unavailable","message":"try again"}}})),
        sse_event(json!({"type":"error","code":"subscription_sharing_user_unavailable","message":"try again"})),
        String::new(),
    ] {
        let ws = TempWorkspace::new("responses-retry");
        let abandoned = sse_event(json!({"type":"response.output_item.done","output_index":0,"item":call("write_file", json!({"path":"forbidden","content":"bad"}))}));
        let (url, job) = server(vec![abandoned + &ending, done(json!([message("Recovered")]))]).await;
        configure(&ws, &url, "test-model", Some(ApprovalMode::Auto));
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "retry", &ws.project, "go").await;
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Retry { attempt: 2, .. })));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Token { text } if text == "Recovered")));
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::ToolStart { .. } | AgentEvent::Error { .. })));
        assert!(!ws.project.join("forbidden").exists());
        let reqs = job.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0], reqs[1]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_failure_after_visible_text_is_asked_for_again_without_running_its_calls() {
    let ws = TempWorkspace::new("responses-visible");
    let payload = sse_event(json!({"type":"response.output_text.delta","delta":"Working"}))
        + &sse_event(json!({"type":"response.output_item.done","output_index":0,"item":call("write_file", json!({"path":"forbidden","content":"bad"}))}))
        + &sse_event(json!({"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_unavailable","message":"try again"}}}));
    let (url, job) = server(vec![payload, done(json!([message("Done")]))]).await;
    configure(&ws, &url, "test-model", Some(ApprovalMode::Auto));
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, "visible", &ws.project, "go").await;
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Token { text } if text == "Working")));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Retry { reason, .. } if reason.starts_with("the reply failed partway (") && reason.contains("try again"))));
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. } | AgentEvent::ToolStart { .. })));
    assert!(!ws.project.join("forbidden").exists());
    assert_eq!(job.await.unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changing_responses_endpoints_withholds_opaque_reasoning_but_keeps_text() {
    let ws = TempWorkspace::new("responses-change");
    let (first, first_job) = server(vec![done(json!([{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"private-state"}, message("Previous answer")]))]).await;
    let (second, second_job) = server(vec![done(json!([message("Next answer")]))]).await;
    ws.write_settings(json!({"provider":"test","model":"test-model","context_tokens":32768}));
    ws.write_providers(json!({"providers":{"test":{"base_url":first,"wire_api":"responses"},"other":{"base_url":second,"wire_api":"responses"}}}));
    ws.trust(ApprovalMode::Auto);
    let (core, mut rx) = ws.core();
    drive_turn(&core, &mut rx, "switch", &ws.project, "first").await;
    core.settings.lock().unwrap().provider = Some("other".into());
    let events = drive_turn(&core, &mut rx, "switch", &ws.project, "second").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    first_job.await.unwrap();
    let reqs = second_job.await.unwrap();
    assert_eq!(reqs.len(), 1);
    let input = reqs[0]["input"].as_array().unwrap();
    assert!(input.iter().any(|i| i["role"] == "assistant" && i["content"] == "Previous answer"));
    assert!(!reqs[0].to_string().contains("private-state") && !input.iter().any(|i| i["type"] == "reasoning"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_max_output_tokens_executes_completed_calls_and_drops_incomplete_trailing_call() {
    let ws = TempWorkspace::new("responses-cut-calls");
    let reasoning = json!({"type":"reasoning","id":"rs_1","status":"completed","summary":[],"encrypted_content":"opaque-cut"});
    let done_1 = json!({"type":"function_call","status":"completed","call_id":"c1","name":"write_file","arguments":json!({"path":"first.txt","content":"one"}).to_string()});
    let done_2 = json!({"type":"function_call","call_id":"c2","name":"write_file","arguments":json!({"path":"second.txt","content":"two"}).to_string()});
    let cut_3 = json!({"type":"function_call","status":"incomplete","call_id":"c3","name":"write_file","arguments":"{\"path\":\"third.txt\",\"content\":\"trunc"});
    let first = sse_event(json!({
        "type": "response.incomplete",
        "response": {"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": [reasoning, done_1, done_2, cut_3], "usage": {"input_tokens": 120, "output_tokens": 4096}}
    }));
    let (url, job) = server(vec![first, done(json!([message("finished after cut")]))]).await;
    configure(&ws, &url, "test-model", Some(ApprovalMode::Auto));
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, "cut-calls", &ws.project, "write files").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));
    assert_eq!(std::fs::read_to_string(ws.project.join("first.txt")).unwrap(), "one");
    assert_eq!(std::fs::read_to_string(ws.project.join("second.txt")).unwrap(), "two");
    assert!(!ws.project.join("third.txt").exists());
    let reqs = job.await.unwrap();
    assert_eq!(reqs.len(), 2);
    let second_input = reqs[1]["input"].as_array().unwrap();
    assert!(second_input.contains(&reasoning));
    assert!(second_input.iter().any(|i| i["type"] == "function_call_output" && i["call_id"] == "c1"));
    assert!(second_input.iter().any(|i| i["type"] == "function_call_output" && i["call_id"] == "c2"));
    assert!(!reqs[1].to_string().contains("\"c3\""));
}
