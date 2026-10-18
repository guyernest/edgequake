//! Contract limits for the S3 import routes (`server_limits` and `limits` in
//! `graphrag-source-import-contract.json`; the fixture wins over any prose).

use serde::Serialize;

/// Largest `page_size` a scan accepts.
pub const SCAN_PAGE_SIZE_MAX: u32 = 1000;
/// Most items one copy call accepts.
pub const COPY_ITEMS_MAX: usize = 100;
/// No new copy item starts after this many milliseconds.
pub const COPY_DEADLINE_MS: u64 = 20_000;
/// Largest importable object.
pub const MAX_OBJECT_BYTES: u64 = 50 * 1024 * 1024;
/// Largest OKF `.md` the Phase 56 reader accepts; above it a scan only warns.
pub const OKF_OBJECT_BYTES: u64 = 8 * 1024 * 1024;
/// Route-level request body limit (the global layer is 50 MiB).
pub const REQUEST_BODY_BYTES_MAX: usize = 256 * 1024;
/// In-call copy concurrency.
pub const COPY_CONCURRENCY_MAX: usize = 8;
/// Bytes one copy call may hold, reserved from `Content-Length` before the body is read.
pub const COPY_BYTE_BUDGET_BYTES: u64 = 48 * 1024 * 1024;
/// The handler answers by this point (the Lambda and API Gateway cap is 29 s).
pub const COPY_HARD_STOP_MS: u64 = 25_000;
/// Upper bound for any single S3 operation.
pub const S3_OPERATION_TIMEOUT_MS: u64 = 10_000;
/// Longest destination key or caller `path`, in UTF-8 bytes.
pub const MAX_KEY_BYTES: usize = 1024;

/// The limits the UI reads from `GET /documents/import/locations`.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct PublicLimits {
    pub scan_page_size_max: u32,
    pub copy_items_max: usize,
    pub copy_deadline_ms: u64,
    pub max_object_bytes: u64,
    pub okf_object_bytes: u64,
}

impl Default for PublicLimits {
    fn default() -> Self {
        Self {
            scan_page_size_max: SCAN_PAGE_SIZE_MAX,
            copy_items_max: COPY_ITEMS_MAX,
            copy_deadline_ms: COPY_DEADLINE_MS,
            max_object_bytes: MAX_OBJECT_BYTES,
            okf_object_bytes: OKF_OBJECT_BYTES,
        }
    }
}

/// Server-only budgets. Not part of any response; tests shrink them to exercise the
/// deadline, hard stop and byte budget quickly.
#[derive(Debug, Clone, Copy)]
pub struct ServerLimits {
    pub copy_deadline_ms: u64,
    pub copy_hard_stop_ms: u64,
    pub s3_operation_timeout_ms: u64,
    pub copy_concurrency_max: usize,
    pub copy_byte_budget_bytes: u64,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            copy_deadline_ms: COPY_DEADLINE_MS,
            copy_hard_stop_ms: COPY_HARD_STOP_MS,
            s3_operation_timeout_ms: S3_OPERATION_TIMEOUT_MS,
            copy_concurrency_max: COPY_CONCURRENCY_MAX,
            copy_byte_budget_bytes: COPY_BYTE_BUDGET_BYTES,
        }
    }
}
