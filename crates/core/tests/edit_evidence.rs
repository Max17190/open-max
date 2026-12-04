#![allow(clippy::disallowed_methods)]
mod common;

use std::path::Path;
use std::sync::Arc;

use common::TempWorkspace;
use open_max_core::state::CancelToken;
use open_max_core::tools::{execute, OutputCaps, ToolOutcome};
use serde_json::json;

async fn edit(root: &Path, old: &str, new: &str) -> ToolOutcome {
    execute("edit_file", &json!({"path": "report.rs", "old_string": old, "new_string": new}), root, root, OutputCaps::default(), Arc::new(CancelToken::default())).await
}

#[tokio::test]
async fn a_multiline_edit_miss_shows_the_changed_line_for_a_direct_retry() {
    let ws = TempWorkspace::bare("edit-evidence");
    let file = ws.root.join("report.rs");
    let original = "struct Report {\n    baseline: usize,\n    observed: usize,\n}\n";
    std::fs::write(&file, original).unwrap();
    let miss = edit(&ws.root, "struct Report {\n    baseline: usize,\n    expected: usize,\n}", "struct Summary {}").await;
    assert!(!miss.ok, "{}", miss.output);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    let exact_line = miss.output.lines().find_map(|l| l.strip_prefix("3 ")).unwrap_or_else(|| panic!("expected actual line: {}", miss.output));
    let retry = edit(&ws.root, exact_line, "    measured: usize,").await;
    assert!(retry.ok, "{}", retry.output);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original.replace("observed", "measured"));
}

#[tokio::test]
async fn edit_miss_evidence_is_bounded_and_requires_a_unique_anchor() {
    let ws = TempWorkspace::bare("edit-evidence");
    let file = ws.root.join("report.rs");
    let long_line = format!(" {}\n", "é".repeat(1_000));
    let original = format!("struct Report {{\n{}omitted line\n}}\n", long_line.repeat(3));
    let stale = "struct Report {\n    expected: usize,\n}";
    std::fs::write(&file, &original).unwrap();
    let miss = edit(&ws.root, stale, "struct Summary {}").await;
    assert!(!miss.ok && miss.output.starts_with("old_string not found. First difference at line 2."), "{}", miss.output);
    assert_eq!(miss.output.matches("[line clipped;").count(), 3);
    assert!(miss.output.len() < 1_700 && !miss.output.contains("omitted line"), "{}", miss.output.len());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);

    for duplicate in [original.repeat(2), format!("{original}pub {original}")] {
        std::fs::write(&file, &duplicate).unwrap();
        let miss = edit(&ws.root, stale, "struct Summary {}").await;
        assert!(!miss.ok && miss.output.contains("Closest match is at line 1"), "{}", miss.output);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), duplicate);
    }
}
