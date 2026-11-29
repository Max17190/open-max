//! A running command shows that it is alive, and only the person watching
//! sees it.
//!
//! A bash call's drain sends `tool_progress`: the last complete output line
//! and how many lines the command has printed, at most four times a second.
//! This drives a real turn whose command prints a line it then pauses on, in
//! the middle of output its result truncates away, and checks that the line
//! reached the frontend, redacted where it carries a credential, and reached
//! no request and no event log.
#![allow(clippy::disallowed_methods)]

mod common;

use open_max_core::state::Core;
use open_max_core::types::AgentEvent;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_commands_progress_reaches_the_frontend_and_never_the_model() {
    let marker = format!("progress-marker-{}", uuid::Uuid::new_v4());
    let key = format!("sk-{}", uuid::Uuid::new_v4());
    // Both come from the environment, so the call's arguments, which every
    // later request carries, hold neither.
    std::env::set_var("OMX_PROGRESS_MARKER", &marker);
    std::env::set_var("OMX_PROGRESS_PROBE_API_KEY", &key);

    let dir = std::env::temp_dir().join(format!("omx-progress-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let project = project.canonicalize().unwrap();

    // 400 lines, the marker, a pause on it, the key, a pause on that, and 400
    // more: the result keeps 1,000 bytes of its head and tail, so neither the
    // marker nor the key is in it.
    let command =
        "for i in $(seq 1 400); do echo \"head filler $i\"; done; echo \"$OMX_PROGRESS_MARKER\"; sleep 0.6; \
         echo \"key $OMX_PROGRESS_PROBE_API_KEY\"; sleep 0.6; for i in $(seq 1 400); do echo \"tail filler $i\"; done";
    let (base_url, bodies) = common::recording_endpoint(vec![
        serde_json::json!({
            "choices": [{
                "message": { "role": "assistant", "content": "", "tool_calls": [{
                    "id": "call-build", "type": "function",
                    "function": { "name": "bash", "arguments": serde_json::json!({ "command": command }).to_string() }
                }] },
                "finish_reason": "tool_calls"
            }]
        }),
        serde_json::json!({ "choices": [{ "message": { "role": "assistant", "content": "done" }, "finish_reason": "stop" }] }),
    ])
    .await;
    std::fs::write(
        data.join("settings.json"),
        serde_json::json!({
            "base_url": base_url,
            "api_key": "scripted",
            "model": "scripted",
            "approval_mode": "auto",
            "context_tokens": 16384,
            "max_output_bytes": 1000,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        data.join("trust.json"),
        serde_json::json!({ "version": 1, "projects": [project.to_string_lossy()] }).to_string(),
    )
    .unwrap();

    let (core, mut rx) = Core::new(data.clone()).unwrap();
    let started = std::time::Instant::now();
    let id = open_max_core::sessions::create(&core, project.to_string_lossy().into_owned()).unwrap().id;
    let events = common::drive_turn(&core, &mut rx, &id, &project, "go").await;
    let elapsed = started.elapsed();

    let end = events
        .iter()
        .position(|event| matches!(event, AgentEvent::ToolEnd { call_id, .. } if call_id == "call-build"))
        .expect("the command ran");
    let AgentEvent::ToolEnd { output, ok, .. } = &events[end] else { unreachable!() };
    assert!(ok, "{output}");
    assert!(output.contains("tail filler 400") && !output.contains(&marker), "the result truncated the marker away: {output}");
    let progress: Vec<(String, u64)> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolProgress { call_id, line, lines } => {
                assert_eq!(call_id, "call-build");
                Some((line.clone(), *lines))
            }
            _ => None,
        })
        .collect();
    let after_end = events[end..].iter().filter(|event| matches!(event, AgentEvent::ToolProgress { .. })).count();
    assert_eq!(after_end, 0, "no progress follows the call's end");

    // The pauses outlast the 250 ms between sends, so each line they hold on
    // is sent, with the count of the lines printed through it.
    assert!(progress.contains(&(marker.clone(), 401)), "{progress:?}");
    assert!(progress.contains(&("key [redacted OMX_PROGRESS_PROBE_API_KEY]".to_string(), 402)), "{progress:?}");
    assert!(progress.iter().all(|(line, _)| !line.contains(&key)), "the key reached the display");
    assert!(progress.windows(2).all(|pair| pair[0].1 < pair[1].1), "a send means output grew: {progress:?}");
    // At most four a second: one may go out at once, then one per 250 ms.
    let most = 1 + (elapsed.as_millis() / 250) as usize;
    assert!(progress.len() <= most, "{} sends in {elapsed:?}", progress.len());

    // Display only: no request carries the line, and the event log keeps none.
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "the result went back to the endpoint");
    assert!(bodies[1].contains("tail filler 400"), "the result reached the model");
    for body in &bodies {
        assert!(!body.contains(&marker), "progress reached a request");
        assert!(!body.contains(&key), "the key reached a request");
    }
    drop(core);
    let log = std::fs::read_to_string(data.join("sessions").join(format!("{id}.events.jsonl"))).unwrap();
    assert!(log.contains("\"tool_end\""), "the event log was written: {log}");
    assert!(!log.contains("tool_progress") && !log.contains(&marker), "progress reached the event log: {log}");
    let _ = std::fs::remove_dir_all(dir);
}
