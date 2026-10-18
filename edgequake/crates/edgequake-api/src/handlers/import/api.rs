//! Axum handlers and request orchestration for the import routes.

use std::sync::{Arc, OnceLock};

use axum::{body::Bytes, extract::State, http::HeaderMap, Json};
use edgequake_storage_aws::import_source::{resolve_account_id, ImportSource, S3ImportSource};
use edgequake_storage_aws::RawDocsStorage;
use serde::de::DeserializeOwned;
use tokio::sync::OnceCell;
use tracing::info;

use super::config::ImportConfig;
use super::copy::{copy_batch, CopyScope};
use super::error::{self, ImportError};
use super::limits::{PublicLimits, ServerLimits, COPY_ITEMS_MAX, SCAN_PAGE_SIZE_MAX};
use super::path::{normalize_path, SourceType};
use super::scan::{scan_page, ScanScope};
use super::sink::{ImportSink, RawDocsSink};
use super::tenant::resolve_tenant;
use super::types::{CopyRequest, CopyResponse, LocationsResponse, ScanRequest, ScanResponse};
use crate::middleware::trust_gateway_enabled;
use crate::state::AppState;

const REQUEST_CONTEXT_HEADER: &str = "x-amzn-request-context";

/// Everything the operations need, injectable for tests.
pub struct ImportRuntime {
    /// `None` when import is not configured on this environment.
    pub config: Option<Arc<ImportConfig>>,
    pub source: Option<Arc<dyn ImportSource>>,
    pub sink: Arc<dyn ImportSink>,
    pub limits: ServerLimits,
}

static CONFIG: OnceLock<Option<Arc<ImportConfig>>> = OnceLock::new();
static SOURCE: OnceCell<Arc<dyn ImportSource>> = OnceCell::const_new();

/// The production runtime: environment config, STS-derived account, the raw-docs sink.
/// Import is "not configured" when `GRAPHRAG_IMPORT_BUCKET` is unset or `TRUST_GATEWAY` is off
/// (the tenant comes from the gateway's validated claims).
async fn production_runtime(raw_docs: &Arc<RawDocsStorage>) -> Result<ImportRuntime, ImportError> {
    let config = CONFIG
        .get_or_init(|| ImportConfig::from_env().map(Arc::new))
        .clone()
        .filter(|_| trust_gateway_enabled());
    let source = if config.is_some() {
        let source = SOURCE
            .get_or_try_init(|| async {
                let account = resolve_account_id().await?;
                Ok::<_, String>(
                    Arc::new(S3ImportSource::new(account).await) as Arc<dyn ImportSource>
                )
            })
            .await
            .map_err(|e| ImportError::internal(format!("import source unavailable: {e}")))?;
        Some(source.clone())
    } else {
        None
    };
    Ok(ImportRuntime {
        config,
        source,
        sink: Arc::new(RawDocsSink(raw_docs.clone())),
        limits: ServerLimits::default(),
    })
}

/// Who is calling and where they write.
struct Caller {
    config: Arc<ImportConfig>,
    source: Arc<dyn ImportSource>,
    tenant: String,
    workspace: String,
}

fn caller(rt: &ImportRuntime, headers: &HeaderMap) -> Result<Caller, ImportError> {
    // Not configured is answered before anything else, with a JSON body.
    let (Some(config), Some(source)) = (rt.config.clone(), rt.source.clone()) else {
        return Err(ImportError::not_configured());
    };
    let context = headers
        .get(REQUEST_CONTEXT_HEADER)
        .and_then(|v| v.to_str().ok());
    // A present but unreadable X-Tenant-ID is a conflict, not an absent header.
    let header = headers.get("x-tenant-id").map(|v| v.to_str().unwrap_or(""));
    let tenant = resolve_tenant(context, header)?;

    let workspace = headers
        .get("x-workspace-id")
        .and_then(|v| v.to_str().ok())
        .filter(|w| !w.is_empty())
        .unwrap_or("default")
        .to_string();
    RawDocsStorage::validate_segment("workspace", &workspace)
        .map_err(|_| ImportError::bad_request(error::INVALID_NAMESPACE, "invalid workspace"))?;
    Ok(Caller {
        config,
        source,
        tenant,
        workspace,
    })
}

fn parse_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, ImportError> {
    serde_json::from_slice(body)
        .map_err(|e| ImportError::malformed(format!("invalid request body: {e}")))
}

fn source_type(raw: &str) -> Result<SourceType, ImportError> {
    SourceType::parse(raw).ok_or_else(|| {
        ImportError::bad_request(
            error::UNKNOWN_SOURCE_TYPE,
            "source_type must be 'okf' or 'documents'",
        )
    })
}

