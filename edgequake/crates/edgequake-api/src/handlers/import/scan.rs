//! `POST /documents/import/scan`: page through a location and report what a copy would do.
//!
//! Listing only: object bodies are never fetched. The opaque cursor binds the S3
//! continuation token to the location and the scanned prefix.

use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use edgequake_storage_aws::import_source::{ImportSource, ListedObject, SourceError};
use sha2::{Digest, Sha256};

use super::config::ImportLocation;
use super::error::{self, ImportError};
use super::limits::{ServerLimits, OKF_OBJECT_BYTES};
use super::path::{check_rel, precheck, Refusal, SourceType};
use super::types::{ScanItem, ScanResponse};

/// Everything a scan needs besides the S3 seam.
pub struct ScanScope<'a> {
    pub tenant: &'a str,
    pub workspace: &'a str,
    pub namespace: &'a str,
    pub location: &'a ImportLocation,
    pub source_type: SourceType,
    /// The caller's `path`, already normalised (empty or ending in `/`).
    pub path: &'a str,
}

impl ScanScope<'_> {
    /// `{location prefix}{normalised path}`: the only prefix ever listed or read.
    pub fn source_prefix(&self) -> String {
        format!("{}{}", self.location.prefix, self.path)
    }
}

/// Short tag binding a cursor to its location and prefix.
fn binding(location_id: &str, source_prefix: &str) -> String {
    let digest = Sha256::digest(format!("{location_id}\n{source_prefix}").as_bytes());
    digest.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

fn encode_cursor(token: &str, location_id: &str, source_prefix: &str) -> String {
    let json = serde_json::json!({ "t": token, "p": binding(location_id, source_prefix) });
    URL_SAFE_NO_PAD.encode(json.to_string())
}

fn decode_cursor(
    cursor: &str,
    location_id: &str,
    source_prefix: &str,
) -> Result<String, ImportError> {
    let mismatch = || {
        ImportError::bad_request(
            error::CURSOR_MISMATCH,
            "cursor does not match this location and path",
        )
    };
    let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| mismatch())?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| mismatch())?;
    let token = v.get("t").and_then(|t| t.as_str()).ok_or_else(mismatch)?;
    let bound = v.get("p").and_then(|p| p.as_str()).ok_or_else(mismatch)?;
    if bound != binding(location_id, source_prefix) {
        return Err(mismatch());
    }
    Ok(token.to_string())
}

fn skipped(rel: &str, size: u64, reason: Refusal, message: String) -> ScanItem {
    ScanItem {
        rel: rel.to_string(),
        size,
        last_modified: None,
        etag: None,
        status: "skipped",
        skip_reason: Some(reason.as_str()),
        message: Some(message),
        warnings: Vec::new(),
    }
}

fn classify(scope: &ScanScope<'_>, obj: &ListedObject, rel: &str) -> ScanItem {
    // A zero-byte key ending '/' is a console-made folder marker: reported, not a failure.
    if obj.size == 0 && obj.key.ends_with('/') {
        return ScanItem {
            rel: rel.to_string(),
            size: 0,
            last_modified: None,
            etag: None,
            status: "skipped",
            skip_reason: Some("folder_marker"),
            message: Some("zero-byte folder marker".to_string()),
            warnings: Vec::new(),
        };
    }
    let name_check = check_rel(
        scope.source_type,
        scope.tenant,
        scope.workspace,
        scope.namespace,
        rel,
    );
    match name_check {
        Err(Refusal::UnsafePath) => {
            return skipped(
                rel,
                obj.size,
                Refusal::UnsafePath,
                "path is not a safe relative path".into(),
            )
        }
        Err(Refusal::PathTooLong) => {
            return skipped(
                rel,
                obj.size,
                Refusal::PathTooLong,
                "the destination key would exceed 1024 bytes after encoding".into(),
            )
        }
        // Type is judged by `precheck` below, after the empty and size rules.
        Err(Refusal::UnsupportedType) | Ok(()) => {}
        Err(_) => {}
    }
    if let Err(reason) = precheck(scope.source_type, rel, obj.size) {
        let message = match reason {
            Refusal::Empty => "object is empty (0 bytes)".to_string(),
            Refusal::TooLarge => format!(
                "object is larger than {} MB",
                super::limits::MAX_OBJECT_BYTES / (1024 * 1024)
            ),
            _ => {
                let ext = rel
                    .rsplit_once('.')
                    .map(|(_, e)| format!(".{e}"))
                    .unwrap_or_default();
                format!(
                    "extension {ext} is not accepted for {}",
                    scope.source_type.label()
                )
            }
        };
        return skipped(rel, obj.size, reason, message);
    }
    let lower = rel.to_lowercase();
    let warnings = if scope.source_type == SourceType::Okf
        && (lower.ends_with(".md") || lower.ends_with(".markdown"))
        && obj.size > OKF_OBJECT_BYTES
    {
        vec!["exceeds_okf_object_cap"]
    } else {
        Vec::new()
    };
    ScanItem {
        rel: rel.to_string(),
        size: obj.size,
        last_modified: obj.last_modified.clone(),
        etag: obj.etag.clone(),
        status: "ok",
        skip_reason: None,
        message: None,
        warnings,
    }
}

