//! Wire types for the import routes (shapes pinned by `graphrag-source-import-contract.json`).
//!
//! Request structs deliberately omit the fixture's `forbidden_request_keys` (`bucket`,
//! `key`, `prefix`, `tenant_id`, ...): serde ignores unknown fields, so no such key is ever
//! read.

use serde::{Deserialize, Serialize};

use super::config::ImportLocation;
use super::limits::PublicLimits;

/// `GET /documents/import/locations` response.
#[derive(Debug, Serialize)]
pub struct LocationsResponse {
    pub locations: Vec<ImportLocation>,
    pub limits: PublicLimits,
}

/// `POST /documents/import/scan` request.
#[derive(Debug, Deserialize)]
pub struct ScanRequest {
    pub namespace: String,
    pub location_id: String,
    #[serde(default)]
    pub path: String,
    pub source_type: String,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub page_size: Option<u32>,
}

/// One scanned object.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ScanItem {
    pub rel: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// `ok` or `skipped`.
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<&'static str>,
}

/// `POST /documents/import/scan` response.
#[derive(Debug, Serialize)]
pub struct ScanResponse {
    pub location_id: String,
    pub scanned_prefix: String,
    pub items: Vec<ScanItem>,
    /// Always present: a string, or null on the last page.
    pub next_cursor: Option<String>,
}

/// One requested copy item.
#[derive(Debug, Deserialize, Clone)]
pub struct CopyItem {
    pub rel: String,
    #[serde(default)]
    pub etag: Option<String>,
}

/// `POST /documents/import/copy` request.
#[derive(Debug, Deserialize)]
pub struct CopyRequest {
    pub namespace: String,
    pub location_id: String,
    #[serde(default)]
    pub path: String,
    pub source_type: String,
    #[serde(default)]
    pub dry_run: bool,
    pub items: Vec<CopyItem>,
}

/// A failed item's error.
#[derive(Debug, Serialize, PartialEq, Eq, Clone)]
pub struct ItemError {
    pub code: &'static str,
    pub message: String,
}

/// One copy result, in request order.
#[derive(Debug, Serialize, PartialEq, Eq, Clone)]
pub struct CopyResult {
    pub rel: String,
    /// `created`, `would_create`, `unchanged`, `failed` or `deferred`.
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ItemError>,
}

/// Outcome tallies; every key is always present.
#[derive(Debug, Serialize, Default, PartialEq, Eq)]
pub struct CopySummary {
    pub created: usize,
    pub would_create: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub deferred: usize,
    pub bytes_copied: u64,
    pub elapsed_ms: u64,
}

/// `POST /documents/import/copy` response.
#[derive(Debug, Serialize)]
pub struct CopyResponse {
    pub results: Vec<CopyResult>,
    pub summary: CopySummary,
}
