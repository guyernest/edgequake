//! Test-only access to the shared contract and codec fixtures.
//!
//! `GRAPHRAG_FIXTURES_DIR` points at the canonical pmcp-run copy
//! (`built-in/graph-rag/docs/architecture/fixtures`); without it the vendored copy under
//! `crates/edgequake-api/tests/fixtures/` is read. Either way the tests read the JSON
//! files themselves, never a transcription of them.

use serde_json::Value;

fn load(name: &str) -> Value {
    let dir = std::env::var("GRAPHRAG_FIXTURES_DIR")
        .unwrap_or_else(|_| format!("{}/tests/fixtures", env!("CARGO_MANIFEST_DIR")));
    let raw = std::fs::read_to_string(format!("{dir}/{name}"))
        .unwrap_or_else(|e| panic!("fixture {name} unreadable in {dir}: {e}"));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("fixture {name} is not JSON: {e}"))
}

/// `graphrag-source-import-contract.json`.
pub fn contract() -> Value {
    load("graphrag-source-import-contract.json")
}

/// `relative-path-codec.json`.
pub fn codec() -> Value {
    load("relative-path-codec.json")
}

/// A fixture case's path: `path`, or `generated: {repeat, times}` expanded.
pub fn case_path(case: &Value) -> String {
    if let Some(p) = case.get("path").and_then(Value::as_str) {
        return p.to_string();
    }
    let g = &case["generated"];
    g["repeat"]
        .as_str()
        .unwrap()
        .repeat(g["times"].as_u64().unwrap() as usize)
}
