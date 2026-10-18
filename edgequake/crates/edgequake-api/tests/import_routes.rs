//! Router-level checks for the S3 import routes (phase 55.1.1): registration in both router
//! scopes, the exact not-configured answer and the route-level 256 KiB body limit.
//!
//! The environment is cleared first, so the routes answer as on an environment without
//! `GRAPHRAG_IMPORT_BUCKET`.

mod common;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::Value;
use serial_test::serial;
use tower::ServiceExt;

fn clear_import_env() {
    for k in ["GRAPHRAG_IMPORT_BUCKET", "GRAPHRAG_IMPORT_EXTRA_LOCATIONS"] {
        std::env::remove_var(k);
    }
}

fn fixture() -> Value {
    let dir = std::env::var("GRAPHRAG_FIXTURES_DIR")
        .unwrap_or_else(|_| format!("{}/tests/fixtures", env!("CARGO_MANIFEST_DIR")));
    let raw =
        std::fs::read_to_string(format!("{dir}/graphrag-source-import-contract.json")).unwrap();
    serde_json::from_str(&raw).unwrap()
}

async fn send(method: &str, uri: &str, body: Vec<u8>) -> (StatusCode, Vec<u8>) {
    let app = common::create_test_app();
    let resp = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("Content-Type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, bytes)
}

const ROUTES: [(&str, &str); 3] = [
    ("GET", "documents/import/locations"),
    ("POST", "documents/import/scan"),
    ("POST", "documents/import/copy"),
];

/// Both router scopes: `/api/v1/...` and `/api/v1/ns/{namespace}/...`.
fn scopes() -> [&'static str; 2] {
    ["/api/v1/", "/api/v1/ns/service-course/"]
}

#[tokio::test]
#[serial]
async fn not_configured_answers_the_exact_json_404_on_every_route_in_both_scopes() {
    clear_import_env();
    let want = fixture()["examples"]["locations_unavailable"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["expected_kind"] == "not_configured")
        .unwrap()["body"]
        .as_str()
        .unwrap()
        .to_string();
    let want: Value = serde_json::from_str(&want).unwrap();
    for scope in scopes() {
        for (method, route) in ROUTES {
            let (status, body) = send(method, &format!("{scope}{route}"), b"{}".to_vec()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {scope}{route}");
            let got: Value = serde_json::from_slice(&body).unwrap_or_else(|_| {
                panic!("{method} {scope}{route}: empty or non-JSON body {body:?}")
            });
            assert_eq!(got, want, "{method} {scope}{route}");
        }
    }
}

#[tokio::test]
#[serial]
async fn body_over_256_kib_is_refused_before_deserialisation() {
    clear_import_env();
    let big = vec![b'x'; 256 * 1024 + 1];
    for scope in scopes() {
        for route in ["documents/import/scan", "documents/import/copy"] {
            let (status, _) = send("POST", &format!("{scope}{route}"), big.clone()).await;
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{scope}{route}");
        }
    }
}

#[tokio::test]
#[serial]
async fn body_within_256_kib_passes_the_limit() {
    clear_import_env();
    // A full batch is ~110 KiB; 200 KiB of padding must still reach the handler (404 JSON).
    let json = format!(r#"{{"pad":"{}"}}"#, "x".repeat(200 * 1024));
    let (status, body) = send("POST", "/api/v1/documents/import/copy", json.into_bytes()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["details"]["reason"], "import_not_configured");
}

#[tokio::test]
#[serial]
async fn presign_route_is_unaffected_by_the_import_body_limit() {
    clear_import_env();
    // The import limit is route-level: a 300 KiB body to presign is not a 413.
    let json = format!(r#"{{"pad":"{}"}}"#, "x".repeat(300 * 1024));
    let (status, _) = send("POST", "/api/v1/documents/presign", json.into_bytes()).await;
    assert_ne!(status, StatusCode::PAYLOAD_TOO_LARGE);
}
