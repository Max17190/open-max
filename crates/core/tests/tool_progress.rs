#![allow(clippy::disallowed_methods)]
mod common;

use common::{chat_call, chat_text, drive_turn, recording_endpoint, TempWorkspace};
use open_max_core::config::ApprovalMode;
use open_max_core::types::AgentEvent;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_commands_progress_reaches_the_frontend_and_never_the_model() {
    let marker = format!("progress-marker-{}", uuid::Uuid::new_v4());
    let key = format!("sk-{}", uuid::Uuid::new_v4());
    std::env::set_var("OMX_PROGRESS_MARKER", &marker);
    std::env::set_var("OMX_PROGRESS_PROBE_API_KEY", &key);

    let ws = TempWorkspace::new("progress");
    let command = "for i in $(seq 1 400); do echo \"head filler $i\"; done; echo \"$OMX_PROGRESS_MARKER\"; sleep 0.6; \
         echo \"key $OMX_PROGRESS_PROBE_API_KEY\"; sleep 0.6; for i in $(seq 1 400); do echo \"tail filler $i\"; done";
    let (base_url, bodies) = recording_endpoint(vec![
        chat_call("call-build", "bash", json!({ "command": command })),
        chat_text("done"),
    ])
    .await;
    ws.write_settings(json!({
        "base_url": base_url,
        "api_key": "scripted",
        "model": "scripted",
        "approval_mode": "auto",
        "context_tokens": 16384,
        "max_output_bytes": 1000,
    }));
    ws.trust(ApprovalMode::Auto);

    let started = std::time::Instant::now();
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "go").await;
    let elapsed = started.elapsed();

    let end = events
        .iter()
        .position(|e| matches!(e, AgentEvent::ToolEnd { call_id, .. } if call_id == "call-build"))
        .expect("command ran");
    let AgentEvent::ToolEnd { output, ok, .. } = &events[end] else { unreachable!() };
    assert!(ok, "{output}");
    assert!(output.contains("tail filler 400") && !output.contains(&marker), "{output}");
    let progress: Vec<(String, u64)> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolProgress { call_id, line, lines } => {
                assert_eq!(call_id, "call-build");
                Some((line.clone(), *lines))
            }
            _ => None,
        })
        .collect();
    assert_eq!(events[end..].iter().filter(|e| matches!(e, AgentEvent::ToolProgress { .. })).count(), 0);
    assert!(progress.contains(&(marker.clone(), 401)), "{progress:?}");
    assert!(progress.contains(&("key [redacted OMX_PROGRESS_PROBE_API_KEY]".to_string(), 402)), "{progress:?}");
    assert!(progress.iter().all(|(line, _)| !line.contains(&key)));
    assert!(progress.windows(2).all(|p| p[0].1 < p[1].1), "{progress:?}");
    let most = 1 + (elapsed.as_millis() / 250) as usize;
    assert!(progress.len() <= most, "{} sends in {elapsed:?}", progress.len());

    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1].contains("tail filler 400"));
    assert!(bodies.iter().all(|b| !b.contains(&marker) && !b.contains(&key)));
    drop(core);
    let log = std::fs::read_to_string(ws.data.join("sessions").join(format!("{id}.events.jsonl"))).unwrap();
    assert!(log.contains("\"tool_end\"") && !log.contains("tool_progress") && !log.contains(&marker), "{log}");
}
