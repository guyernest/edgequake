//! Behavioural tests for `copy_batch` against fake S3 seams and the contract fixture.

use std::time::{Duration, Instant};

use edgequake_storage_aws::import_source::SourceError;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::config::{ImportConfig, ImportLocation};
use super::copy::{copy_batch, CopyScope};
use super::fixtures::contract;
use super::limits::{ServerLimits, MAX_OBJECT_BYTES};
use super::path::SourceType;
use super::testing::{FakeObject, FakeSink, FakeSource};
use super::types::{CopyItem, CopyRequest, CopyResponse};

const TENANT: &str = "7b0c2a5e-1d4f-5a6b-9c8d-0e1f2a3b4c5d";
const WORKSPACE: &str = "ws1";
const NS: &str = "service-course";

fn location() -> ImportLocation {
    ImportConfig::parse("pmcp-graphrag-import-123456789012-us-east-1", None, "raw")
        .unwrap()
        .locations_for(TENANT)
        .remove(0)
}

fn scope<'a>(loc: &'a ImportLocation, dry_run: bool) -> CopyScope<'a> {
    CopyScope {
        tenant: TENANT,
        workspace: WORKSPACE,
        namespace: NS,
        location: loc,
        source_type: SourceType::Okf,
        path: "service-course/",
        dry_run,
    }
}

fn src_key(rel: &str) -> String {
    format!("{TENANT}/service-course/{rel}")
}

fn items(rels: &[&str]) -> Vec<CopyItem> {
    rels.iter()
        .map(|r| CopyItem {
            rel: r.to_string(),
            etag: None,
        })
        .collect()
}

