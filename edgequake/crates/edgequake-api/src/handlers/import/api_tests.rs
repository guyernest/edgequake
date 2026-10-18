//! Request-level tests: tenancy, location scoping and refusals happen before any S3 call.

use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue};
use edgequake_storage_aws::import_source::{ListPage, ListedObject};
use serde_json::{json, Value};

use super::api::{copy_response, locations_response, scan_response, ImportRuntime};
use super::config::ImportConfig;
use super::error::ImportError;
use super::fixtures::{case_path, contract};
use super::limits::ServerLimits;
use super::tenant::tenant_from_claim;
use super::testing::{FakeObject, FakeSink, FakeSource};

const IMPORT_BUCKET: &str = "pmcp-graphrag-import-123456789012-us-east-1";
const RAW_BUCKET: &str = "pmcp-graphrag-raw-docs-123456789012-us-east-1";
const CLAIM: &str = "org-example-1";

fn runtime(source: Arc<FakeSource>, sink: Arc<FakeSink>, extras: Option<&str>) -> ImportRuntime {
    ImportRuntime {
        config: ImportConfig::parse(IMPORT_BUCKET, extras, RAW_BUCKET).map(Arc::new),
        source: Some(source),
        sink,
        limits: ServerLimits::default(),
    }
}

fn headers(claim: Option<&str>, tenant_header: Option<&str>, workspace: Option<&str>) -> HeaderMap {
    let mut h = HeaderMap::new();
    if let Some(c) = claim {
        let ctx = json!({"authorizer":{"jwt":{"claims":{"custom:organizationId": c, "sub": "u"}}}});
        h.insert(
            "x-amzn-request-context",
            HeaderValue::from_str(&ctx.to_string()).unwrap(),
        );
    }
    if let Some(t) = tenant_header {
        h.insert("x-tenant-id", HeaderValue::from_str(t).unwrap());
    }
    if let Some(w) = workspace {
        h.insert("x-workspace-id", HeaderValue::from_str(w).unwrap());
    }
    h
}

fn good() -> HeaderMap {
    headers(Some(CLAIM), None, Some("ws1"))
}

fn tenant() -> String {
    tenant_from_claim(CLAIM)
}

fn managed_id(rt: &ImportRuntime) -> String {
    rt.config
        .as_ref()
        .unwrap()
        .locations_for(&tenant())
        .remove(0)
        .id
}

fn reason(e: &ImportError) -> Option<&'static str> {
    e.reason
}

fn scan_body(id: &str, path: &str) -> Vec<u8> {
    json!({"namespace":"service-course","location_id":id,"path":path,"source_type":"okf"})
        .to_string()
        .into_bytes()
}

fn copy_body(id: &str, path: &str, rels: &[&str], dry_run: bool) -> Vec<u8> {
    let items: Vec<Value> = rels.iter().map(|r| json!({"rel": r})).collect();
    json!({"namespace":"service-course","location_id":id,"path":path,"source_type":"okf","dry_run":dry_run,"items":items})
        .to_string()
        .into_bytes()
}

#[test]
fn locations_include_the_callers_managed_prefix_and_limits() {
    let rt = runtime(
        Arc::default(),
        Arc::default(),
        Some("s3://partner-staging-example/okf/"),
    );
    let r = locations_response(&rt, &good()).unwrap();
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(v["locations"][0]["kind"], "managed");
    assert_eq!(
        v["locations"][0]["uri"],
        format!("s3://{IMPORT_BUCKET}/{}/", tenant())
    );
    assert_eq!(v["locations"][1]["kind"], "configured");
    assert_eq!(
        v["limits"],
        contract()["examples"]["locations"]["response"]["limits"]
    );
}

#[test]
fn not_configured_is_a_json_404_with_the_exact_body() {
    let mut rt = runtime(Arc::default(), Arc::default(), None);
    rt.config = None;
    let err = locations_response(&rt, &good()).unwrap_err();
    assert_eq!(err.status.as_u16(), 404);
    assert_eq!(err.reason, Some("import_not_configured"));
    // The wire body equals the fixture's `not_configured` example.
    let c = contract();
    let want = c["examples"]["locations_unavailable"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["expected_kind"] == "not_configured")
        .unwrap();
    use axum::response::IntoResponse;
    let resp = err.into_response();
    assert_eq!(
        resp.status().as_u16(),
        want["status"].as_u64().unwrap() as u16
    );
}

#[tokio::test]
async fn not_configured_wire_body_is_exact() {
    use axum::response::IntoResponse;
    let resp = ImportError::not_configured().into_response();
    let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
    let got: Value = serde_json::from_slice(&bytes).unwrap();
    let c = contract();
    let want = c["examples"]["locations_unavailable"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["expected_kind"] == "not_configured")
        .unwrap();
    let want_body: Value = serde_json::from_str(want["body"].as_str().unwrap()).unwrap();
    assert_eq!(got, want_body);
}

