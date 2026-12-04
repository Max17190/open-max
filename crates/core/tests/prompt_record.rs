//! Separate test binary because it toggles process-global `tools::IMAGE_INPUT`.
#![allow(clippy::disallowed_methods)]
mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use common::TempWorkspace;
use open_max_core::prompt::{system_prompt_with_breakdown, MIN_AGENTS_MD_BYTES};
use open_max_core::registry::Registry;
use open_max_core::tools::IMAGE_INPUT;

const WRITE: &str = "OPENMAX_WRITE_PROMPT_RECORD";

fn record_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/built-in-prompt")
}

fn base_rules() -> String {
    let ws = TempWorkspace::bare("prompt-record");
    let (prompt, breakdown) = system_prompt_with_breakdown(&ws.root, &Registry::builtin_only(), MIN_AGENTS_MD_BYTES);
    let (name, len) = &breakdown.components[0];
    assert_eq!(name, "base rules");
    let root = ws.root.to_string_lossy();
    let base = &prompt[..*len];
    assert_eq!(base.matches(&*root).count(), 1, "{base}");
    base.replace(&*root, "{root}")
}

fn tools(images: bool) -> String {
    IMAGE_INPUT.store(images, Ordering::Relaxed);
    let wire = Registry::builtin_only().tool_schemas_wire().to_string();
    IMAGE_INPUT.store(false, Ordering::Relaxed);
    wire
}

#[test]
fn the_built_in_prompt_and_tools_match_their_committed_record() {
    let platform = if cfg!(target_os = "linux") { "linux" } else { "macos" };
    let built = [
        ("system.txt".to_string(), base_rules()),
        (format!("tools-{platform}.json"), tools(false)),
        (format!("tools-{platform}-image-input.json"), tools(true)),
    ];
    let dir = record_dir();
    if std::env::var_os(WRITE).is_some() {
        std::fs::create_dir_all(&dir).unwrap();
        for (file, bytes) in &built {
            std::fs::write(dir.join(file), bytes).unwrap();
        }
    }
    let stale: Vec<String> = built
        .iter()
        .filter_map(|(file, bytes)| {
            let recorded = std::fs::read_to_string(dir.join(file)).unwrap_or_default();
            (&recorded != bytes).then(|| format!("{file}: recorded {} bytes, built {} bytes:\n{bytes}", recorded.len(), bytes.len()))
        })
        .collect();
    assert!(
        stale.is_empty(),
        "the built-in prompt or tool schemas differ from their record in {}:\n{}\nIf the change is \
         deliberate, update the record in the same change with \
         `{WRITE}=1 cargo test -p open-max-core --test prompt_record` and commit it.",
        dir.display(),
        stale.join("\n"),
    );
}
