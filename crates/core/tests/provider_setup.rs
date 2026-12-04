#![allow(clippy::disallowed_methods)]
mod common;

use std::time::Duration;

use common::TempWorkspace;
use open_max_core::{chatgpt, providers};
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_setup_and_account_catalog_preserve_unrelated_configuration() {
    let ws = TempWorkspace::bare("provider-setup");
    let path = providers::providers_path(&ws.root);
    let original = json!({"extra":{"version":1},"providers":{"existing":{
        "base_url":"https://fixture.invalid/v1","api_key":"fixture-key","future_field":[1,2]
    }}});
    std::fs::write(&path, original.to_string()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let (locked, ready) = tokio::sync::oneshot::channel();
    let dir = ws.root.clone();
    let setup = tokio::spawn(async move {
        providers::edit_catalog(&dir, |catalog| {
            locked.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            catalog.insert("custom".into(), json!({"base_url":"https://custom.invalid/v1"}));
            Ok(())
        })
        .await
        .unwrap();
    });
    let dir = ws.root.clone();
    let account = tokio::spawn(async move {
        ready.await.unwrap();
        chatgpt::save_catalog(&dir, "main", &json!({"models":[{"slug":"model-one","visibility":"list","context_window":8192}]})).await.unwrap();
    });
    setup.await.unwrap();
    account.await.unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["extra"], original["extra"]);
    assert_eq!(saved["providers"]["existing"], original["providers"]["existing"]);
    assert_eq!(saved["providers"]["custom"]["base_url"], "https://custom.invalid/v1");
    assert_eq!(saved["providers"]["chatgpt-main"]["models"][0]["id"], "model-one");
    assert_eq!(providers::load_providers(&ws.root).len(), 3);
    assert_eq!(providers::read_catalog(&ws.root).unwrap(), saved["providers"].as_object().unwrap().clone());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn invalid_catalogs_and_rejected_edits_preserve_the_original_bytes() {
    let ws = TempWorkspace::bare("provider-setup");
    let path = providers::providers_path(&ws.root);
    assert!(providers::read_catalog(&ws.root).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(&ws.root).unwrap().count(), 0);
    for original in ["{", "[]", r#"{"providers":[]}"#, r#"{"providers":{"bad":{"api_key":"private-fixture"}}}"#] {
        std::fs::write(&path, original).unwrap();
        let error = providers::edit_catalog(&ws.root, |_| -> Result<(), String> { panic!("invalid catalog reached edit") })
            .await
            .unwrap_err();
        assert!(!error.contains("private-fixture"));
        assert!(providers::read_catalog(&ws.root).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    }
    let oversized = vec![b' '; 1_048_577];
    std::fs::write(&path, &oversized).unwrap();
    assert!(providers::read_catalog(&ws.root).unwrap_err().contains("size limit"));
    assert!(providers::edit_catalog(&ws.root, |_| Ok(())).await.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), oversized);

    let original = br#"{"providers":{},"unknown":true}"#;
    std::fs::write(&path, original).unwrap();
    assert!(providers::edit_catalog(&ws.root, |c| { c.insert("bad".into(), json!({"api_key":"private-fixture"})); Ok(()) }).await.unwrap_err().contains("invalid"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(providers::edit_catalog(&ws.root, |c| { c.insert("valid".into(), json!({"base_url":"https://fixture.invalid/v1"})); Err::<(), _>("cancelled".into()) }).await.unwrap_err().contains("cancelled"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[tokio::test]
async fn catalog_size_limit_accepts_the_boundary_and_rejects_larger_reads_and_writes() {
    let ws = TempWorkspace::bare("provider-setup");
    let path = providers::providers_path(&ws.root);
    let limit = 1_048_576;
    let mut entry = json!({"base_url":"https://fixture.invalid/v1","padding":""});
    let overhead = serde_json::to_vec_pretty(&json!({"providers":{"boundary":entry.clone()}})).unwrap().len();
    let padding = limit - overhead;
    entry["padding"] = json!("x".repeat(padding));
    providers::edit_catalog(&ws.root, |c| { c.insert("boundary".into(), entry); Ok(()) }).await.unwrap();
    let exact = std::fs::read(&path).unwrap();
    assert_eq!(exact.len(), limit);
    assert_eq!(providers::read_catalog(&ws.root).unwrap()["boundary"]["padding"].as_str().unwrap().len(), padding);
    let err = providers::edit_catalog(&ws.root, |c| {
        let text = c["boundary"]["padding"].as_str().unwrap();
        c["boundary"]["padding"] = json!(format!("{text}x"));
        Ok(())
    })
    .await
    .unwrap_err();
    assert!(err.contains("size limit"));
    assert_eq!(std::fs::read(&path).unwrap(), exact);
    let mut oversized = exact;
    oversized.push(b' ');
    std::fs::write(&path, &oversized).unwrap();
    assert!(providers::read_catalog(&ws.root).unwrap_err().contains("size limit"));
    assert!(providers::edit_catalog(&ws.root, |_| Ok(())).await.unwrap_err().contains("size limit"));
    assert_eq!(std::fs::read(&path).unwrap(), oversized);
}

#[cfg(unix)]
#[tokio::test]
async fn catalog_and_lock_symlinks_are_refused_without_changing_their_targets() {
    use std::os::unix::fs::symlink;
    for name in ["providers.json", "providers.lock"] {
        let ws = TempWorkspace::bare("provider-setup");
        let target = ws.root.join("target");
        let original = br#"{"providers":{}}"#;
        std::fs::write(&target, original).unwrap();
        symlink(&target, ws.root.join(name)).unwrap();
        if name == "providers.json" {
            assert!(providers::read_catalog(&ws.root).is_err());
        }
        assert!(providers::edit_catalog(&ws.root, |_| Ok(())).await.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), original);
        assert!(std::fs::symlink_metadata(ws.root.join(name)).unwrap().file_type().is_symlink());
    }
}

#[tokio::test(start_paused = true)]
async fn a_busy_catalog_lock_has_a_bounded_wait() {
    let ws = TempWorkspace::bare("provider-setup");
    let held = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(ws.root.join("providers.lock")).unwrap();
    held.lock().unwrap();
    let started = tokio::time::Instant::now();
    let mut waiting = Box::pin(providers::edit_catalog(&ws.root, |_| Ok(())));
    let mut ctx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(waiting.as_mut(), &mut ctx).is_pending());
    tokio::time::advance(Duration::from_secs(5)).await;
    match std::future::Future::poll(waiting.as_mut(), &mut ctx) {
        std::task::Poll::Ready(Err(error)) => assert!(error.contains("busy")),
        _ => panic!("provider catalog lock retried past its deadline"),
    }
    assert_eq!(tokio::time::Instant::now() - started, Duration::from_secs(5));
    assert!(!providers::providers_path(&ws.root).exists());
}

#[tokio::test]
async fn temperature_omission_requires_explicit_provider_compatibility() {
    let ws = TempWorkspace::bare("provider-setup");
    providers::edit_catalog(&ws.root, |c| {
        for name in ["original", "automatic"] {
            c.insert(name.into(), json!({"base_url":"https://fixture.invalid/v1","models":[{"id":"model-one","context_tokens":8192}]}));
        }
        c["automatic"]["compat"] = json!({"omit_temperature":true});
        Ok(())
    })
    .await
    .unwrap();
    let mut settings = open_max_core::config::Settings {
        provider: Some("original".into()),
        model: "model-one".into(),
        temperature: Some(0.25),
        ..Default::default()
    };
    assert_eq!(providers::resolve(&settings, &ws.root).unwrap().temperature, Some(0.25));
    settings.provider = Some("automatic".into());
    assert_eq!(providers::resolve(&settings, &ws.root).unwrap().temperature, None);
    settings.base_url = "https://fixture.invalid/v1".into();
    settings.api_key = Some("fixture-fallback-key".into());
    providers::edit_catalog(&ws.root, |c| { c.remove("automatic"); Ok(()) }).await.unwrap();
    assert!(matches!(providers::resolve(&settings, &ws.root), Err(providers::ResolveError::UnknownProvider(n)) if n == "automatic"));
    settings.provider = Some("original".into());
    assert_eq!(providers::resolve(&settings, &ws.root).unwrap().temperature, Some(0.25));
}
