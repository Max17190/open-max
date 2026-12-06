#![allow(clippy::disallowed_methods)]
mod common;

use std::path::Path;
use std::sync::Arc;

use common::{
    bad_request_reply, chat_sse, chat_sse_answer, chat_sse_tool_delta, chat_text, close,
    drive_turn, error_messages, length_refusal_reply, recording_endpoint, recording_http_script,
    stop_reason, tool_call_msg, tool_exchange, tool_outcomes, TempWorkspace, WireReply,
};
use open_max_core::client::ChatClient;
use open_max_core::config::ApprovalMode;
use open_max_core::sessions;
use open_max_core::types::{AgentEvent, ChatMessage};
use serde_json::{json, Value};

const WINDOW: usize = 262_144;
const RESERVE: usize = 4096;
const THOUGHT: &str = "synthetic reasoning";
const FACT: &str = "The middle result verified the receipt code cedar-86.";
const TASK: &str = "Verify the results.";
const STEER: &str = "Report the verified receipt code.";

struct WireTurn {
    requests: Vec<Value>,
    bodies: Vec<String>,
    events: Vec<AgentEvent>,
    saved: Vec<ChatMessage>,
    archived: Vec<ChatMessage>,
    usage: Vec<sessions::TokenUsage>,
}

impl WireTurn {
    fn limits(&self) -> Vec<usize> {
        self.requests.iter().map(|r| r["max_tokens"].as_u64().unwrap() as usize).collect()
    }
    fn stop(&self) -> &str {
        stop_reason(&self.events)
    }
    fn outcomes(&self) -> Vec<(&str, bool, &str)> {
        tool_outcomes(&self.events)
    }
    fn diagnostic(&self) -> bool {
        self.events.iter().any(|e| matches!(e, AgentEvent::Error { .. } | AgentEvent::CompactionSkipped { .. }))
    }
    fn notes(&self) -> Vec<&str> {
        self.saved
            .iter()
            .filter_map(|m| m.content.as_deref())
            .filter(|s| s.starts_with("[reply cut:") || s.starts_with("[context note:"))
            .collect()
    }
    fn compacted(&self) -> Vec<(usize, usize, usize)> {
        self.events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Compacted { tokens_before, tokens_after, compacted_messages } => {
                    Some((*tokens_before, *tokens_after, *compacted_messages))
                }
                _ => None,
            })
            .collect()
    }
}

struct WireSpec<'a> {
    wire: &'a str,
    prompt: &'a str,
    max_rounds: usize,
    extra_settings: Value,
    seed: Vec<ChatMessage>,
    resume: bool,
    cap: Option<usize>,
    parts: bool,
    check_untouched: bool,
}

impl Default for WireSpec<'_> {
    fn default() -> Self {
        Self {
            wire: "chat_completions",
            prompt: STEER,
            max_rounds: 8,
            extra_settings: json!({}),
            seed: Vec::new(),
            resume: false,
            cap: None,
            parts: false,
            check_untouched: false,
        }
    }
}

async fn run_wire(replies: Vec<WireReply>, spec: WireSpec<'_>, setup: impl FnOnce(&Path)) -> WireTurn {
    let (url, requests) = recording_http_script(replies).await;
    let ws = TempWorkspace::new("wire");
    let mut settings = json!({
        "provider": "fixture",
        "model": "fixture",
        "context_tokens": WINDOW,
        "max_tokens": RESERVE,
        "max_agent_iterations": spec.max_rounds,
    });
    settings.as_object_mut().unwrap().extend(spec.extra_settings.as_object().unwrap().clone());
    ws.configure_provider(&url, spec.wire, settings);
    ws.write_project("evidence.txt", FACT);
    if spec.parts {
        for part in 0..5 {
            let lines: String = (0..55).map(|i| format!("{part}{i:03} {}\n", "b".repeat(66))).collect();
            ws.write_project(&format!("part-{part}.txt"), lines);
        }
    }
    setup(&ws.project);

    let (core, mut rx, id) = ws.core_session();
    core.settings.lock().unwrap().max_agent_tokens = spec.cap;
    if !spec.seed.is_empty() {
        assert!(sessions::save_messages(&core, &id, &spec.seed, &mut 0, true));
    }
    let events = drive_turn(&core, &mut rx, &id, &ws.project, spec.prompt).await;
    if spec.check_untouched {
        assert!(!ws.project.join("ghost.txt").exists());
        assert_eq!(std::fs::read_to_string(ws.project.join("evidence.txt")).unwrap(), FACT);
    }
    close(&core, &id).await;
    drop(core);

    let (core, mut rx) = ws.core();
    if spec.resume {
        let r1 = drive_turn(&core, &mut rx, &id, &ws.project, "Review the result.").await;
        assert_eq!(stop_reason(&r1), "stop");
        core.settings.lock().unwrap().model = "another".into();
        let r2 = drive_turn(&core, &mut rx, &id, &ws.project, "Review it on another route.").await;
        assert_eq!(stop_reason(&r2), "stop");
    }
    let saved = sessions::load_messages(&core, &id).unwrap().unwrap();
    let bodies = requests.lock().unwrap().clone();
    let archived = std::fs::read_to_string(sessions::archive_display(&core, &id))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    WireTurn {
        requests: bodies.iter().map(|b| serde_json::from_str(b).unwrap()).collect(),
        bodies,
        events,
        saved,
        archived,
        usage: sessions::load_usage(&core, &id),
    }
}

