//! `POST /documents/import/copy`: copy a batch of source objects into the instance's
//! raw-docs prefix, idempotently. `dry_run` runs every step except the write.
//!
//! Per item: re-check `rel`, compose the source key, GET (with `If-Match` when an etag was
//! supplied), refuse on declared size, stream into SHA-256 under a hard byte cap, derive the
//! destination key, dedup with a HEAD, then PUT. Never S3 `CopyObject`: the key needs a
//! content hash S3 does not hold, and a COPY would carry the source's metadata.
//!
//! Budgets: no item STARTS after `copy_deadline_ms`; every S3 operation runs under
//! `min(s3_operation_timeout_ms, time left before copy_hard_stop_ms)`; at most
//! `copy_concurrency_max` items run at once; `copy_byte_budget_bytes` is reserved from each
//! item's `Content-Length` before its body is read and held for the rest of the call.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use edgequake_storage_aws::import_source::{ImportSource, SourceError};
use futures::{stream, StreamExt};
use sha2::{Digest, Sha256};

use super::config::ImportLocation;
use super::limits::{ServerLimits, MAX_OBJECT_BYTES};
use super::path::{check_rel, content_type_for, destination_key, Refusal, SourceType};
use super::sink::{ImportSink, PutMeta};
use super::types::{CopyItem, CopyResponse, CopyResult, CopySummary, ItemError};

/// Everything a copy needs besides the S3 seams.
pub struct CopyScope<'a> {
    pub tenant: &'a str,
    pub workspace: &'a str,
    pub namespace: &'a str,
    pub location: &'a ImportLocation,
    pub source_type: SourceType,
    /// The caller's `path`, already normalised (empty or ending in `/`).
    pub path: &'a str,
    pub dry_run: bool,
}

/// Call-wide clocks and the shared byte reservation.
struct Budget {
    started: Instant,
    start_deadline: Instant,
    hard_stop: Instant,
    op_timeout: Duration,
    reserved: Mutex<u64>,
    byte_budget: u64,
}

impl Budget {
    fn new(limits: &ServerLimits) -> Self {
        let started = Instant::now();
        Self {
            started,
            start_deadline: started + Duration::from_millis(limits.copy_deadline_ms),
            hard_stop: started + Duration::from_millis(limits.copy_hard_stop_ms),
            op_timeout: Duration::from_millis(limits.s3_operation_timeout_ms),
            reserved: Mutex::new(0),
            byte_budget: limits.copy_byte_budget_bytes,
        }
    }

    /// Time any one S3 operation may take from now.
    fn op_budget(&self) -> Duration {
        self.op_timeout
            .min(self.hard_stop.saturating_duration_since(Instant::now()))
    }

    /// Reserve `n` bytes; the call's first item is always admitted so every call progresses.
    fn reserve(&self, index: usize, n: u64) -> bool {
        let mut reserved = self.reserved.lock().expect("byte budget lock poisoned");
        if index == 0 || *reserved + n <= self.byte_budget {
            *reserved += n;
            true
        } else {
            false
        }
    }
}

fn failed(rel: &str, code: &'static str, message: &str) -> CopyResult {
    CopyResult {
        rel: rel.to_string(),
        outcome: "failed",
        document_id: None,
        size: None,
        error: Some(ItemError {
            code,
            message: message.to_string(),
        }),
    }
}

fn refused(rel: &str, why: Refusal) -> CopyResult {
    let message = match why {
        Refusal::UnsafePath => "the relative path is not safe",
        Refusal::PathTooLong => "the destination key would exceed 1024 bytes after encoding",
        Refusal::UnsupportedType => "the file type is not accepted for this source type",
        Refusal::TooLarge => "the source object is larger than the 50 MB limit",
        Refusal::Empty => "the source object is empty",
    };
    failed(rel, why.as_str(), message)
}

fn deferred(rel: &str) -> CopyResult {
    CopyResult {
        rel: rel.to_string(),
        outcome: "deferred",
        document_id: None,
        size: None,
        error: None,
    }
}

fn from_source_error(rel: &str, e: &SourceError) -> CopyResult {
    match e {
        SourceError::NotFound => failed(
            rel,
            "not_found",
            "the source object was deleted after the scan",
        ),
        SourceError::AccessDenied => failed(
            rel,
            "access_denied",
            "the source object is not readable by graphrag-api",
        ),
        SourceError::PreconditionFailed => failed(
            rel,
            "source_changed",
            "the source object changed after the scan; scan again",
        ),
        SourceError::SlowDown | SourceError::Other(_) => failed(
            rel,
            "read_failed",
            "reading the source object failed; retry",
        ),
    }
}

/// An entity tag the SDK can send as a header: printable ASCII, bounded.
fn valid_etag(etag: &str) -> bool {
    !etag.is_empty() && etag.len() <= 256 && etag.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// Outcome of reading a body under the caps.
enum Read {
    Done(Vec<u8>, [u8; 32]),
    TooLarge,
    Empty,
    Failed(SourceError),
    TimedOut,
}

async fn read_body(
    mut body: Box<dyn edgequake_storage_aws::import_source::SourceBody>,
    budget: &Budget,
) -> Read {
    let deadline = Instant::now() + budget.op_budget();
    let mut hasher = Sha256::new();
    let mut data: Vec<u8> = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, body.next_chunk()).await {
            Err(_) => return Read::TimedOut,
            Ok(Err(e)) => return Read::Failed(e),
            Ok(Ok(None)) => break,
            Ok(Ok(Some(chunk))) => {
                // Hard cap of max + 1 bytes whatever length was declared.
                if data.len() as u64 + chunk.len() as u64 > MAX_OBJECT_BYTES {
                    return Read::TooLarge;
                }
                hasher.update(&chunk);
                data.extend_from_slice(&chunk);
            }
        }
    }
    if data.is_empty() {
        return Read::Empty;
    }
    Read::Done(data, hasher.finalize().into())
}

