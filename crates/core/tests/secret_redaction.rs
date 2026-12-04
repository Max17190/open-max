#![allow(clippy::disallowed_methods)]
mod common;

use common::{chat_call, chat_text, drive_turn, recording_endpoint, tool_outcomes, TempWorkspace};
use open_max_core::config::ApprovalMode;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn env_in_bash_does_not_send_provider_keys_to_the_model() {
    let configured = format!("cfg-{}", uuid::Uuid::new_v4());
    let ambient = format!("sk-{}", uuid::Uuid::new_v4());
    std::env::set_var("OMX_REDACTION_PROBE", &configured);
    std::env::set_var("OMX_REDACTION_PROBE_API_KEY", &ambient);

    let ws = TempWorkspace::new("redaction");
    let (base_url, bodies) = recording_endpoint(vec![
        chat_call("call-env", "bash", json!({ "command": "env | grep '^OMX_REDACTION_PROBE'" })),
        chat_text("done"),
    ])
    .await;
    ws.write_settings(json!({
        "base_url": base_url,
        "api_key": "$OMX_REDACTION_PROBE",
        "model": "scripted",
        "approval_mode": "auto",
        "context_tokens": 16384,
    }));
    ws.trust(ApprovalMode::Auto);

    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, "redaction", &ws.project, "go").await;
    let (_, _, output) = tool_outcomes(&events).into_iter().find(|(id, _, _)| *id == "call-env").expect("env call ran");
    assert!(output.contains("OMX_REDACTION_PROBE=[redacted settings api_key]"), "{output}");
    assert!(output.contains("OMX_REDACTION_PROBE_API_KEY=[redacted OMX_REDACTION_PROBE_API_KEY]"), "{output}");

    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1].contains("[redacted OMX_REDACTION_PROBE_API_KEY]"), "{}", bodies[1]);
    for body in &bodies {
        assert!(!body.contains(&configured) && !body.contains(&ambient));
    }
}