fn namespace(raw: &str) -> Result<&str, ImportError> {
    RawDocsStorage::validate_segment("namespace", raw)
        .map_err(|_| ImportError::bad_request(error::INVALID_NAMESPACE, "invalid namespace"))?;
    Ok(raw)
}

/// `GET /documents/import/locations` over an explicit runtime.
pub fn locations_response(
    rt: &ImportRuntime,
    headers: &HeaderMap,
) -> Result<LocationsResponse, ImportError> {
    let c = caller(rt, headers)?;
    Ok(LocationsResponse {
        locations: c.config.locations_for(&c.tenant),
        limits: PublicLimits::default(),
    })
}

/// `POST /documents/import/scan` over an explicit runtime.
pub async fn scan_response(
    rt: &ImportRuntime,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<ScanResponse, ImportError> {
    let c = caller(rt, headers)?;
    let req: ScanRequest = parse_body(body)?;
    let st = source_type(&req.source_type)?;
    let ns = namespace(&req.namespace)?;
    let page_size = req.page_size.unwrap_or(SCAN_PAGE_SIZE_MAX);
    if page_size == 0 || page_size > SCAN_PAGE_SIZE_MAX {
        return Err(ImportError::bad_request(
            error::LIMIT_EXCEEDED,
            format!("page_size must be between 1 and {SCAN_PAGE_SIZE_MAX}"),
        ));
    }
    let location = c
        .config
        .resolve(&c.tenant, &req.location_id)
        .ok_or_else(ImportError::location_not_allowed)?;
    let path = normalize_path(&req.path)?;

    let scope = ScanScope {
        tenant: &c.tenant,
        workspace: &c.workspace,
        namespace: ns,
        location: &location,
        source_type: st,
        path: &path,
    };
    let resp = scan_page(
        c.source.as_ref(),
        &rt.limits,
        &scope,
        req.cursor.as_deref(),
        page_size,
    )
    .await?;
    info!(location_id = %location.id, items = resp.items.len(), more = resp.next_cursor.is_some(), "import scan page");
    Ok(resp)
}

/// `POST /documents/import/copy` over an explicit runtime.
pub async fn copy_response(
    rt: &ImportRuntime,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<CopyResponse, ImportError> {
    let c = caller(rt, headers)?;
    let req: CopyRequest = parse_body(body)?;
    let st = source_type(&req.source_type)?;
    let ns = namespace(&req.namespace)?;
    if req.items.len() > COPY_ITEMS_MAX {
        return Err(ImportError::bad_request(
            error::LIMIT_EXCEEDED,
            format!("at most {COPY_ITEMS_MAX} items per call"),
        ));
    }
    let location = c
        .config
        .resolve(&c.tenant, &req.location_id)
        .ok_or_else(ImportError::location_not_allowed)?;
    let path = normalize_path(&req.path)?;

    let scope = CopyScope {
        tenant: &c.tenant,
        workspace: &c.workspace,
        namespace: ns,
        location: &location,
        source_type: st,
        path: &path,
        dry_run: req.dry_run,
    };
    let resp = copy_batch(
        c.source.as_ref(),
        rt.sink.as_ref(),
        &rt.limits,
        &scope,
        &req.items,
    )
    .await;
    info!(
        location_id = %location.id,
        dry_run = req.dry_run,
        requested = req.items.len(),
        created = resp.summary.created,
        would_create = resp.summary.would_create,
        unchanged = resp.summary.unchanged,
        failed = resp.summary.failed,
        deferred = resp.summary.deferred,
        elapsed_ms = resp.summary.elapsed_ms,
        "import copy batch"
    );
    Ok(resp)
}

/// `GET /documents/import/locations`.
pub async fn import_locations(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<LocationsResponse>, ImportError> {
    let rt = production_runtime(&state.raw_docs).await?;
    locations_response(&rt, &headers).map(Json)
}

/// `POST /documents/import/scan`. The body arrives as bytes so the route-level 256 KiB limit
/// refuses an oversized request before any deserialisation.
pub async fn import_scan(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<ScanResponse>, ImportError> {
    let rt = production_runtime(&state.raw_docs).await?;
    scan_response(&rt, &headers, &body).await.map(Json)
}

/// `POST /documents/import/copy`.
pub async fn import_copy(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<CopyResponse>, ImportError> {
    let rt = production_runtime(&state.raw_docs).await?;
    copy_response(&rt, &headers, &body).await.map(Json)
}