async fn copy_item(
    source: &dyn ImportSource,
    sink: &dyn ImportSink,
    scope: &CopyScope<'_>,
    budget: &Budget,
    index: usize,
    item: &CopyItem,
) -> CopyResult {
    let rel = item.rel.as_str();
    if Instant::now() >= budget.start_deadline {
        return deferred(rel);
    }

    // 1. Re-check rel exactly as the scan does: callers may copy without scanning.
    if let Err(why) = check_rel(
        scope.source_type,
        scope.tenant,
        scope.workspace,
        scope.namespace,
        rel,
    ) {
        return refused(rel, why);
    }
    if let Some(etag) = &item.etag {
        if !valid_etag(etag) {
            return failed(
                rel,
                "source_changed",
                "the etag is not a valid entity tag; scan again",
            );
        }
    }

    // 2. Compose the source key server-side and assert it stays inside the location.
    let source_key = format!("{}{}{}", scope.location.prefix, scope.path, rel);
    if !source_key.starts_with(&scope.location.prefix) {
        return refused(rel, Refusal::UnsafePath);
    }

    // 3. GET, with If-Match when an etag was supplied.
    let got = tokio::time::timeout(
        budget.op_budget(),
        source.get_object(&scope.location.bucket, &source_key, item.etag.as_deref()),
    )
    .await;
    let object = match got {
        Err(_) => {
            return failed(
                rel,
                "read_failed",
                "reading the source object timed out; retry",
            )
        }
        Ok(Err(e)) => return from_source_error(rel, &e),
        Ok(Ok(o)) => o,
    };

    // 4. Refuse on the declared length before reading the body, then reserve it.
    let declared = object.content_length;
    match declared {
        Some(0) => return refused(rel, Refusal::Empty),
        Some(n) if n > MAX_OBJECT_BYTES => return refused(rel, Refusal::TooLarge),
        _ => {}
    }
    if !budget.reserve(index, declared.unwrap_or(MAX_OBJECT_BYTES)) {
        return deferred(rel);
    }

    // 5. Stream into SHA-256 under the hard cap.
    let (bytes, digest) = match read_body(object.body, budget).await {
        Read::Done(b, d) => (b, d),
        Read::TooLarge => return refused(rel, Refusal::TooLarge),
        Read::Empty => return refused(rel, Refusal::Empty),
        Read::TimedOut => {
            return failed(
                rel,
                "read_failed",
                "reading the source object timed out; retry",
            )
        }
        Read::Failed(e) => return from_source_error(rel, &e),
    };
    let size = bytes.len() as u64;
    let sha256: String = digest.iter().map(|b| format!("{b:02x}")).collect();

    // 6. Destination key (document_id == sha256).
    let (key, encoded) =
        match destination_key(scope.tenant, scope.workspace, scope.namespace, &sha256, rel) {
            Ok(k) => k,
            Err(why) => return refused(rel, why),
        };
    let result = |outcome: &'static str| CopyResult {
        rel: rel.to_string(),
        outcome,
        document_id: Some(sha256.clone()),
        size: Some(size),
        error: None,
    };

    // 7. Content-addressed dedup.
    match tokio::time::timeout(budget.op_budget(), sink.exists(&key)).await {
        Err(_) => {
            return failed(
                rel,
                "write_failed",
                "checking the destination timed out; retry",
            )
        }
        Ok(Err(_)) => {
            return failed(
                rel,
                "write_failed",
                "checking the destination failed; retry",
            )
        }
        Ok(Ok(true)) => return result("unchanged"),
        Ok(Ok(false)) => {}
    }
    if scope.dry_run {
        return result("would_create");
    }

    // 8. Write with exactly the three metadata names a browser upload carries.
    let put = sink.put(
        &key,
        bytes,
        PutMeta {
            filename: &encoded,
            sha256: &sha256,
            namespace: scope.namespace,
            content_type: content_type_for(rel),
        },
    );
    match tokio::time::timeout(budget.op_budget(), put).await {
        Err(_) => failed(rel, "write_failed", "writing the object timed out; retry"),
        Ok(Err(_)) => failed(rel, "write_failed", "writing the object failed; retry"),
        Ok(Ok(())) => result("created"),
    }
}

/// Copy `items` under the call budgets. One result per item, in request order.
pub async fn copy_batch(
    source: &dyn ImportSource,
    sink: &dyn ImportSink,
    limits: &ServerLimits,
    scope: &CopyScope<'_>,
    items: &[CopyItem],
) -> CopyResponse {
    let budget = Budget::new(limits);
    // Futures are created up front but only start running when `buffered` polls them, so the
    // start-deadline and byte-budget checks at the top of `copy_item` see the real start time.
    let pending: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(i, item)| copy_item(source, sink, scope, &budget, i, item))
        .collect();
    let results: Vec<CopyResult> = stream::iter(pending)
        .buffered(limits.copy_concurrency_max.max(1))
        .collect()
        .await;

    let mut summary = CopySummary::default();
    for r in &results {
        match r.outcome {
            "created" => {
                summary.created += 1;
                summary.bytes_copied += r.size.unwrap_or(0);
            }
            "would_create" => summary.would_create += 1,
            "unchanged" => summary.unchanged += 1,
            "failed" => summary.failed += 1,
            _ => summary.deferred += 1,
        }
    }
    summary.elapsed_ms = budget.started.elapsed().as_millis() as u64;
    CopyResponse { results, summary }
}