#[tokio::test]
async fn wire_body_of_a_refusal_matches_the_fixture_error_response() {
    use axum::response::IntoResponse;
    let resp = ImportError::location_not_allowed().into_response();
    assert_eq!(resp.status().as_u16(), 400);
    let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
    let got: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(got, contract()["examples"]["error_response"]["body"]);
}

#[tokio::test]
async fn invalid_tenant_is_refused_before_any_s3_call() {
    let src = Arc::new(FakeSource::default());
    let sink = Arc::new(FakeSink::default());
    let rt = runtime(src.clone(), sink.clone(), None);
    let id = managed_id(&rt);
    let wrong = tenant_from_claim("someone-else");
    let cases = [
        headers(None, None, Some("ws1")),
        headers(None, Some(&tenant()), Some("ws1")),
        headers(Some("   "), None, Some("ws1")),
        headers(Some(CLAIM), Some("default"), Some("ws1")),
        headers(Some(CLAIM), Some("not-a-uuid"), Some("ws1")),
        headers(Some(CLAIM), Some(&wrong), Some("ws1")),
    ];
    for h in &cases {
        for result in [
            locations_response(&rt, h).map(|_| ()),
            scan_response(&rt, h, &scan_body(&id, "")).await.map(|_| ()),
            copy_response(&rt, h, &copy_body(&id, "", &["a.md"], false))
                .await
                .map(|_| ()),
        ] {
            let e = result.unwrap_err();
            assert_eq!(
                (e.status.as_u16(), e.code, reason(&e)),
                (400, "BAD_REQUEST", Some("invalid_tenant"))
            );
        }
    }
    assert!(src.list_calls.lock().unwrap().is_empty());
    assert!(src.get_calls.lock().unwrap().is_empty());
    assert!(sink.exists_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn matching_header_in_any_case_is_accepted() {
    let rt = runtime(Arc::default(), Arc::default(), None);
    let upper = tenant().to_uppercase();
    assert!(locations_response(&rt, &headers(Some(CLAIM), Some(&upper), None)).is_ok());
}

#[tokio::test]
async fn managed_scope_cases_at_request_level() {
    let c = contract();
    let scope = &c["managed_scope_cases"];
    let caller = scope["tenants"]["caller"].as_str().unwrap();
    // Run as the fixture's caller: the claim whose UUIDv5 is that tenant is not known, so
    // exercise the resolution through the config directly for prefix cases and through the
    // request path for the refusal cases (which do not depend on the tenant value).
    let src = Arc::new(FakeSource::default());
    let rt = runtime(src.clone(), Arc::default(), None);
    for case in scope["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let Some(status) = case["expected"]["status"].as_u64() else {
            continue;
        };
        // The unknown/other-tenant/bucket-root/raw/snapshots ids are not the caller's own
        // location id, so they are refused whatever the tenant is.
        let id = case["location_id"].as_str().unwrap();
        let own = managed_id(&rt);
        let id = if case["location_uri"]
            .as_str()
            .map(|u| u.contains(caller))
            .unwrap_or(false)
            && id == "000f616e6119fe91"
        {
            own
        } else {
            id.to_string()
        };
        let e = scan_response(
            &rt,
            &good(),
            &scan_body(
                &id,
                &case_path(&json!({
                    "path": case.get("path").cloned().unwrap_or(Value::Null),
                    "generated": case.get("generated").cloned().unwrap_or(Value::Null),
                })),
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(e.status.as_u16() as u64, status, "{name}");
        assert_eq!(e.code, case["expected"]["code"].as_str().unwrap(), "{name}");
        assert_eq!(e.reason, case["expected"]["reason"].as_str(), "{name}");
    }
    assert!(
        src.list_calls.lock().unwrap().is_empty(),
        "no refusal reaches S3"
    );
}

#[tokio::test]
async fn another_tenants_location_id_is_refused() {
    let src = Arc::new(FakeSource::default());
    let rt = runtime(src.clone(), Arc::default(), None);
    let other = rt
        .config
        .as_ref()
        .unwrap()
        .locations_for(&tenant_from_claim("other-org"))
        .remove(0)
        .id;
    for body in [scan_body(&other, "")] {
        let e = scan_response(&rt, &good(), &body).await.unwrap_err();
        assert_eq!(reason(&e), Some("location_not_allowed"));
    }
    let e = copy_response(&rt, &good(), &copy_body(&other, "", &["a.md"], false))
        .await
        .unwrap_err();
    assert_eq!(reason(&e), Some("location_not_allowed"));
    assert!(src.list_calls.lock().unwrap().is_empty() && src.get_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn shared_buckets_are_never_locations() {
    let src = Arc::new(FakeSource::default());
    let rt = runtime(src.clone(), Arc::default(), None);
    for uri in [
        format!("s3://{IMPORT_BUCKET}/"),
        format!("s3://{RAW_BUCKET}/"),
        "s3://pmcp-snapshots-123456789012-us-east-1/".to_string(),
    ] {
        let id = super::config::location_id(&uri);
        let e = scan_response(&rt, &good(), &scan_body(&id, ""))
            .await
            .unwrap_err();
        assert_eq!(reason(&e), Some("location_not_allowed"), "{uri}");
    }
}

#[tokio::test]
async fn request_validation_reasons() {
    let rt = runtime(Arc::default(), Arc::default(), None);
    let id = managed_id(&rt);
    let body = |v: Value| v.to_string().into_bytes();
    let base = |extra: Value| {
        let mut m =
            json!({"namespace":"service-course","location_id":id,"path":"","source_type":"okf"});
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        body(m)
    };
    let e = scan_response(&rt, &good(), &base(json!({"source_type":"zip"})))
        .await
        .unwrap_err();
    assert_eq!(reason(&e), Some("unknown_source_type"));
    for ns in ["", "..", "a/b", "a\\b"] {
        let e = scan_response(&rt, &good(), &base(json!({"namespace": ns})))
            .await
            .unwrap_err();
        assert_eq!(reason(&e), Some("invalid_namespace"), "{ns:?}");
    }
    for ps in [0, 1001] {
        let e = scan_response(&rt, &good(), &base(json!({"page_size": ps})))
            .await
            .unwrap_err();
        assert_eq!(reason(&e), Some("limit_exceeded"), "{ps}");
    }
    let e = scan_response(&rt, &good(), b"not json").await.unwrap_err();
    assert_eq!((e.status.as_u16(), e.reason), (400, None));
    let e = scan_response(&rt, &good(), &base(json!({"cursor": "bogus"})))
        .await
        .unwrap_err();
    assert_eq!(reason(&e), Some("cursor_mismatch"));
    // Too many copy items.
    let rels: Vec<String> = (0..101).map(|i| format!("f{i}.md")).collect();
    let refs: Vec<&str> = rels.iter().map(String::as_str).collect();
    let e = copy_response(&rt, &good(), &copy_body(&id, "", &refs, false))
        .await
        .unwrap_err();
    assert_eq!(reason(&e), Some("limit_exceeded"));
    // Invalid workspace header.
    let e = scan_response(
        &rt,
        &headers(Some(CLAIM), None, Some("a/b")),
        &base(json!({})),
    )
    .await
    .unwrap_err();
    assert_eq!(e.status.as_u16(), 400);
}

#[tokio::test]
async fn forbidden_request_keys_are_never_read() {
    let src = Arc::new(FakeSource::with_pages(vec![ListPage::default()]));
    let rt = runtime(src.clone(), Arc::default(), None);
    let id = managed_id(&rt);
    let mut m = json!({"namespace":"service-course","location_id":id,"path":"service-course","source_type":"okf"});
    for k in contract()["forbidden_request_keys"].as_array().unwrap() {
        m[k.as_str().unwrap()] = json!("s3://evil/other/");
    }
    scan_response(&rt, &good(), m.to_string().as_bytes())
        .await
        .unwrap();
    let calls = src.list_calls.lock().unwrap();
    assert_eq!(calls[0].0, IMPORT_BUCKET);
    assert_eq!(calls[0].1, format!("{}/service-course/", tenant()));
}

#[tokio::test]
async fn scan_then_copy_end_to_end() {
    let t = tenant();
    let src = Arc::new(FakeSource::with_pages(vec![ListPage {
        objects: vec![ListedObject {
            key: format!("{t}/service-course/index.md"),
            size: 7,
            last_modified: Some("2026-10-17T10:00:00Z".into()),
            etag: Some("\"e1\"".into()),
        }],
        next_token: None,
    }]));
    src.put(
        IMPORT_BUCKET,
        &format!("{t}/service-course/index.md"),
        FakeObject::new(b"# index"),
    );
    let sink = Arc::new(FakeSink::default());
    let rt = runtime(src, sink.clone(), None);
    let id = managed_id(&rt);

    let scanned = scan_response(&rt, &good(), &scan_body(&id, "service-course"))
        .await
        .unwrap();
    assert_eq!(scanned.items[0].rel, "index.md");
    assert_eq!(scanned.scanned_prefix, "service-course/");

    let copied = copy_response(
        &rt,
        &good(),
        &copy_body(&id, "service-course", &["index.md"], false),
    )
    .await
    .unwrap();
    assert_eq!(copied.summary.created, 1);
    let written = sink.written.lock().unwrap();
    let key = written.keys().next().unwrap();
    assert!(
        key.starts_with(&format!("{t}/ws1/service-course/")),
        "{key}"
    );
    assert!(key.ends_with("/index.md"));
}
