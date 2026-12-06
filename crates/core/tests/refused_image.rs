//! Isolated test binary because `image_input: true` toggles process-global `tools::IMAGE_INPUT`.
#![allow(clippy::disallowed_methods)]
mod common;

use std::sync::{Arc, Mutex};

use common::{close, drive_turn, error_messages, harness_notes, recording_http_loop, TempWorkspace};
use open_max_core::{config::ApprovalMode, types::AgentEvent};
use serde_json::{json, Value};

const NOTES_ASK: &str = "Reply with the notes alone";
const BODY_LIMIT: usize = 40_000;

fn refusal(status: &str) -> String {
    format!(r#"{{"error":{{"message":"Provider returned error","code":{}}}}}"#, &status[..3])
}

async fn refusing(replies: Vec<Value>, refuse: fn(&str) -> Option<&'static str>) -> (String, Arc<Mutex<Vec<String>>>) {
    let mut replies = replies.into_iter();
    recording_http_loop(move |body| {
        if let Some(status) = refuse(body) {
            (status, "application/json", refusal(status))
        } else {
            ("200 OK", "application/json", replies.next().expect("scripted reply").to_string())
        }
    })
    .await
}

async fn refusing_images(replies: Vec<Value>) -> (String, Arc<Mutex<Vec<String>>>) {
    refusing(replies, |body| body.contains("image_url").then_some("400 Bad Request")).await
}

fn over_the_limit(body: &str) -> Option<&'static str> {
    (body.len() > BODY_LIMIT).then_some("413 Payload Too Large")
}

fn reply(message: Value, finish: &str) -> Value {
    json!({"choices":[{"index":0,"message":message,"finish_reason":finish}],"usage":{"prompt_tokens":10,"completion_tokens":5}})
}

fn png_sized(target_len: Option<usize>) -> Vec<u8> {
    let encode = |pad: Option<usize>| {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, 9, 9);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        if let Some(n) = pad {
            enc.add_text_chunk("p".into(), "a".repeat(n)).unwrap();
        }
        enc.write_header().unwrap().write_image_data(&vec![0u8; 9 * 9 * 3]).unwrap();
        out
    };
    let base = encode(None);
    let Some(target) = target_len else { return base; };
    // A tEXt chunk adds 12 (len+type+crc) + key(1) + NUL(1) + value(n) bytes.
    let need = target.checked_sub(base.len() + 14).expect("target_len exceeds base PNG");
    let out = encode(Some(need));
    assert_eq!(out.len(), target);
    out
}

fn png_header() -> Vec<u8> {
    png_sized(None)
}

fn read(id: &str, path: &str) -> Value {
    json!({"id":id,"type":"function","function":{"name":"read_file","arguments":json!({"path":path}).to_string()}})
}

fn read_at(id: &str, path: &str, offset: usize) -> Value {
    json!({"id":id,"type":"function","function":{"name":"read_file","arguments":json!({"path":path,"offset":offset}).to_string()}})
}

fn sized_workspace(url: &str) -> TempWorkspace {
    let ws = TempWorkspace::new("oversized");
    ws.write_project("a.png", &png_sized(Some(20_000)));
    ws.write_project("notes.txt", "a line of notes\n".repeat(1_000));
    for i in 1..=5 {
        ws.write_project(&format!("short{i}.txt"), "a short line of fixture text\n".repeat(300));
    }
    ws.write_project("intro.txt", "an intro line\n".repeat(200));
    ws.write_project("big.txt", "a long line of notes\n".repeat(2_200));
    ws.write_settings(json!({"provider":"test","model":"seer","context_tokens":200000,"max_tokens":1024,"image_input":true,"compaction_keep_tokens":4000}));
    ws.write_providers(json!({"providers":{"test":{"base_url":url,"api_key":"fixture-key"}}}));
    ws.trust(ApprovalMode::Auto);
    ws
}

fn size_steps(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Retry { reason, .. } if reason.contains("refused the request for its size") => reason.split("); ").nth(1).map(str::to_string),
            _ => None,
        })
        .collect()
}

fn images_per_request(bodies: &[String]) -> Vec<usize> {
    bodies.iter().map(|b| b.matches("data:image/").count()).collect()
}