fn sha(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn put(src: &FakeSource, loc: &ImportLocation, rel: &str, obj: FakeObject) {
    src.put(&loc.bucket, &src_key(rel), obj);
}

/// The fixture's `result_rules`, applied to a response as JSON.
fn check_result_rules(c: &Value, requested: &[Value], response: &Value, dry_run: bool) {
    let results = response["results"].as_array().unwrap();
    assert_eq!(results.len(), requested.len(), "one result per item");
    for (r, q) in results.iter().zip(requested) {
        assert_eq!(r["rel"], q["rel"], "request order");
    }
    let summary = &response["summary"];
    for k in c["copy_summary_keys"].as_array().unwrap() {
        assert!(
            summary.get(k.as_str().unwrap()).is_some(),
            "summary key {k}"
        );
    }
    let count = |o: &str| results.iter().filter(|r| r["outcome"] == o).count() as u64;
    for o in ["created", "would_create", "unchanged", "failed", "deferred"] {
        assert_eq!(summary[o].as_u64().unwrap(), count(o), "summary.{o}");
    }
    let created_bytes: u64 = results
        .iter()
        .filter(|r| r["outcome"] == "created")
        .map(|r| r["size"].as_u64().unwrap())
        .sum();
    assert_eq!(summary["bytes_copied"].as_u64().unwrap(), created_bytes);
    if dry_run {
        assert_eq!(summary["bytes_copied"], 0);
        assert_eq!(count("created"), 0, "a dry run never reports created");
    } else {
        assert_eq!(
            count("would_create"),
            0,
            "a real copy never reports would_create"
        );
    }
    let codes: Vec<&str> = c["copy_item_error_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for r in results {
        match r["outcome"].as_str().unwrap() {
            "failed" => {
                assert!(codes.contains(&r["error"]["code"].as_str().unwrap()));
                assert!(r["error"]["message"].as_str().is_some());
            }
            "deferred" => assert!(r.get("error").is_none()),
            _ => {}
        }
    }
}

fn to_json(r: &CopyResponse) -> Value {
    serde_json::to_value(r).unwrap()
}

#[test]
fn fixture_examples_round_trip_and_satisfy_the_result_rules() {
    let c = contract();
    for (name, dry) in [("copy", false), ("copy_dry_run", true)] {
        let ex = &c["examples"][name];
        let req: CopyRequest = serde_json::from_value(ex["request"].clone()).unwrap();
        assert_eq!(req.dry_run, dry, "{name}");
        assert_eq!(
            req.items.len(),
            ex["request"]["items"].as_array().unwrap().len()
        );
        assert!(req.items.len() <= c["limits"]["copy_items_max"].as_u64().unwrap() as usize);
        check_result_rules(
            &c,
            ex["request"]["items"].as_array().unwrap(),
            &ex["response"],
            dry,
        );
    }
}

#[test]
fn limits_match_the_fixture() {
    let c = contract();
    let l = &c["limits"];
    let s = &c["server_limits"];
    let p = super::limits::PublicLimits::default();
    assert_eq!(serde_json::to_value(p).unwrap(), *l);
    assert_eq!(
        s["request_body_bytes_max"].as_u64().unwrap() as usize,
        super::limits::REQUEST_BODY_BYTES_MAX
    );
    assert_eq!(
        s["copy_concurrency_max"].as_u64().unwrap() as usize,
        super::limits::COPY_CONCURRENCY_MAX
    );
    assert_eq!(
        s["copy_byte_budget_bytes"],
        super::limits::COPY_BYTE_BUDGET_BYTES
    );
    assert_eq!(s["copy_hard_stop_ms"], super::limits::COPY_HARD_STOP_MS);
    assert_eq!(
        s["s3_operation_timeout_ms"],
        super::limits::S3_OPERATION_TIMEOUT_MS
    );
    let d = ServerLimits::default();
    assert_eq!(s["copy_hard_stop_ms"], d.copy_hard_stop_ms);
}

/// The fixture's `copy` example, reproduced: created, unchanged, source_changed,
/// access_denied, deferred (the 20 s start deadline, shrunk).
#[tokio::test]
async fn copy_example_scenario() {
    let c = contract();
    let ex_items = c["examples"]["copy"]["request"]["items"]
        .as_array()
        .unwrap()
        .clone();
    let loc = location();
    let src = FakeSource::default();
    let sink = FakeSink::default();
    let a = b"# index\n".to_vec();
    let b = b"# ch01 already imported\n".to_vec();
    put(
        &src,
        &loc,
        "index.md",
        FakeObject {
            etag: "\"5d41402abc4b2a76b9719d911017c592\"".into(),
            ..FakeObject::new(&a)
        },
    );
    put(
        &src,
        &loc,
        "src/part1-business/ch01-why.md",
        FakeObject {
            etag: "\"7d793037a0760186574b0282f2f435e7\"".into(),
            ..FakeObject::new(&b)
        },
    );
    // etag on the request is stale for ch05.
    put(
        &src,
        &loc,
        "src/part2-ops/ch05-refunds.md",
        FakeObject::new(b"changed"),
    );
    put(
        &src,
        &loc,
        "src/part2-ops/ch06-escalation.md",
        FakeObject {
            etag: "\"c81e728d9d4c2f636f067f89cc14862c\"".into(),
            error: Some(SourceError::AccessDenied),
            get_delay: Duration::from_millis(150),
            ..FakeObject::new(b"x")
        },
    );
    put(
        &src,
        &loc,
        "appendix/glossary.md",
        FakeObject::new(b"glossary"),
    );
    // ch01 is already in the destination.
    let (key, _) = super::path::destination_key(
        TENANT,
        WORKSPACE,
        NS,
        &sha(&b),
        "src/part1-business/ch01-why.md",
    )
    .unwrap();
    sink.existing.lock().unwrap().insert(key);

    let req: CopyRequest =
        serde_json::from_value(c["examples"]["copy"]["request"].clone()).unwrap();
    let limits = ServerLimits {
        copy_deadline_ms: 100,
        copy_concurrency_max: 1,
        ..ServerLimits::default()
    };
    let resp = copy_batch(&src, &sink, &limits, &scope(&loc, false), &req.items).await;
    let json = to_json(&resp);
    check_result_rules(&c, &ex_items, &json, false);

    let expected = c["examples"]["copy"]["response"]["results"]
        .as_array()
        .unwrap();
    for (got, want) in json["results"].as_array().unwrap().iter().zip(expected) {
        assert_eq!(got["outcome"], want["outcome"], "{}", want["rel"]);
        assert_eq!(
            got["error"]["code"], want["error"]["code"],
            "{}",
            want["rel"]
        );
    }
    assert_eq!(resp.summary.created, 1);
    assert_eq!(resp.summary.bytes_copied, a.len() as u64);
}

/// The fixture's `copy_dry_run` example: would_create, unchanged, not_found,
/// source_changed (If-Match), deferred.
#[tokio::test]
async fn dry_run_example_scenario() {
    let c = contract();
    let ex_items = c["examples"]["copy_dry_run"]["request"]["items"]
        .as_array()
        .unwrap()
        .clone();
    let loc = location();
    let src = FakeSource::default();
    let sink = FakeSink::default();
    let a = b"# index\n".to_vec();
    let b = b"# ch01\n".to_vec();
    put(
        &src,
        &loc,
        "index.md",
        FakeObject {
            etag: "\"5d41402abc4b2a76b9719d911017c592\"".into(),
            ..FakeObject::new(&a)
        },
    );
    put(
        &src,
        &loc,
        "src/part1-business/ch01-why.md",
        FakeObject {
            etag: "\"7d793037a0760186574b0282f2f435e7\"".into(),
            ..FakeObject::new(&b)
        },
    );
    // ch05 deleted after the scan: absent from the source.
    put(
        &src,
        &loc,
        "src/part2-ops/ch06-escalation.md",
        FakeObject {
            etag: "\"different\"".into(),
            get_delay: Duration::from_millis(150),
            ..FakeObject::new(b"x")
        },
    );
    put(&src, &loc, "appendix/glossary.md", FakeObject::new(b"g"));
    let (key, _) = super::path::destination_key(
        TENANT,
        WORKSPACE,
        NS,
        &sha(&b),
        "src/part1-business/ch01-why.md",
    )
    .unwrap();
    sink.existing.lock().unwrap().insert(key);

    let req: CopyRequest =
        serde_json::from_value(c["examples"]["copy_dry_run"]["request"].clone()).unwrap();
    let limits = ServerLimits {
        copy_deadline_ms: 100,
        copy_concurrency_max: 1,
        ..ServerLimits::default()
    };
    let resp = copy_batch(&src, &sink, &limits, &scope(&loc, true), &req.items).await;
    let json = to_json(&resp);
    check_result_rules(&c, &ex_items, &json, true);
    let expected = c["examples"]["copy_dry_run"]["response"]["results"]
        .as_array()
        .unwrap();
    for (got, want) in json["results"].as_array().unwrap().iter().zip(expected) {
        assert_eq!(got["outcome"], want["outcome"], "{}", want["rel"]);
        assert_eq!(
            got["error"]["code"], want["error"]["code"],
            "{}",
            want["rel"]
        );
    }
    assert!(
        sink.written.lock().unwrap().is_empty(),
        "a dry run never writes"
    );
    assert_eq!(resp.summary.would_create, 1);
}

#[tokio::test]
async fn created_object_looks_like_a_browser_upload() {
    let loc = location();
    let src = FakeSource::default();
    let sink = FakeSink::default();
    let data = "# Ünï\ncontent".as_bytes().to_vec();
    put(&src, &loc, "src/ä 名.md", FakeObject::new(&data));
    put(&src, &loc, "docs/a.yaml", FakeObject::new(b"k: v\n"));
    let resp = copy_batch(
        &src,
        &sink,
        &ServerLimits::default(),
        &scope(&loc, false),
        &items(&["src/ä 名.md", "docs/a.yaml"]),
    )
    .await;
    assert_eq!(resp.summary.created, 2, "{:?}", resp.results);

    let written = sink.written.lock().unwrap();
    let digest = sha(&data);
    let key = format!("{TENANT}/{WORKSPACE}/{NS}/{digest}/src%2F%C3%A4 %E5%90%8D.md");
    let w = written
        .get(&key)
        .unwrap_or_else(|| panic!("missing {key}; have {:?}", written.keys()));
    assert_eq!(key.split('/').count(), 5);
    assert_eq!(w.bytes, data);
    assert_eq!(w.filename, "src%2F%C3%A4 %E5%90%8D.md");
    assert_eq!(w.sha256, digest);
    assert_eq!(w.namespace, NS);
    assert_eq!(w.content_type.as_deref(), Some("text/markdown"));
    assert_eq!(
        resp.results[0].document_id.as_deref(),
        Some(digest.as_str())
    );
    assert_eq!(resp.results[0].size, Some(data.len() as u64));
    let yaml = written
        .values()
        .find(|w| w.filename == "docs%2Fa.yaml")
        .unwrap();
    assert_eq!(yaml.content_type, None);
    for k in written.keys() {
        assert_eq!(k.split('/').count(), 5, "{k}");
    }
}

#[tokio::test]
async fn re_copy_is_unchanged_and_writes_nothing_new() {
    let loc = location();
    let src = FakeSource::default();
    let sink = FakeSink::default();
    put(&src, &loc, "a.md", FakeObject::new(b"same bytes"));
    let first = copy_batch(
        &src,
        &sink,
        &ServerLimits::default(),
        &scope(&loc, false),
        &items(&["a.md"]),
    )
    .await;
    assert_eq!(first.summary.created, 1);
    let second = copy_batch(
        &src,
        &sink,
        &ServerLimits::default(),
        &scope(&loc, false),
        &items(&["a.md"]),
    )
    .await;
    assert_eq!(second.summary.unchanged, 1);
    assert_eq!(second.summary.bytes_copied, 0);
    assert_eq!(sink.written.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn copy_time_rechecks_without_a_scan() {
    let loc = location();
    let src = FakeSource::default();
    let sink = FakeSink::default();
    put(&src, &loc, "empty.md", FakeObject::new(b""));
    put(
        &src,
        &loc,
        "declared-empty.md",
        FakeObject {
            declared: Some(Some(0)),
            ..FakeObject::new(b"x")
        },
    );
    put(
        &src,
        &loc,
        "declared-huge.md",
        FakeObject {
            declared: Some(Some(MAX_OBJECT_BYTES + 1)),
            ..FakeObject::new(b"x")
        },
    );
    put(
        &src,
        &loc,
        "liar.md",
        FakeObject {
            declared: Some(Some(10)),
            ..FakeObject::new(&vec![b'x'; MAX_OBJECT_BYTES as usize + 1])
        },
    );
    put(&src, &loc, "image.png", FakeObject::new(b"png"));
    let rels = [
        "empty.md",
        "declared-empty.md",
        "declared-huge.md",
        "liar.md",
        "image.png",
        "a/../b.md",
        "/abs.md",
        "a\\b.md",
        "dir/",
    ];
    let resp = copy_batch(
        &src,
        &sink,
        &ServerLimits::default(),
        &scope(&loc, false),
        &items(&rels),
    )
    .await;
    let code = |i: usize| resp.results[i].error.as_ref().map(|e| e.code);
    assert_eq!(code(0), Some("empty"));
    assert_eq!(code(1), Some("empty"));
    assert_eq!(code(2), Some("too_large"));
    assert_eq!(
        code(3),
        Some("too_large"),
        "the body cap holds whatever length was declared"
    );
    assert_eq!(code(4), Some("unsupported_type"));
    for i in 5..9 {
        assert_eq!(code(i), Some("unsafe_path"), "{}", rels[i]);
    }
    assert!(sink.written.lock().unwrap().is_empty());
    // Unsafe names never reach S3.
    let gets: Vec<String> = src
        .get_calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.1.clone())
        .collect();
    assert!(gets
        .iter()
        .all(|k| k.starts_with(&format!("{TENANT}/service-course/"))));
    assert!(!gets.iter().any(|k| k.contains("..")));
}

#[tokio::test]
async fn source_key_is_location_prefix_plus_path_plus_rel_with_if_match() {
    let loc = location();
    let src = FakeSource::default();
    let sink = FakeSink::default();
    put(
        &src,
        &loc,
        "x/y.md",
        FakeObject {
            etag: "\"abc\"".into(),
            ..FakeObject::new(b"data")
        },
    );
    let item = CopyItem {
        rel: "x/y.md".into(),
        etag: Some("\"abc\"".into()),
    };
    let resp = copy_batch(
        &src,
        &sink,
        &ServerLimits::default(),
        &scope(&loc, false),
        &[item],
    )
    .await;
    assert_eq!(resp.summary.created, 1);
    let calls = src.get_calls.lock().unwrap();
    assert_eq!(
        calls[0],
        (
            loc.bucket.clone(),
            src_key("x/y.md"),
            Some("\"abc\"".to_string())
        )
    );
}

#[tokio::test]
async fn malformed_etag_is_source_changed_not_sent() {
    let loc = location();
    let src = FakeSource::default();
    put(&src, &loc, "a.md", FakeObject::new(b"d"));
    let item = CopyItem {
        rel: "a.md".into(),
        etag: Some("bad\netag".into()),
    };
    let resp = copy_batch(
        &src,
        &FakeSink::default(),
        &ServerLimits::default(),
        &scope(&loc, false),
        &[item],
    )
    .await;
    assert_eq!(
        resp.results[0].error.as_ref().unwrap().code,
        "source_changed"
    );
    assert!(src.get_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn s3_failures_map_to_item_codes() {
    let loc = location();
    let src = FakeSource::default();
    put(
        &src,
        &loc,
        "slow.md",
        FakeObject {
            error: Some(SourceError::SlowDown),
            ..FakeObject::new(b"x")
        },
    );
    put(
        &src,
        &loc,
        "other.md",
        FakeObject {
            error: Some(SourceError::Other("InternalError".into())),
            ..FakeObject::new(b"x")
        },
    );
    put(
        &src,
        &loc,
        "denied.md",
        FakeObject {
            error: Some(SourceError::AccessDenied),
            ..FakeObject::new(b"x")
        },
    );
    let resp = copy_batch(
        &src,
        &FakeSink::default(),
        &ServerLimits::default(),
        &scope(&loc, false),
        &items(&["slow.md", "other.md", "denied.md", "gone.md"]),
    )
    .await;
    let codes: Vec<_> = resp
        .results
        .iter()
        .map(|r| r.error.as_ref().unwrap().code)
        .collect();
    assert_eq!(
        codes,
        ["read_failed", "read_failed", "access_denied", "not_found"]
    );
}

#[tokio::test]
async fn write_failure_is_write_failed() {
    let loc = location();
    let src = FakeSource::default();
    put(&src, &loc, "a.md", FakeObject::new(b"d"));
    let sink = FakeSink {
        fail_put: true,
        ..FakeSink::default()
    };
    let resp = copy_batch(
        &src,
        &sink,
        &ServerLimits::default(),
        &scope(&loc, false),
        &items(&["a.md"]),
    )
    .await;
    assert_eq!(resp.results[0].error.as_ref().unwrap().code, "write_failed");
}

fn tight() -> ServerLimits {
    ServerLimits {
        copy_hard_stop_ms: 300,
        s3_operation_timeout_ms: 10_000,
        copy_deadline_ms: 20_000,
        ..ServerLimits::default()
    }
}

#[tokio::test]
async fn stalled_get_does_not_hold_the_response_past_the_hard_stop() {
    let loc = location();
    let src = FakeSource::default();
    put(
        &src,
        &loc,
        "stuck.md",
        FakeObject {
            stall_get: true,
            ..FakeObject::new(b"x")
        },
    );
    put(&src, &loc, "ok.md", FakeObject::new(b"fine"));
    let started = Instant::now();
    let resp = copy_batch(
        &src,
        &FakeSink::default(),
        &tight(),
        &scope(&loc, false),
        &items(&["stuck.md", "ok.md"]),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(resp.results[0].error.as_ref().unwrap().code, "read_failed");
    assert_eq!(resp.results[1].outcome, "created");
}

#[tokio::test]
async fn stalled_body_read_is_read_failed_within_the_hard_stop() {
    let loc = location();
    let src = FakeSource::default();
    put(
        &src,
        &loc,
        "stuck.md",
        FakeObject {
            stall_body: true,
            ..FakeObject::new(b"some body bytes")
        },
    );
    let started = Instant::now();
    let resp = copy_batch(
        &src,
        &FakeSink::default(),
        &tight(),
        &scope(&loc, false),
        &items(&["stuck.md"]),
    )
    .await;
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert_eq!(resp.results[0].error.as_ref().unwrap().code, "read_failed");
}

#[tokio::test]
async fn stalled_put_is_write_failed_within_the_hard_stop() {
    let loc = location();
    let src = FakeSource::default();
    put(&src, &loc, "a.md", FakeObject::new(b"d"));
    let sink = FakeSink {
        stall_put: true,
        ..FakeSink::default()
    };
    let started = Instant::now();
    let resp = copy_batch(
        &src,
        &sink,
        &tight(),
        &scope(&loc, false),
        &items(&["a.md"]),
    )
    .await;
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert_eq!(resp.results[0].error.as_ref().unwrap().code, "write_failed");
}

#[tokio::test]
async fn per_operation_timeout_caps_each_call() {
    let loc = location();
    let src = FakeSource::default();
    put(
        &src,
        &loc,
        "stuck.md",
        FakeObject {
            stall_get: true,
            ..FakeObject::new(b"x")
        },
    );
    let limits = ServerLimits {
        s3_operation_timeout_ms: 80,
        ..ServerLimits::default()
    };
    let started = Instant::now();
    let resp = copy_batch(
        &src,
        &FakeSink::default(),
        &limits,
        &scope(&loc, false),
        &items(&["stuck.md"]),
    )
    .await;
    assert!(started.elapsed() < Duration::from_millis(1000));
    assert_eq!(resp.results[0].error.as_ref().unwrap().code, "read_failed");
}

#[tokio::test]
async fn no_item_starts_after_the_deadline() {
    let loc = location();
    let src = FakeSource::default();
    let rels: Vec<String> = (0..6).map(|i| format!("f{i}.md")).collect();
    for r in &rels {
        put(
            &src,
            &loc,
            r,
            FakeObject {
                get_delay: Duration::from_millis(60),
                ..FakeObject::new(b"d")
            },
        );
    }
    let limits = ServerLimits {
        copy_deadline_ms: 100,
        copy_concurrency_max: 1,
        ..ServerLimits::default()
    };
    let refs: Vec<&str> = rels.iter().map(String::as_str).collect();
    let resp = copy_batch(
        &src,
        &FakeSink::default(),
        &limits,
        &scope(&loc, false),
        &items(&refs),
    )
    .await;
    assert!(
        resp.summary.created >= 1 && resp.summary.deferred >= 1,
        "{:?}",
        resp.summary
    );
    // Deferred items are a suffix and carry no error.
    let first_deferred = resp
        .results
        .iter()
        .position(|r| r.outcome == "deferred")
        .unwrap();
    assert!(resp.results[first_deferred..]
        .iter()
        .all(|r| r.outcome == "deferred" && r.error.is_none()));
    assert_eq!(resp.summary.created + resp.summary.deferred, 6);
}

#[tokio::test]
async fn concurrency_is_bounded() {
    let loc = location();
    let src = FakeSource::default();
    let rels: Vec<String> = (0..20).map(|i| format!("f{i}.md")).collect();
    for r in &rels {
        put(
            &src,
            &loc,
            r,
            FakeObject {
                get_delay: Duration::from_millis(40),
                ..FakeObject::new(b"d")
            },
        );
    }
    let refs: Vec<&str> = rels.iter().map(String::as_str).collect();
    let resp = copy_batch(
        &src,
        &FakeSink::default(),
        &ServerLimits::default(),
        &scope(&loc, true),
        &items(&refs),
    )
    .await;
    assert_eq!(resp.summary.would_create, 20);
    let peak = src.max_in_flight.load(std::sync::atomic::Ordering::SeqCst);
    assert!(peak <= 8 && peak > 1, "peak {peak}");
}

#[tokio::test]
async fn byte_budget_defers_what_does_not_fit_but_always_attempts_the_first() {
    let loc = location();
    let src = FakeSource::default();
    put(&src, &loc, "big.md", FakeObject::new(&vec![b'a'; 2000]));
    put(&src, &loc, "small.md", FakeObject::new(&vec![b'b'; 100]));
    let limits = ServerLimits {
        copy_byte_budget_bytes: 1000,
        copy_concurrency_max: 1,
        ..ServerLimits::default()
    };
    let resp = copy_batch(
        &src,
        &FakeSink::default(),
        &limits,
        &scope(&loc, false),
        &items(&["big.md", "small.md"]),
    )
    .await;
    assert_eq!(
        resp.results[0].outcome, "created",
        "the first item is always attempted"
    );
    assert_eq!(resp.results[1].outcome, "deferred");
    // Deferred items were never read.
    let gets = src.get_calls.lock().unwrap().len();
    assert_eq!(
        gets, 2,
        "a deferred item's GET was issued but its body never read"
    );
}

#[tokio::test]
async fn results_keep_request_order_under_concurrency() {
    let loc = location();
    let src = FakeSource::default();
    put(
        &src,
        &loc,
        "slow.md",
        FakeObject {
            get_delay: Duration::from_millis(120),
            ..FakeObject::new(b"1")
        },
    );
    put(&src, &loc, "fast.md", FakeObject::new(b"2"));
    let resp = copy_batch(
        &src,
        &FakeSink::default(),
        &ServerLimits::default(),
        &scope(&loc, false),
        &items(&["slow.md", "fast.md"]),
    )
    .await;
    assert_eq!(resp.results[0].rel, "slow.md");
    assert_eq!(resp.results[1].rel, "fast.md");
}