/// List one page and classify every object.
pub async fn scan_page(
    source: &dyn ImportSource,
    limits: &ServerLimits,
    scope: &ScanScope<'_>,
    cursor: Option<&str>,
    page_size: u32,
) -> Result<ScanResponse, ImportError> {
    let source_prefix = scope.source_prefix();
    debug_assert!(source_prefix.starts_with(&scope.location.prefix));
    let token = cursor
        .map(|c| decode_cursor(c, &scope.location.id, &source_prefix))
        .transpose()?;

    let op = Duration::from_millis(limits.s3_operation_timeout_ms);
    let page = tokio::time::timeout(
        op,
        source.list_page(
            &scope.location.bucket,
            &source_prefix,
            token.as_deref(),
            page_size,
        ),
    )
    .await
    .map_err(|_| ImportError::internal("listing the import location timed out"))?
    .map_err(|e| match e {
        SourceError::AccessDenied | SourceError::NotFound => ImportError::bad_request(
            error::LOCATION_NOT_ALLOWED,
            "import location is not readable by graphrag-api",
        ),
        SourceError::SlowDown => ImportError::slow_down(),
        SourceError::PreconditionFailed => {
            ImportError::internal("listing failed: PreconditionFailed")
        }
        SourceError::Other(code) => ImportError::internal(format!("listing failed: {code}")),
    })?;

    let items = page
        .objects
        .iter()
        .filter_map(|obj| {
            // Defence in depth: never report a key outside the scanned prefix.
            let rel = obj.key.strip_prefix(&source_prefix)?;
            Some(classify(scope, obj, rel))
        })
        .collect();

    Ok(ScanResponse {
        location_id: scope.location.id.clone(),
        scanned_prefix: scope.path.to_string(),
        items,
        next_cursor: page
            .next_token
            .map(|t| encode_cursor(&t, &scope.location.id, &source_prefix)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::import::config::ImportConfig;
    use crate::handlers::import::testing::FakeSource;
    use edgequake_storage_aws::import_source::ListPage;

    const TENANT: &str = "7b0c2a5e-1d4f-5a6b-9c8d-0e1f2a3b4c5d";

    fn location() -> ImportLocation {
        let cfg = ImportConfig::parse("pmcp-graphrag-import-123456789012-us-east-1", None, "raw")
            .unwrap();
        cfg.locations_for(TENANT).remove(0)
    }

    fn obj(key: &str, size: u64) -> ListedObject {
        ListedObject {
            key: key.to_string(),
            size,
            last_modified: Some("2026-10-17T10:00:00Z".into()),
            etag: Some("\"e\"".into()),
        }
    }

    fn scope<'a>(loc: &'a ImportLocation, st: SourceType, path: &'a str) -> ScanScope<'a> {
        ScanScope {
            tenant: TENANT,
            workspace: "ws",
            namespace: "service-course",
            location: loc,
            source_type: st,
            path,
        }
    }

    async fn scan(objects: Vec<ListedObject>, st: SourceType) -> ScanResponse {
        let loc = location();
        let src = FakeSource::with_pages(vec![ListPage {
            objects,
            next_token: None,
        }]);
        scan_page(
            &src,
            &ServerLimits::default(),
            &scope(&loc, st, "service-course/"),
            None,
            500,
        )
        .await
        .unwrap()
    }

    fn p(rel: &str) -> String {
        format!("{TENANT}/service-course/{rel}")
    }

    #[tokio::test]
    async fn classifies_like_the_fixture_page() {
        let r = scan(
            vec![
                obj(&p("index.md"), 812),
                obj(&p("big/large.md"), 9_437_184),
                obj(&p("images/a.png"), 9120),
                obj(&p("drafts/"), 0),
                obj(&p("a/../b.md"), 42),
                obj(&p("empty.md"), 0),
                obj(&p("huge.md"), 52_428_801),
            ],
            SourceType::Okf,
        )
        .await;
        let by = |rel: &str| r.items.iter().find(|i| i.rel == rel).unwrap();
        assert_eq!(by("index.md").status, "ok");
        assert_eq!(by("index.md").etag.as_deref(), Some("\"e\""));
        assert_eq!(by("big/large.md").warnings, ["exceeds_okf_object_cap"]);
        assert_eq!(by("big/large.md").status, "ok");
        assert_eq!(by("images/a.png").skip_reason, Some("unsupported_type"));
        assert_eq!(by("drafts/").skip_reason, Some("folder_marker"));
        assert_eq!(by("a/../b.md").skip_reason, Some("unsafe_path"));
        assert_eq!(by("empty.md").skip_reason, Some("empty"));
        assert_eq!(by("huge.md").skip_reason, Some("too_large"));
        assert_eq!(r.scanned_prefix, "service-course/");
        assert!(r.next_cursor.is_none());
    }

    #[tokio::test]
    async fn documents_type_does_not_warn_about_okf_cap() {
        let r = scan(vec![obj(&p("big.md"), 9_437_184)], SourceType::Documents).await;
        assert!(r.items[0].warnings.is_empty());
    }

    #[tokio::test]
    async fn long_cjk_path_is_path_too_long() {
        let rel = format!("{}.md", "名".repeat(300));
        let r = scan(vec![obj(&p(&rel), 5)], SourceType::Okf).await;
        assert_eq!(r.items[0].skip_reason, Some("path_too_long"));
    }

    #[tokio::test]
    async fn keys_outside_the_prefix_are_dropped() {
        let r = scan(
            vec![obj("other-tenant/service-course/x.md", 5)],
            SourceType::Okf,
        )
        .await;
        assert!(r.items.is_empty());
    }

    #[tokio::test]
    async fn cursor_round_trips_and_binds() {
        let loc = location();
        let src = FakeSource::with_pages(vec![ListPage {
            objects: vec![],
            next_token: Some("tok1".into()),
        }]);
        let sc = scope(&loc, SourceType::Okf, "service-course/");
        let r = scan_page(&src, &ServerLimits::default(), &sc, None, 10)
            .await
            .unwrap();
        let cursor = r.next_cursor.unwrap();

        // The same scope resumes with the bare S3 token.
        let src2 = FakeSource::with_pages(vec![ListPage::default()]);
        scan_page(&src2, &ServerLimits::default(), &sc, Some(&cursor), 10)
            .await
            .unwrap();
        assert_eq!(
            src2.list_calls.lock().unwrap()[0].2.as_deref(),
            Some("tok1")
        );

        // Another prefix or location refuses it.
        let other = scope(&loc, SourceType::Okf, "elsewhere/");
        let err = scan_page(&src2, &ServerLimits::default(), &other, Some(&cursor), 10)
            .await
            .unwrap_err();
        assert_eq!(err.reason, Some("cursor_mismatch"));
        let err = scan_page(&src2, &ServerLimits::default(), &sc, Some("!!!"), 10)
            .await
            .unwrap_err();
        assert_eq!(err.reason, Some("cursor_mismatch"));
    }

    #[tokio::test]
    async fn listing_lists_the_resolved_prefix_in_the_resolved_bucket() {
        let loc = location();
        let src = FakeSource::with_pages(vec![ListPage::default()]);
        scan_page(
            &src,
            &ServerLimits::default(),
            &scope(&loc, SourceType::Okf, "service-course/"),
            None,
            10,
        )
        .await
        .unwrap();
        let calls = src.list_calls.lock().unwrap();
        assert_eq!(calls[0].0, loc.bucket);
        assert_eq!(calls[0].1, format!("{TENANT}/service-course/"));
    }

    #[tokio::test]
    async fn access_denied_is_location_not_allowed() {
        let loc = location();
        let src = FakeSource::failing_list(SourceError::AccessDenied);
        let err = scan_page(
            &src,
            &ServerLimits::default(),
            &scope(&loc, SourceType::Okf, ""),
            None,
            10,
        )
        .await
        .unwrap_err();
        assert_eq!(err.reason, Some("location_not_allowed"));
        assert_eq!(err.status.as_u16(), 400);
    }

    #[tokio::test]
    async fn slow_down_is_429_and_other_is_500() {
        let loc = location();
        let sc = scope(&loc, SourceType::Okf, "");
        let err = scan_page(
            &FakeSource::failing_list(SourceError::SlowDown),
            &ServerLimits::default(),
            &sc,
            None,
            10,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status.as_u16(), 429);
        let err = scan_page(
            &FakeSource::failing_list(SourceError::Other("InternalError".into())),
            &ServerLimits::default(),
            &sc,
            None,
            10,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status.as_u16(), 500);
        assert!(err.message.contains("InternalError"));
    }

    #[tokio::test]
    async fn stalled_listing_is_bounded() {
        let loc = location();
        let limits = ServerLimits {
            s3_operation_timeout_ms: 50,
            ..ServerLimits::default()
        };
        let err = scan_page(
            &FakeSource::stalled(),
            &limits,
            &scope(&loc, SourceType::Okf, ""),
            None,
            10,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status.as_u16(), 500);
    }
}