fn read_exchange(id: &str, result: String) -> [ChatMessage; 2] {
    tool_exchange(id, "read_file", r#"{"path":"evidence.txt"}"#, result)
}

fn thought_cut(limit: usize) -> WireReply {
    chat_sse(
        &[json!({"reasoning_content": THOUGHT})],
        "length",
        json!({"prompt_tokens":100,"completion_tokens":limit,"total_tokens":100+limit,"completion_tokens_details":{"reasoning_tokens":limit}}),
    )
}

fn seed_history(tokens: usize) -> Vec<ChatMessage> {
    let mut seed = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    for i in 0..16 {
        seed.push(ChatMessage::user(format!("Inspect page {i}.")));
        let value = if i == 4 { FACT } else { "Checked the page." };
        seed.extend(read_exchange(&format!("read-{i}"), value.to_owned() + &"x".repeat((tokens - 4500) * 4 / 16)));
        seed.push(ChatMessage::assistant(Some("Page checked.".into()), None));
    }
    seed
}

#[tokio::test]
async fn measured_reasoning_keeps_a_complete_answer_complete() {
    let mut failures = Vec::new();
    for (mut usage, reasoning, expected, requests, billed) in [
        (json!({"completion_tokens_details":{"reasoning_tokens":0}}), false, Some(0), 1, 3000),
        (json!({}), false, None, 2, 3000),
        (json!({"reasoning_tokens":0}), false, Some(0), 1, 3000),
        (json!({"reasoning_tokens":2000}), true, Some(2000), 1, 3000),
        (json!({"reasoning_tokens":2000}), true, Some(2000), 1, 5000),
        (json!({"reasoning_tokens":50,"completion_tokens_details":{"reasoning_tokens":2000}}), true, Some(2000), 1, 5000),
    ] {
        usage["prompt_tokens"] = json!(100);
        usage["completion_tokens"] = json!(3000);
        usage["total_tokens"] = json!(100 + billed);
        let mut deltas = Vec::new();
        if reasoning {
            deltas.push(json!({"reasoning_content": THOUGHT}));
        }
        deltas.push(json!({"content": "The report is complete."}));
        let reply = chat_sse(&deltas, "stop", usage.clone());
        let turn = run_wire(vec![reply.clone(), chat_sse_answer("Unneeded continuation.")], WireSpec::default(), |_| {}).await;
        let (url, _) = recording_http_script(vec![reply]).await;
        let client = ChatClient::new(url, None, "fixture".into(), None, RESERVE);
        let result = client.stream_chat(&[ChatMessage::user(TASK)], RESERVE, "[]", Arc::default(), |_| {}).await.unwrap();
        let counts = result.usage.unwrap();
        assert_eq!(turn.stop(), "stop");
        assert!(turn.outcomes().is_empty());
        assert_eq!(turn.usage[0].completion_tokens, billed);
        assert_eq!(counts.output_tokens, billed);
        let actual = (turn.limits(), turn.notes().len(), counts.reasoning_tokens);
        if actual != (vec![RESERVE; requests], requests - 1, expected) {
            failures.push((usage, actual));
        }
        assert!(turn.saved.iter().any(|m| m.content.as_deref() == Some("The report is complete.")));
    }
    assert!(failures.is_empty(), "usage, asks, cut notes, measured reasoning: {failures:?}");
}

mod compaction_notes_failure {
    use super::*;

    fn asks(turn: &WireTurn) -> Vec<usize> {
        turn.requests
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r["messages"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()["content"]
                    .as_str()
                    .is_some_and(|c| c.starts_with("[context note: everything above"))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn read_call(id: &str, path: &str) -> WireReply {
        chat_sse(
            &[chat_sse_tool_delta(0, id, "read_file", &json!({"path": path}).to_string())],
            "tool_calls",
            Value::Null,
        )
    }

    fn reply_on(wire: &str, path: Option<&str>) -> WireReply {
        let arguments = path.map(|p| json!({ "path": p, "content": "b".repeat(4_500) }));
        match wire {
            "responses" => {
                let item = match &arguments {
                    Some(args) => json!({"type":"function_call","status":"completed","call_id":"write-new","name":"write_file","arguments":args.to_string()}),
                    None => json!({"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"The primary reply."}]}),
                };
                let event = json!({"type":"response.completed","response":{"status":"completed","output":[item]}});
                (200, "text/event-stream", format!("data: {event}\n\n"))
            }
            "anthropic" => {
                let (block, stop) = match arguments {
                    Some(input) => (json!({"type":"tool_use","id":"write-new","name":"write_file","input":input}), "tool_use"),
                    None => (json!({"type":"text","text":"The primary reply."}), "end_turn"),
                };
                (200, "application/json", json!({"type":"message","role":"assistant","stop_reason":stop,"content":[block]}).to_string())
            }
            _ => match arguments {
                Some(args) => chat_sse(&[chat_sse_tool_delta(0, "write-new", "write_file", &args.to_string())], "tool_calls", Value::Null),
                None => chat_sse_answer("The primary reply."),
            },
        }
    }

    const MARKS: [&str; 2] = [r#""cache_control":{"type":"ephemeral"},"#, r#","cache_control":{"type":"ephemeral"}"#];

    fn conversation(wire: &str, body: &str) -> Vec<String> {
        type Fields = std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>;
        let body = MARKS.iter().fold(body.to_string(), |b, m| b.replace(m, ""));
        let fields: Fields = serde_json::from_str(&body).unwrap();
        let items: Vec<Box<serde_json::value::RawValue>> =
            serde_json::from_str(fields[if wire == "responses" { "input" } else { "messages" }].get()).unwrap();
        if wire != "anthropic" {
            return items.iter().map(|i| i.get().to_string()).collect();
        }
        let mut blocks = Vec::new();
        for item in items {
            let msg: Fields = serde_json::from_str(item.get()).unwrap();
            let content: Vec<Box<serde_json::value::RawValue>> = serde_json::from_str(msg["content"].get()).unwrap();
            blocks.extend(content.iter().map(|b| format!("{}:{}", msg["role"].get(), b.get())));
        }
        blocks
    }

    #[tokio::test]
    async fn notes_failure_preserves_history_when_the_window_does_not_force_a_cut() {
        let summary = chat_sse(&[json!({"content": FACT})], "stop", json!({"prompt_tokens":200_000,"completion_tokens":16}));
        let refusal = length_refusal_reply(WINDOW, 260_000, RESERVE);
        for (tokens, mut notes, expected_skip, expected_output) in [
            (215_000, vec![summary], None, vec![16]),
            (260_000, vec![refusal.clone()], Some("the notes request failed: backend returned 400"), vec![]),
            (215_000, vec![refusal], Some("the notes request failed: backend returned 400"), vec![]),
            (215_000, vec![thought_cut(RESERVE), thought_cut(2 * RESERVE)], Some("the notes reply had no text (finish_reason length)"), vec![4096, 8192]),
        ] {
            let notes_count = notes.len();
            notes.push(chat_sse_answer("The primary reply."));
            let turn = run_wire(notes, WireSpec { seed: seed_history(tokens), parts: true, ..Default::default() }, |_| {}).await;
            assert_eq!(turn.stop(), "stop");
            assert!(!turn.events.iter().any(|e| matches!(e, AgentEvent::ToolStart { .. })));
            assert_eq!(turn.requests.len(), notes_count + 1);
            assert_eq!(turn.requests[0]["tool_choice"], "auto");
            assert_eq!(turn.requests.last().unwrap()["tool_choice"], "auto");
            assert!(turn.requests[0].to_string().contains(FACT));
            let body = turn.requests.last().unwrap().to_string();
            assert!(body.contains(TASK) && body.contains(STEER) && body.contains("read-15"));
            let saved_fact = turn.saved.iter().any(|m| m.content.as_deref().is_some_and(|s| s.contains(FACT)));
            let archived_fact = turn.archived.iter().any(|m| m.content.as_deref().is_some_and(|s| s.contains(FACT)));
            let skipped: Vec<_> = turn
                .events
                .iter()
                .filter_map(|e| match e {
                    AgentEvent::CompactionSkipped { reason } => Some(reason.as_str()),
                    AgentEvent::Error { message } => panic!("unexpected turn error: {message}"),
                    _ => None,
                })
                .collect();
            assert_eq!(skipped.len(), usize::from(expected_skip.is_some()));
            if let Some(reason) = expected_skip {
                assert!(skipped[0].starts_with(reason), "{skipped:?}");
            }
            assert_eq!(turn.usage.iter().map(|u| u.completion_tokens).collect::<Vec<_>>(), expected_output);
            assert_eq!(archived_fact, expected_skip.is_none() || tokens == 260_000);
            assert_eq!(turn.compacted().len(), usize::from(archived_fact));
            assert_eq!(saved_fact, tokens < 260_000);
            assert_eq!(body.contains(FACT), saved_fact);
            assert_eq!(turn.limits(), if notes_count == 2 { vec![RESERVE, 2 * RESERVE, RESERVE] } else { vec![RESERVE; 2] });
        }
    }

    #[tokio::test]
    async fn a_failed_notes_request_is_asked_again_after_a_quarter_of_the_trigger() {
        let mut replies = vec![bad_request_reply("the notes request is refused once")];
        replies.extend((0..5).map(|p| read_call(&format!("part-{p}"), &format!("part-{p}.txt"))));
        replies.extend([chat_sse_answer("State: halfway."), chat_sse_answer("The primary reply.")]);
        let turn = run_wire(
            replies,
            WireSpec { extra_settings: json!({"compaction_tokens": 20_000}), seed: seed_history(25_000), parts: true, ..Default::default() },
            |_| {},
        )
        .await;
        assert_eq!(turn.stop(), "stop", "{:?}", turn.events);
        assert_eq!(asks(&turn), [0, 6]);
        assert_eq!(turn.requests.len(), 8);
        assert_eq!(turn.events.iter().filter(|e| matches!(e, AgentEvent::CompactionSkipped { .. })).count(), 1);
        let last = turn.requests.last().unwrap().to_string();
        assert!(last.contains("Summary: State: halfway.") && last.contains(TASK));
        assert!(turn.archived.iter().any(|m| m.content.as_deref().is_some_and(|c| c.contains(FACT))));
        assert_eq!(turn.compacted().len(), 1);
    }

    #[tokio::test]
    async fn a_notes_reply_that_makes_a_call_is_asked_once_more_and_reported() {
        let preamble = || {
            chat_sse(
                &[json!({"content": "Let me re-read the file first."}), chat_sse_tool_delta(0, "notes-call", "read_file", r#"{"path":"evidence.txt"}"#)],
                "tool_calls",
                Value::Null,
            )
        };
        for (second, notes) in [(chat_sse_answer("State: halfway."), true), (preamble(), false)] {
            let turn = run_wire(
                vec![preamble(), second, chat_sse_answer("The primary reply.")],
                WireSpec { seed: seed_history(215_000), parts: true, ..Default::default() },
                |_| {},
            )
            .await;
            assert_eq!(turn.stop(), "stop", "{:?}", turn.events);
            assert!(!turn.events.iter().any(|e| matches!(e, AgentEvent::ToolStart { .. })));
            assert_eq!(asks(&turn), [0, 1]);
            assert_eq!(turn.requests.len(), 3);
            let (asked, again) = (turn.requests[0]["messages"].as_array().unwrap(), turn.requests[1]["messages"].as_array().unwrap());
            let last = asked.len() - 1;
            assert_eq!(asked[..last], again[..last]);
            assert!(again[last]["content"].as_str().unwrap().ends_with("Reply with the notes alone, in plain text.]"));
            let body = turn.requests[2].to_string();
            assert_eq!(body.contains("Summary: State: halfway."), notes);
            assert!(!body.contains("re-read") && body.contains(TASK) && body.contains(STEER));
            let reasons: Vec<&str> = turn
                .events
                .iter()
                .filter_map(|e| match e {
                    AgentEvent::CompactionSkipped { reason } => Some(reason.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(reasons, if notes { vec![] } else { vec!["the notes reply made a call (finish_reason tool_calls)"] });
            let cuts = turn.compacted();
            assert!(matches!(cuts[..], [(before, after, dropped)] if before > 200_000 && after < 30_000 && dropped > 0), "{cuts:?}");
        }
    }

    #[tokio::test]
    async fn the_notes_request_is_the_next_request_plus_the_ask_on_every_wire() {
        for wire in ["chat_completions", "responses", "anthropic"] {
            let replies = vec![reply_on(wire, Some("part-0.txt")), bad_request_reply("the notes request is refused"), reply_on(wire, None)];
            let turn = run_wire(
                replies,
                WireSpec { wire, extra_settings: json!({"compaction_tokens": 20_000}), seed: seed_history(22_000), parts: true, ..Default::default() },
                |_| {},
            )
            .await;
            assert_eq!(turn.stop(), "stop", "{wire}: {:?}", turn.events);
            let sent: Vec<Vec<String>> = turn.bodies.iter().map(|b| conversation(wire, b)).collect();
            let [before, notes, next] = &sent[..] else { panic!("{wire}: {} requests, not three", sent.len()) };
            let (ask, asked) = notes.split_last().unwrap();
            assert!(ask.contains("[context note: everything above"), "{wire}: request 2 is not the notes request");
            let differ = |a: &[String], b: &[String]| (a.iter().zip(b).position(|(a, b)| a != b), a.len(), b.len());
            assert!(asked == &next[..], "{wire}: {:?}", differ(asked, next));
            assert!(notes.starts_with(before), "{wire}: {:?}", differ(notes, before));
            assert!(next.len() > before.len() + 1, "{wire}");
        }
    }
}

mod compaction_retention {
    use super::*;

    fn configure(ws: &TempWorkspace, url: &str, context_tokens: usize) {
        ws.write_settings(json!({
            "base_url": url,
            "model": "fixture",
            "context_tokens": context_tokens,
            "max_tokens": 512,
            "compaction_tokens": 20_000,
        }));
        ws.trust(ApprovalMode::Auto);
    }

    #[tokio::test]
    async fn fresh_tool_batch_survives_a_soft_compaction_trigger() {
        fresh_tool_batch_survives(12, 65_536, false).await;
    }

    #[tokio::test]
    async fn fresh_tool_batch_survives_a_hard_context_limit() {
        fresh_tool_batch_survives(16, 21_504, true).await;
    }

    #[tokio::test]
    async fn an_existing_digest_survives_when_only_a_protected_exchange_remains() {
        const CONTEXT: usize = 21_504;
        const PRIOR: &str = "[context note: 4 earlier messages were compacted. Summary: Keep the previous finding.]";
        let ws = TempWorkspace::new("compaction-digest");
        let reply = chat_text("Reviewed.");
        let (url, requests) = recording_endpoint(vec![reply.clone(), reply]).await;
        configure(&ws, &url, CONTEXT);
        let (core, mut rx, id) = ws.core_session();
        let calls = (0..6).map(|i| tool_call_msg(&format!("saved-{i}"), "read_file", r#"{"path":"saved.txt"}"#)).collect();
        let mut saved = vec![
            ChatMessage::system("rules"),
            ChatMessage::user("Read the sources."),
            ChatMessage::user(PRIOR),
            ChatMessage::assistant(None, Some(calls)),
        ];
        saved.extend((0..6).map(|i| ChatMessage::tool(format!("saved-{i}"), "x".repeat(16_000))));
        assert!(sessions::save_messages(&core, &id, &saved, &mut 0, true));

        let events = drive_turn(&core, &mut rx, &id, &ws.project, "Review the saved results.").await;
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Budget { used_tokens, .. } if *used_tokens > CONTEXT - 512 - 1024)));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request: Value = serde_json::from_str(&requests[0]).unwrap();
        let messages = request["messages"].as_array().unwrap();
        let notes: Vec<_> = messages.iter().filter_map(|m| m["content"].as_str()).filter(|c| c.starts_with("[context note:")).collect();
        assert_eq!(notes, [PRIOR]);
        assert_eq!(messages.iter().filter(|m| m["role"] == "tool").count(), 6);
    }

    async fn fresh_tool_batch_survives(call_count: usize, context_tokens: usize, exceeds_window: bool) {
        const BATCH_TASK: &str = "Read the files and report their end markers.";
        const REFUSAL: &str = "prompt exceeds the context window";
        let ws = TempWorkspace::new("compaction-batch");
        let calls: Vec<_> = (0..call_count)
            .map(|i| {
                let path = format!("part-{i}.txt");
                let body = "source text to inspect while checking files on disk.\n".repeat(130) + &format!("END_MARKER_{i}\n");
                ws.write_project(&path, body);
                json!({"id": format!("call-{i}"), "type": "function", "function": {"name": "read_file", "arguments": json!({"path": path}).to_string()}})
            })
            .collect();
        let answer = chat_text("Results recorded.");
        let reply = if exceeds_window { json!({"error": {"code": 400, "message": REFUSAL}}) } else { answer.clone() };
        let (url, requests) = recording_endpoint(vec![
            json!({"choices": [{"message": {"role": "assistant", "tool_calls": calls}, "finish_reason": "tool_calls"}]}),
            reply,
            answer,
        ])
        .await;
        configure(&ws, &url, context_tokens);

        let (core, mut rx, id) = ws.core_session();
        let events = drive_turn(&core, &mut rx, &id, &ws.project, BATCH_TASK).await;
        let archive_exists = Path::new(&sessions::archive_display(&core, &id)).exists();

        assert_eq!(events.iter().filter(|e| matches!(e, AgentEvent::ToolEnd { ok: true, .. })).count(), call_count);
        let requests = requests.lock().unwrap();
        let main: Vec<Value> = requests
            .iter()
            .map(|r| serde_json::from_str(r).unwrap())
            .filter(|r: &Value| r["tools"].as_array().is_some_and(|t| !t.is_empty()))
            .collect();
        assert_eq!(main.len(), 2);
        let messages = main[1]["messages"].as_array().unwrap();
        let results: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
        assert_eq!(results.len(), call_count);
        assert_eq!(requests.len(), 2);
        assert!(!archive_exists);
        assert!(messages.iter().any(|m| m["content"] == BATCH_TASK));
        let batch = messages.iter().find_map(|m| m["tool_calls"].as_array()).unwrap();
        assert_eq!(batch.len(), call_count);
        for (i, (call, result)) in batch.iter().zip(results).enumerate() {
            assert_eq!(call["id"], format!("call-{i}"));
            assert_eq!(result["tool_call_id"], call["id"]);
            let body = result["content"].as_str().unwrap();
            assert!(body.contains(&format!("END_MARKER_{i}")));
            assert!(!body.contains("older tool output truncated"));
        }
        let used = events.iter().rev().find_map(|e| match e { AgentEvent::Budget { used_tokens, .. } => Some(*used_tokens), _ => None }).unwrap();
        assert!(used > 20_000);
        assert_eq!(used > context_tokens - 512 - 1024, exceeds_window);
        let errors = error_messages(&events);
        if exceeds_window {
            assert_eq!(errors.len(), 1);
            assert!(errors[0].contains(REFUSAL) && errors[0].contains("this request was over budget before it was sent"));
        } else {
            assert!(errors.is_empty(), "{errors:?}");
        }
    }
}

mod counted_window_recovery {
    use super::*;

    #[tokio::test]
    async fn a_counted_window_refusal_below_the_reserve_can_recover() {
        for (refusal, fit) in [
            (length_refusal_reply(WINDOW, WINDOW - 900, RESERVE), false),
            (bad_request_reply("Invalid tool schema."), false),
            (length_refusal_reply(WINDOW, 259_000, RESERVE), true),
        ] {
            let mut seed = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
            seed.extend(read_exchange("saved-read", FACT.to_owned() + &"x".repeat(795_000)));
            let reply = chat_sse(
                &[json!({"content": "The saved result is verified."})],
                "stop",
                json!({"prompt_tokens":259_000,"completion_tokens":8,"total_tokens":259_008}),
            );
            let turn = run_wire(vec![refusal, reply], WireSpec { seed, ..Default::default() }, |_| {}).await;
            assert!(turn.requests[0].to_string().contains("saved-read"));
            assert!(turn.notes().is_empty() && turn.archived.is_empty() && turn.outcomes().is_empty());
            if !fit {
                assert_eq!((turn.stop(), turn.limits(), turn.diagnostic()), ("error", vec![RESERVE], true));
                continue;
            }
            assert_eq!((turn.stop(), turn.limits(), turn.diagnostic(), turn.usage.len()), ("stop", vec![RESERVE, 2888], false, 1));
            let mut expected = turn.requests[0].clone();
            expected["max_tokens"] = json!(2888);
            assert_eq!(turn.requests[1], expected);
            assert_eq!(turn.saved.last().unwrap().content.as_deref(), Some("The saved result is verified."));
        }
    }

    #[tokio::test]
    async fn a_window_refusal_keeps_the_same_routes_cut_thought() {
        let read = chat_sse(
            &[json!({"reasoning_content": "synthetic tool reasoning"}), chat_sse_tool_delta(0, "checked", "read_file", r#"{"path":"evidence.txt"}"#)],
            "tool_calls",
            Value::Null,
        );
        for (refusal, kept) in [
            (bad_request_reply("content items of type 'thinking' must be followed by content items of type 'text' for messages with empty 'tool_calls': 'messages[2].content[0]'"), false),
            (length_refusal_reply(WINDOW, 259_000, RESERVE), true),
        ] {
            let turn = run_wire(
                vec![read.clone(), thought_cut(RESERVE), refusal, chat_sse_answer("The primary reply."), chat_sse_answer("Resumed."), chat_sse_answer("Switched.")],
                WireSpec { resume: true, ..Default::default() },
                |_| {},
            )
            .await;
            assert_eq!(turn.stop(), "stop");
            assert_eq!(turn.requests.len(), 6);
            assert_eq!(turn.limits()[..3], [RESERVE; 3]);
            assert_eq!((turn.outcomes()[0].0, turn.outcomes()[0].1), ("checked", true));
            let thought = |req: &Value| req["messages"].as_array().unwrap().iter().find(|m| m["reasoning_content"] == THOUGHT).cloned();
            let before = thought(&turn.requests[2]).expect("continuation includes the cut thought");
            assert_eq!(turn.limits()[3], if kept { 2888 } else { RESERVE });
            let after = thought(&turn.requests[3]);
            assert_eq!(after, thought(&turn.requests[4]));
            assert!(thought(&turn.requests[5]).is_none());
            let saved = turn.saved.iter().find(|m| m.reasoning_content.as_deref() == Some(THOUGHT)).unwrap();
            assert!(turn.requests[3].to_string().contains("synthetic tool reasoning"));
            assert_eq!((after, saved.reasoning_origin.is_some()), (kept.then_some(before), kept), "limits: {:?}", turn.limits());
        }
    }

    #[tokio::test]
    async fn a_counted_retry_must_fit_the_remaining_spend_cap() {
        let mut seed = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
        seed.extend(read_exchange("saved-read", "x".repeat(795_000)));
        let turn = run_wire(
            vec![length_refusal_reply(WINDOW, 259_000, RESERVE), chat_sse_answer("Not requested.")],
            WireSpec { seed, cap: Some(220_000), ..Default::default() },
            |_| {},
        )
        .await;
        assert_eq!((turn.stop(), turn.limits(), turn.usage.len()), ("budget_exhausted", vec![RESERVE], 0));
        assert!(!turn.diagnostic());
    }

    #[tokio::test]
    async fn a_retry_without_usage_still_calibrates_the_next_round() {
        let mut seed = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK.to_owned() + &"x".repeat(795_000))];
        seed.extend(read_exchange("saved-read", FACT.into()));
        let read = chat_sse(&[chat_sse_tool_delta(0, "check", "read_file", r#"{"path":"evidence.txt"}"#)], "tool_calls", Value::Null);
        let turn = run_wire(
            vec![length_refusal_reply(WINDOW, 259_000, RESERVE), read, chat_sse_answer("Context notes."), chat_sse_answer("Verified.")],
            WireSpec { seed, ..Default::default() },
            |_| {},
        )
        .await;
        assert_eq!(turn.stop(), "stop", "{:?}: {:?}", turn.limits(), turn.events);
        assert_eq!(turn.limits(), [RESERVE, 2888, RESERVE, RESERVE]);
        assert_eq!(turn.requests[2]["tool_choice"], "auto");
        assert_eq!((turn.outcomes()[0].0, turn.outcomes()[0].1), ("check", true));
        let budgets: Vec<_> = turn.events.iter().filter_map(|e| match e { AgentEvent::Budget { used_tokens, .. } => Some(*used_tokens), _ => None }).collect();
        assert!(budgets[0] < 220_000 && budgets[1] >= 259_000, "{budgets:?}");
    }

    #[tokio::test]
    async fn gateway_detail_does_not_replace_an_unrelated_error() {
        let mut thought = ChatMessage::assistant(None, None);
        thought.reasoning_content = Some(THOUGHT.into());
        thought.reasoning_origin = Some("another-route".into());
        let raw = json!({"error":{"message":"Provider returned error","metadata":{"raw":"unrelated upstream detail"}}});
        let turn = run_wire(
            vec![(400, "application/json", raw.to_string())],
            WireSpec { seed: vec![ChatMessage::system("Rules."), ChatMessage::user(TASK), thought], ..Default::default() },
            |_| {},
        )
        .await;
        assert_eq!((turn.stop(), turn.limits()), ("error", vec![RESERVE]));
        assert!(!turn.requests[0].to_string().contains(THOUGHT));
        assert!(error_messages(&turn.events).iter().any(|m| m.ends_with("Provider returned error")));
        assert!(turn.saved.iter().any(|m| m.reasoning_origin.as_deref() == Some("another-route")));
    }
}

mod indexed_tool_arguments {
    use super::*;

    const CALL_AS_TEXT: &str = r#"{"name":"write_file","arguments":{"path":"ghost.txt","content":"Do not write this."}}"#;
    const MALFORMED: &str = " <tool_call>\n{\"name\":\"edit_file\",\"arguments\":{\"path\":\"evidence.txt\",\"edits\":[{\"old_string\":\"middle\",\"new_string\":\"first\"}}}\n</tool_call>\n";
    const PROSE_MALFORMED: &str = "First, write the line below:\n<tool_call>\n{\"name\":\"write_file\",\"arguments\":{\"path\":\"ghost.txt\",\"content\":\"one\ntwo\"}}\n</tool_call>";
    const MISSING_DELIMITER: &str = r#"<tool_call>{"name":"write_file","arguments":{"path":"ghost.txt" "content":"text"}}</tool_call>"#;
    const OPEN_ARRAY: &str = "<tool_call>\n{\"name\":\"read_file\",\"arguments\":{\"paths\":[\"a.txt\"\n</tool_call>";
    const BROKEN_FIRST_ARGUMENT: &str = "<tool_call>\n{\"name\":\"read_file\",\"arguments\":{\"offset\":  first\",\"path\":\"evidence.txt\"}}\n</tool_call>";
    const TEXT_CALL_NOTE: &str = "[tool call written as text: nothing ran. Only call the tool through the API with valid JSON arguments if the user's task requires running it. Otherwise return the requested answer without running anything.]";
    const BAD_JSON_NOTE: &str = "[tool call written as text: nothing ran. The arguments were not valid JSON. Only call the tool through the API with valid JSON arguments if the user's task requires running it. Otherwise return the requested answer without running anything.]";

    async fn run_idx(replies: Vec<WireReply>) -> WireTurn {
        run_idx_with(replies, 8, "Check the result.", |_| {}).await
    }

    async fn run_idx_with(replies: Vec<WireReply>, max_rounds: usize, prompt: &str, setup: impl FnOnce(&Path)) -> WireTurn {
        run_wire(replies, WireSpec { prompt, max_rounds, check_untouched: true, ..Default::default() }, setup).await
    }

    fn real_read() -> WireReply {
        chat_sse(&[chat_sse_tool_delta(0, "actual", "read_file", r#"{"path":"evidence.txt"}"#)], "tool_calls", Value::Null)
    }

    fn call_text_notes(turn: &WireTurn) -> Vec<&str> {
        turn.events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::HarnessNote { call_id, text } if text.starts_with("[tool call written as text:") => {
                    assert!(call_id.is_empty());
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn indexed_calls_keep_their_results_when_an_earlier_argument_is_incomplete() {
        let args = r#"{"path":"evidence.txt"}"#;
        for (reply, outcomes) in [
            (chat_sse_answer("Use the read_file tool to inspect the file."), vec![]),
            (chat_sse(&[chat_sse_tool_delta(0, "first", "unknown_tool", args)], "tool_calls", Value::Null), vec![("first", false)]),
            (
                chat_sse(
                    &[chat_sse_tool_delta(0, "first", "read_file", args), chat_sse_tool_delta(1, "second", "read_file", r#"{"path":"evidence.txt","limit":1}"#)],
                    "tool_calls",
                    Value::Null,
                ),
                vec![("first", true), ("second", true)],
            ),
            (
                chat_sse(
                    &[chat_sse_tool_delta(0, "first", "read_file", r#"{"filter":{"page":1}"#), chat_sse_tool_delta(1, "second", "read_file", args)],
                    "tool_calls",
                    Value::Null,
                ),
                vec![("first", false), ("second", true)],
            ),
        ] {
            let turn = run_idx(vec![reply, chat_sse_answer("The primary reply.")]).await;
            assert_eq!(turn.stop(), "stop");
            let actual = turn.outcomes();
            assert_eq!(actual.iter().map(|(id, ok, _)| (*id, *ok)).collect::<Vec<_>>(), outcomes);
            if outcomes.is_empty() {
                assert_eq!(turn.requests.len(), 1);
            } else {
                let messages = turn.requests[1]["messages"].as_array().unwrap();
                let ids: Vec<_> = messages.iter().filter_map(|m| m["tool_call_id"].as_str()).collect();
                assert_eq!(ids, outcomes.iter().map(|(id, _)| *id).collect::<Vec<_>>());
                if outcomes == [("first", false), ("second", true)] {
                    let calls = messages.iter().find_map(|m| m["tool_calls"].as_array()).unwrap();
                    assert_eq!(calls[0]["function"]["arguments"], "{}");
                    assert_eq!(calls[1]["function"]["arguments"], args);
                    assert!(actual[0].2.contains("invalid JSON") && actual[0].2.contains("did not run"));
                }
                for (id, ok, output) in actual {
                    let saved = turn.saved.iter().find(|m| m.tool_call_id.as_deref() == Some(id)).unwrap().content.as_deref().unwrap();
                    let replayed = messages.iter().find(|m| m["tool_call_id"] == id).unwrap();
                    let expected = if ok {
                        assert!(output.contains(FACT));
                        output.to_owned()
                    } else {
                        format!("Error: {output}")
                    };
                    assert_eq!(saved, expected, "{id}");
                    assert_eq!(replayed["content"].as_str(), Some(expected.as_str()), "{id}");
                }
            }
        }
    }

    #[tokio::test]
    async fn written_calls_are_replayed_as_text_then_retried_through_the_api() {
        for (text, note) in [
            (BROKEN_FIRST_ARGUMENT.to_string(), BAD_JSON_NOTE),
            (MALFORMED.to_string(), BAD_JSON_NOTE),
            (PROSE_MALFORMED.to_string(), BAD_JSON_NOTE),
            (MISSING_DELIMITER.to_string(), BAD_JSON_NOTE),
            (OPEN_ARRAY.to_string(), BAD_JSON_NOTE),
            (format!("First, inspect the files:\n{OPEN_ARRAY}"), BAD_JSON_NOTE),
            (format!("<tool_call>{CALL_AS_TEXT}</tool_call>"), TEXT_CALL_NOTE),
            (CALL_AS_TEXT.to_string(), TEXT_CALL_NOTE),
            (format!("```json\n{CALL_AS_TEXT}\n```"), TEXT_CALL_NOTE),
        ] {
            let turn = run_idx(vec![chat_sse_answer(&text), real_read(), chat_sse_answer("Verified.")]).await;
            assert_eq!(turn.stop(), "stop", "{text}");
            assert_eq!(turn.requests.len(), 3, "{text}");
            let starts: Vec<_> = turn.events.iter().filter_map(|e| match e { AgentEvent::ToolStart { call_id, .. } => Some(call_id.as_str()), _ => None }).collect();
            assert_eq!(starts, ["actual"], "{text}");
            assert!(matches!(turn.outcomes().as_slice(), [("actual", true, result)] if result.contains(FACT)));
            assert_eq!(call_text_notes(&turn), [note]);
            let first = turn.requests[0]["messages"].as_array().unwrap();
            let second = turn.requests[1]["messages"].as_array().unwrap();
            let third = turn.requests[2]["messages"].as_array().unwrap();
            assert_eq!(&second[..first.len()], first);
            assert_eq!(&second[first.len()..], &[json!({"role":"assistant","content":text}), json!({"role":"user","content":note})]);
            assert_eq!(&third[..second.len()], second);
            let saved = &turn.saved[first.len()..];
            assert_eq!((saved[0].role.as_str(), saved[0].content.as_deref(), saved[0].tool_calls.is_none()), ("assistant", Some(text.as_str()), true));
            assert_eq!((saved[1].content.as_deref(), saved[1].harness_note), (Some(note), true));
            assert_eq!(saved.last().unwrap().content.as_deref(), Some("Verified."));
        }
    }

    #[tokio::test]
    async fn tagged_calls_to_unoffered_tools_retry_with_the_request_tool_names() {
        let malformed = "<tool_call>\n{\"name\":\"sort_samples\",\"arguments\":{\"samples\":[{\"id\":\"birch\",\"rank\":1},{\"id\":\"maple\",\"rank\":2},{\"id\":\"cedar\" \"rank\":3},{\"id\":\"elm\",\"rank\":4}]}}\n</tool_call>";
        let valid = r#"<tool_call>{"name":"sort_samples","arguments":{"samples":[]}}</tool_call>"#;
        let sentence = r#"<tool_call>{"name":"Please summarize the archived records in the next reply.","arguments":{}}</tool_call>"#;
        for text in [malformed, valid, sentence] {
            let turn = run_idx_with(vec![chat_sse_answer(text), real_read(), chat_sse_answer("Verified.")], 8, "Check the result.", |project| {
                let dir = project.join(".openmax/tools");
                std::fs::create_dir_all(&dir).unwrap();
                sessions::write_atomic(&dir.join("count_samples.toml"), "name = \"count_samples\"\ndescription = \"Count samples\"\ncommand = \"/bin/echo\"\nmutating = false\n").unwrap();
            })
            .await;
            assert_eq!(turn.stop(), "stop");
            assert_eq!(turn.requests.len(), 3);
            let names: Vec<_> = turn.requests[0]["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
            assert!(names.contains(&"count_samples"));
            let note = format!("[tool call written as text: nothing ran; that tool was not offered, and the available tools are {}. Use the API if the task requires a tool.]", names.join(", "));
            assert_eq!(call_text_notes(&turn), [note.as_str()]);
            let replayed = turn.requests[1]["messages"].as_array().unwrap();
            assert_eq!(replayed[replayed.len() - 2], json!({"role":"assistant","content":text}));
            assert_eq!(replayed.last().unwrap(), &json!({"role":"user","content":note}));
            assert!(turn.saved.iter().any(|m| m.harness_note && m.content.as_deref() == Some(note.as_str())));
            assert!(matches!(turn.outcomes().as_slice(), [("actual", true, output)] if output.contains(FACT)));
            assert!(error_messages(&turn.events).is_empty());
            assert_eq!(turn.saved.last().unwrap().content.as_deref(), Some("Verified."));
        }
    }

    #[tokio::test]
    async fn written_calls_get_two_recoveries_in_a_row_within_the_round_cap() {
        let diagnostic = "The reply wrote a tool call as text. Nothing from it ran.";
        for (cap, count) in [(8, 3), (2, 2)] {
            let turn = run_idx_with(vec![chat_sse_answer(CALL_AS_TEXT); count], cap, "Check the result.", |_| {}).await;
            assert_eq!(turn.stop(), "stop");
            assert_eq!(turn.requests.len(), count);
            assert!(turn.outcomes().is_empty());
            assert_eq!(call_text_notes(&turn), vec![TEXT_CALL_NOTE; count - 1]);
            assert!(matches!(&turn.events[turn.events.len() - 2], AgentEvent::Error { message } if message.starts_with(diagnostic)));
            let last = turn.requests.last().unwrap()["messages"].as_array().unwrap();
            assert_eq!(last[last.len() - 2]["content"], CALL_AS_TEXT);
            assert_eq!(last.last().unwrap()["content"], TEXT_CALL_NOTE);
            assert_eq!(turn.saved.last().unwrap().content.as_deref(), Some(CALL_AS_TEXT));
            assert_eq!(turn.saved.iter().filter(|m| m.content.as_deref() == Some(TEXT_CALL_NOTE) && m.harness_note).count(), count - 1);
        }
    }

    #[tokio::test]
    async fn api_calls_reset_the_written_call_streak() {
        let turn = run_idx(vec![
            chat_sse_answer(CALL_AS_TEXT),
            chat_sse_answer(CALL_AS_TEXT),
            real_read(),
            chat_sse_answer(CALL_AS_TEXT),
            chat_sse_answer(CALL_AS_TEXT),
            chat_sse_answer("Verified."),
        ])
        .await;
        assert_eq!(turn.stop(), "stop");
        assert_eq!(turn.requests.len(), 6);
        assert_eq!(call_text_notes(&turn), [TEXT_CALL_NOTE; 4]);
        assert_eq!(turn.outcomes().len(), 1);
        assert_eq!(turn.saved.last().unwrap().content.as_deref(), Some("Verified."));
    }

    #[tokio::test]
    async fn answers_with_tool_names_or_examples_stay_answers() {
        for text in [
            "The bash and read_file tools are available.".to_string(),
            r#"{"name":"example","arguments":{"path":"example.txt"}}"#.to_string(),
            format!("A call looks like this:\n```json\n{CALL_AS_TEXT}\n```\nUse it to write a file."),
            format!("A call looks like this:\n```json\n{CALL_AS_TEXT}\n```"),
            "The API accepts a `name` string and an `arguments` object in each request.".to_string(),
            "To inspect a file, call `read_file` with its path. Then use its result to decide what to edit.".to_string(),
            format!("Example: `<tool_call>{CALL_AS_TEXT}</tool_call>`"),
            format!("<tool_call>\n{CALL_AS_TEXT}"),
            r#"<tool_call>{"arguments":{},"name":"read_file"}</tool_call>"#.to_string(),
            format!("{CALL_AS_TEXT}\nThis example is not a request to run it."),
        ] {
            let turn = run_idx(vec![chat_sse_answer(&text)]).await;
            assert_eq!((turn.stop(), turn.requests.len()), ("stop", 1), "{text}");
            assert!(call_text_notes(&turn).is_empty() && turn.outcomes().is_empty(), "{text}");
            assert_eq!(turn.saved.len(), turn.requests[0]["messages"].as_array().unwrap().len() + 1);
            let saved = turn.saved.last().unwrap();
            assert_eq!((saved.role.as_str(), saved.content.as_deref()), ("assistant", Some(text.as_str())));
        }
    }

    #[tokio::test]
    async fn quoting_a_call_does_not_ask_for_execution() {
        for text in [format!("```json\n{CALL_AS_TEXT}\n```"), format!("<tool_call>\n{CALL_AS_TEXT}\n</tool_call>"), CALL_AS_TEXT.to_string()] {
            let turn = run_idx_with(
                vec![chat_sse_answer(&text), chat_sse_answer("Here is the requested example.")],
                8,
                "Quote a tool-call example without executing it.",
                |_| {},
            )
            .await;
            assert_eq!((turn.stop(), turn.requests.len()), ("stop", 2));
            let messages = turn.requests[1]["messages"].as_array().unwrap();
            assert_eq!(messages[messages.len() - 2], json!({"role":"assistant","content":text}));
            assert_eq!(messages.last().unwrap(), &json!({"role":"user","content":TEXT_CALL_NOTE}));
            assert_eq!(call_text_notes(&turn), [TEXT_CALL_NOTE]);
            assert!(turn.saved.iter().any(|m| m.harness_note && m.content.as_deref() == Some(TEXT_CALL_NOTE)));
            assert!(turn.outcomes().is_empty());
        }
        let tutorial = format!("The API takes a name and arguments. For example:\n<tool_call>\n{CALL_AS_TEXT}\n</tool_call>");
        let turn = run_idx_with(vec![chat_sse_answer(&tutorial)], 8, "Write a tutorial with a tagged example.", |_| {}).await;
        assert_eq!((turn.stop(), turn.requests.len()), ("stop", 1));
        assert!(call_text_notes(&turn).is_empty() && turn.outcomes().is_empty());
        assert_eq!(turn.saved.last().unwrap().content.as_deref(), Some(tutorial.as_str()));
    }

    #[tokio::test]
    async fn cut_text_and_mixed_api_replies_keep_their_existing_paths() {
        let cut = chat_sse(&[json!({"content": MALFORMED})], "length", Value::Null);
        let turn = run_idx(vec![cut, chat_sse_answer("Continued.")]).await;
        assert_eq!(turn.stop(), "stop");
        assert!(call_text_notes(&turn).is_empty());
        assert!(turn.requests[1]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().starts_with("[reply cut:"));
        assert!(turn.saved.iter().any(|m| m.content.as_deref() == Some(MALFORMED)));

        let mixed = chat_sse(&[json!({"content": CALL_AS_TEXT}), chat_sse_tool_delta(0, "actual", "read_file", r#"{"path":"evidence.txt"}"#)], "tool_calls", Value::Null);
        let turn = run_idx(vec![mixed, chat_sse_answer("Verified.")]).await;
        assert_eq!(turn.stop(), "stop");
        assert!(call_text_notes(&turn).is_empty());
        assert_eq!(turn.outcomes().len(), 1);
        assert_eq!(turn.outcomes()[0].0, "actual");
    }
}