fn sent_messages(body: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(body).unwrap()["messages"].as_array().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_image_is_sent_once_and_the_session_goes_on_without_it() {
    let (url, bodies) = refusing_images(vec![
        reply(json!({"role":"assistant","content":null,"tool_calls":[read("c1", "a.png")]}), "tool_calls"),
        reply(json!({"role":"assistant","content":"done"}), "stop"),
        reply(json!({"role":"assistant","content":"done again"}), "stop"),
    ])
    .await;
    let ws = TempWorkspace::new("refused-image");
    let png = png_header();
    ws.write_project("a.png", &png);
    ws.write_settings(json!({"provider":"test","model":"seer","context_tokens":32768,"max_tokens":1024,"image_input":true}));
    ws.write_providers(json!({"providers":{"test":{"base_url":url,"api_key":"fixture-key"}}}));
    ws.trust(ApprovalMode::Auto);

    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "look at a.png").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Retry { reason, .. } if reason.contains("refused images a tool just returned"))));
    let line = format!("[image 1 of this result ({} bytes) not shown: the provider refused it: Provider returned error]", png.len());
    {
        let sent = bodies.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert!(!sent[0].contains("image_url"));
        assert!(sent[1].contains("image_url") && !sent[1].contains(&line));
        assert!(!sent[2].contains("image_url") && sent[2].contains(&line));
    }

    close(&core, &session).await;
    drop(core);
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "again").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    let sent = bodies.lock().unwrap();
    assert_eq!(sent.len(), 4);
    assert!(!sent[3].contains("image_url") && sent[3].contains(&line));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn older_images_as_lines_are_enough_and_the_history_is_not_cut() {
    let (url, bodies) = refusing(
        vec![
            reply(json!({"role":"assistant","content":"reading the intro first","tool_calls":[read("c0", "intro.txt")]}), "tool_calls"),
            reply(json!({"role":"assistant","content":null,"tool_calls":[read("c1", "a.png")]}), "tool_calls"),
            reply(json!({"role":"assistant","content":null,"tool_calls":[read("c2", "notes.txt")]}), "tool_calls"),
            reply(json!({"role":"assistant","content":"done"}), "stop"),
            reply(json!({"role":"assistant","content":"done again"}), "stop"),
        ],
        over_the_limit,
    )
    .await;
    let ws = sized_workspace(&url);
    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "read intro.txt, look at a.png, then notes.txt").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    assert_eq!(size_steps(&events), ["each image from before the latest reply is now a line"]);
    let line = "[image 1 of this result (20000 bytes) not shown: the provider refused a request this large: Provider returned error]";
    {
        let sent = bodies.lock().unwrap();
        assert_eq!(sent.len(), 5);
        assert!(sent.iter().all(|b| !b.contains(NOTES_ASK)));
        assert!(sent[2].contains("image_url") && sent[2].len() <= BODY_LIMIT);
        assert!(sent[3].contains("image_url") && sent[3].len() > BODY_LIMIT);
        assert!(!sent[4].contains("image_url") && sent[4].contains(line));
        assert!(sent[4].contains("reading the intro first") && sent[4].contains("an intro line") && sent[4].contains("a line of notes"));
    }

    close(&core, &session).await;
    drop(core);
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "again").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    let sent = bodies.lock().unwrap();
    assert!(!sent[5].contains("image_url") && sent[5].contains(line));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_history_refused_for_its_size_is_cut_and_goes_once_more() {
    let calls = ["first_read", "second_read", "third_read", "fourth_read"];
    let mut replies: Vec<_> = calls.iter().enumerate().map(|(i, id)| reply(json!({"role":"assistant","content":null,"tool_calls":[read(id, &format!("short{}.txt", i + 1))]}), "tool_calls")).collect();
    replies.extend([reply(json!({"role":"assistant","content":"done"}), "stop"), reply(json!({"role":"assistant","content":"done again"}), "stop")]);
    let (url, bodies) = refusing(replies, over_the_limit).await;
    let ws = sized_workspace(&url);
    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "read short.txt four times").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    assert_eq!(size_steps(&events), ["the history is cut"]);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Compacted { compacted_messages, .. } if *compacted_messages > 0)));
    {
        let sent = bodies.lock().unwrap();
        let refused = sent.iter().position(|b| b.len() > BODY_LIMIT).unwrap();
        assert!(sent[refused].contains("fourth_read"));
        let resend = sent.last().unwrap();
        assert!(resend.len() <= BODY_LIMIT && resend.contains("fourth_read") && !resend.contains("first_read") && resend.contains("read short.txt four times"));
    }

    close(&core, &session).await;
    drop(core);
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "again").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    let sent = bodies.lock().unwrap();
    let reopened = sent.last().unwrap();
    assert!(reopened.contains("fourth_read") && !reopened.contains("first_read") && reopened.len() <= BODY_LIMIT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_images_as_lines_are_enough_when_no_older_image_is_left() {
    let (url, bodies) = refusing(
        vec![
            reply(json!({"role":"assistant","content":"reading the intro first","tool_calls":[read("c0", "intro.txt")]}), "tool_calls"),
            reply(json!({"role":"assistant","content":null,"tool_calls":[read("c1", "notes.txt")]}), "tool_calls"),
            reply(json!({"role":"assistant","content":null,"tool_calls":[read("c2", "a.png")]}), "tool_calls"),
            reply(json!({"role":"assistant","content":"done"}), "stop"),
        ],
        over_the_limit,
    )
    .await;
    let ws = sized_workspace(&url);
    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "read intro.txt and notes.txt, then look at a.png").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    assert_eq!(size_steps(&events), ["each image a tool just returned is now a line"]);
    let sent = bodies.lock().unwrap();
    assert_eq!(sent.len(), 5);
    assert!(sent.iter().all(|b| !b.contains(NOTES_ASK)));
    assert!(sent[3].contains("image_url") && sent[3].len() > BODY_LIMIT);
    assert!(!sent[4].contains("image_url") && sent[4].contains("not shown: the provider refused it"));
    assert!(sent[4].contains("reading the intro first") && sent[4].contains("an intro line"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_round_refused_for_its_size_at_every_step_ends_after_four_requests() {
    let (url, bodies) = refusing(
        vec![
            reply(json!({"role":"assistant","content":null,"tool_calls":[read("first_look", "a.png")]}), "tool_calls"),
            reply(
                json!({"role":"assistant","content":null,"tool_calls":[
                    read_at("long_read", "big.txt", 1),
                    read_at("long_read_2", "big.txt", 350),
                    read_at("long_read_3", "big.txt", 700),
                    read_at("long_read_4", "big.txt", 1050),
                    read_at("long_read_5", "big.txt", 1400),
                    read("second_look", "a.png")
                ]}),
                "tool_calls",
            ),
        ],
        over_the_limit,
    )
    .await;
    let ws = sized_workspace(&url);
    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "look at a.png, then read big.txt and look again").await;
    assert_eq!(size_steps(&events), ["each image from before the latest reply is now a line", "each image a tool just returned is now a line", "the history is cut", "the history is cut"]);
    let attempts: Vec<_> = events.iter().filter_map(|e| match e { AgentEvent::Retry { attempt, max_attempts, .. } => Some((*attempt, *max_attempts)), _ => None }).collect();
    assert_eq!(attempts, [(2, 6), (3, 6), (4, 6), (5, 6)]);
    assert!(error_messages(&events).iter().any(|m| m.starts_with("backend returned 413")));
    let sent = bodies.lock().unwrap();
    let round: Vec<_> = sent.iter().filter(|b| b.contains("long_read") && !b.contains(NOTES_ASK)).collect();
    let images: Vec<_> = round.iter().map(|b| b.matches(r#""type":"image_url""#).count()).collect();
    assert_eq!(images, [2, 1, 0, 0]);
    assert!(round.iter().all(|b| b.len() > BODY_LIMIT));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_with_nothing_to_drop_ends_the_turn_without_a_resend() {
    let (url, bodies) = refusing(
        vec![reply(
            json!({"role":"assistant","content":null,"tool_calls":[
                read_at("long_read", "big.txt", 1),
                read_at("long_read_2", "big.txt", 350),
                read_at("long_read_3", "big.txt", 700),
                read_at("long_read_4", "big.txt", 1050),
                read_at("long_read_5", "big.txt", 1400)
            ]}),
            "tool_calls",
        )],
        over_the_limit,
    )
    .await;
    let ws = sized_workspace(&url);
    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "read big.txt").await;
    assert_eq!(size_steps(&events), ["the history is cut"]);
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. })));
    assert!(error_messages(&events).contains(&"backend returned 413 Payload Too Large: Provider returned error"));
    let sent = bodies.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].len() > BODY_LIMIT && !sent.iter().any(|b| b.contains(NOTES_ASK)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_cut_drops_older_exchanges_under_the_usual_target() {
    let calls = ["first_read", "second_read", "third_read", "fourth_read", "fifth_read"];
    let mut replies: Vec<_> = calls.iter().enumerate().map(|(i, id)| reply(json!({"role":"assistant","content":null,"tool_calls":[read(id, &format!("short{}.txt", i + 1))]}), "tool_calls")).collect();
    replies.push(reply(json!({"role":"assistant","content":"done"}), "stop"));
    let (url, bodies) = refusing(replies, over_the_limit).await;
    let ws = sized_workspace(&url);
    ws.write_settings(json!({"provider":"test","model":"seer","context_tokens":200000,"max_tokens":1024,"image_input":true}));
    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "read short.txt five times").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    assert_eq!(size_steps(&events), ["the history is cut"]);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Compacted { compacted_messages, .. } if *compacted_messages > 0)));
    let sent = bodies.lock().unwrap();
    let refused = sent.iter().position(|b| b.len() > BODY_LIMIT).unwrap();
    assert!(sent[refused].len() / 4 < 20_000);
    let resend = sent.last().unwrap();
    assert!(resend.len() <= BODY_LIMIT && resend.contains("fifth_read") && !resend.contains("first_read") && resend.contains("read short.txt five times"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn images_past_the_budget_become_lines_a_batch_at_a_time() {
    let mut replies: Vec<_> = (1..=5).map(|n| reply(json!({"role":"assistant","content":null,"tool_calls":[read(&format!("c{n}"), "a.png")]}), "tool_calls")).collect();
    replies.extend([reply(json!({"role":"assistant","content":"done"}), "stop"), reply(json!({"role":"assistant","content":"done again"}), "stop")]);
    let (url, bodies) = refusing(replies, |_| None).await;
    let ws = sized_workspace(&url);
    ws.write_settings(json!({"provider":"test","model":"seer","context_tokens":200000,"max_tokens":1024,"image_input":true,"compaction_keep_tokens":4000,"image_bytes":60_000}));
    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "look at a.png five times").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    let notes: Vec<_> = harness_notes(&events).into_iter().filter(|t| t.contains("older images are now lines")).collect();
    assert_eq!(notes, ["2 older images are now lines: the images a request carries passed 60000 bytes"; 2]);
    let line = "[image 1 of this result (20000 bytes) not shown: a request carries at most 60000 bytes of images, the oldest going first; read the file again to see it]";
    {
        let sent = bodies.lock().unwrap();
        assert_eq!(images_per_request(&sent), [0, 1, 2, 1, 2, 1]);
        assert_eq!(sent[3].matches(line).count(), 2);
        assert_eq!(sent[5].matches(line).count(), 4);
        let (fourth, fifth) = (sent_messages(&sent[3]), sent_messages(&sent[4]));
        assert_eq!(fourth[..], fifth[..fourth.len()]);
        let last = sent_messages(&sent[5]);
        let newest = last.iter().rposition(|m| m["role"] == "tool").unwrap();
        assert!(!last[newest]["content"].as_str().unwrap().contains("not shown"));
    }

    close(&core, &session).await;
    drop(core);
    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "again").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    let sent = bodies.lock().unwrap();
    assert_eq!(images_per_request(&sent)[6], 1);
    assert_eq!(sent[6].matches(line).count(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_for_size_lowers_the_image_bytes_for_the_session() {
    let mut replies: Vec<_> = (1..=3).map(|n| reply(json!({"role":"assistant","content":null,"tool_calls":[read(&format!("c{n}"), "a.png")]}), "tool_calls")).collect();
    replies.push(reply(json!({"role":"assistant","content":"done"}), "stop"));
    let (url, bodies) = refusing(replies, over_the_limit).await;
    let ws = sized_workspace(&url);
    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "look at a.png three times").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    assert_eq!(size_steps(&events), ["each image from before the latest reply is now a line"]);
    assert!(harness_notes(&events).contains(&"1 older images are now lines: the images a request carries passed 26668 bytes"));
    let sent = bodies.lock().unwrap();
    assert_eq!(images_per_request(&sent), [0, 1, 2, 1, 1]);
    assert_eq!(sent.iter().filter(|b| b.len() > BODY_LIMIT).count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn high_effort_refused_image_keeps_base_ask_and_never_latches_reserve_only() {
    let list_call = json!({"id":"c2","type":"function","function":{"name":"list_dir","arguments":"{\"path\":\".\"}"}});
    let (url, bodies) = refusing_images(vec![
        reply(json!({"role":"assistant","content":null,"tool_calls":[read("c1", "a.png")]}), "tool_calls"),
        reply(json!({"role":"assistant","content":null,"tool_calls":[list_call]}), "tool_calls"),
        reply(json!({"role":"assistant","content":"done"}), "stop"),
        reply(json!({"role":"assistant","content":"next turn ok"}), "stop"),
    ])
    .await;
    let ws = TempWorkspace::new("refused-image-high");
    ws.write_project("a.png", png_header());
    ws.write_settings(json!({"provider":"test","model":"seer","max_tokens":24_576,"reasoning_effort":"high","image_input":true}));
    ws.write_providers(json!({"providers":{"test":{"base_url":url,"api_key":"fixture-key","models":[{"id":"seer","context_tokens":32_768,"max_tokens":131_072}]}}}));
    ws.trust(ApprovalMode::Auto);

    let (core, mut rx, session) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "inspect a.png").await;
    assert!(error_messages(&events).is_empty(), "{events:?}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Retry { reason, .. } if reason.contains("refused images a tool just returned"))));

    let turn2 = drive_turn(&core, &mut rx, &session, &ws.project, "follow up").await;
    assert!(error_messages(&turn2).is_empty(), "{turn2:?}");

    let sent = bodies.lock().unwrap();
    let limits: Vec<u64> = sent.iter().map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap()).collect();
    assert_eq!(limits, vec![24_576; 5]);
    assert!(sent[1].contains("image_url") && !sent[2].contains("image_url") && sent[2].contains("not shown: the provider refused it"));
}
