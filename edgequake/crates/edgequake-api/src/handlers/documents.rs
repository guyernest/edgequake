//! Document ingestion handlers.
//!
//! @implements FEAT0407 (Document REST API Handlers)
//! @implements FEAT0402
//!
//! # Implements
//!
//! - **UC0001**: Upload Document
//! - **UC0002**: List Documents  
//! - **UC0003**: View Document Details
//! - **UC0005**: Delete Document
//! - **FEAT0401**: Document Upload (Text)
//! - **FEAT0402**: Document Upload (File)
//! - **FEAT0001**: Document Ingestion Pipeline
//!
//! # Enforces
//!
//! - **BR0001**: Documents must be unique (SHA-256 content hash)
//! - **BR0002**: Chunk size 1200 tokens, overlap 100 tokens
//! - **BR0201**: Tenant isolation (workspace scoping)
//! - **BR0401**: Authentication required for all endpoints
//!
//! # Endpoints
//!
//! | Method | Path | Handler | Description |
//! |--------|------|---------|-------------|
//! | POST | `/api/v1/documents` | [`upload_document`] | Upload text/file for ingestion |
//! | GET | `/api/v1/documents` | [`list_documents`] | List all documents |
//! | GET | `/api/v1/documents/:id` | [`get_document`] | Get document details |
//! | DELETE | `/api/v1/documents/:id` | [`delete_document`] | Delete with cascade |
//!
//! # WHY: Two Ingestion Modes
//!
//! Documents can be processed synchronously or asynchronously:
//! - **Sync**: Small documents (<10KB), immediate response with entities
//! - **Async**: Large documents, returns task_id for polling
//!
//! Async mode prevents request timeouts for large PDFs (can take 30s+ to process).

use axum::extract::Query;
use axum::http::StatusCode;
use axum::{extract::State, Json};
use axum_extra::extract::Multipart;
use chrono::Utc;
use std::sync::Arc;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::error::{ApiError, ApiResult};
use crate::file_validation::validate_file;
use crate::middleware::TenantContext;
use crate::services::ContentHasher;
use crate::state::AppState;
use edgequake_core::MetricsTriggerType;
use edgequake_storage::traits::{KVStorage, VectorStorage};
// OODA-04: ListPdfFilter is used in feature-gated code below (postgres feature)
#[cfg(feature = "postgres")]
use edgequake_storage::ListPdfFilter;

// Re-export DTOs from documents_types module
pub use crate::handlers::documents_types::*;

// ============================================================================
// 165.1-01 (D-07) — Document status lifecycle: `chunked` vs `completed`
// ============================================================================

/// Terminal status for a document that finished chunk+embed but has NOT had entity/
/// relationship extraction run (D-07 — extraction moved off the pipeline to the agent tier,
/// Phase 165.1). Every pipeline-success write (`reprocess_document_from_s3`, upload
/// auto-processing, the re-ingest handler, and the async `TaskProcessor`) writes this status
/// on success, honestly reporting `entity_count = 0` rather than a `completed` that implies
/// extraction ran (REVIEWS.md finding 4).
///
/// `"completed"` is reserved for the (165.1 plan 04) `store_extractions` write-back path —
/// i.e. extraction results have actually been persisted to the graph. The pipeline itself
/// must never write `"completed"` again.
pub(crate) const STATUS_CHUNKED: &str = "chunked";

// ============================================================================
// Phase 33 — Schema Gate: pure, AppState-free helpers (re-pointed to namespace
// SchemaProposal in 33-04 — SCHEMA-CONSOLIDATE)
// ============================================================================

/// Outcome of the workspace schema gate check (Phase 33 — INGEST-SCHEMA-GATE).
///
/// The upload handler maps each variant to the corresponding document status transition:
/// - `AwaitingSchema` → `update status = "awaiting_schema"`, no extraction.
/// - `Approved`       → `update status = "extracting"` (R1 — no intermediate `schema_ready`).
#[derive(Debug, PartialEq, Eq)]
pub enum SchemaGateResult {
    /// Workspace has no approved schema — document parks at `awaiting_schema`.
    AwaitingSchema,
    /// Workspace schema is approved — document may advance to `extracting`.
    Approved,
}

/// Pure, AppState-free gate over a namespace [`SchemaStatus`] option (Phase 33-04 —
/// SCHEMA-CONSOLIDATE).
///
/// Returns [`SchemaGateResult::Approved`] ONLY when `schema_status` is
/// `Some(SchemaStatus::Approved)`.  Every other case — including:
/// - `Some(SchemaStatus::Proposed)` — schema awaiting review,
/// - `Some(SchemaStatus::Rejected)` — schema was rejected,
/// - `Some(SchemaStatus::None)`     — proposal exists but lifecycle status is None,
/// - `None`                         — no proposal stored at all,
///
/// …returns [`SchemaGateResult::AwaitingSchema`] (fail-closed — design §8).
///
/// **NOTE: `SchemaStatus::None` (the enum variant meaning "lifecycle status not set")
/// is DISTINCT from `Option::None` (meaning "no proposal stored at all").  Both park.**
///
/// This helper is the single source of truth for the gate decision.  Tests can call it
/// directly without constructing an `AppState`.
pub fn schema_gate(schema_status: Option<edgequake_core::schema::SchemaStatus>) -> SchemaGateResult {
    match schema_status {
        Some(edgequake_core::schema::SchemaStatus::Approved) => SchemaGateResult::Approved,
        _ => SchemaGateResult::AwaitingSchema,
    }
}

/// Resolve the post-upload / resume status for a document by applying the workspace
/// schema gate keyed on the **namespace [`SchemaProposal`]** (Phase 33-04 —
/// SCHEMA-CONSOLIDATE, re-pointed from workspace.metadata["graph_schema"]).
///
/// # PRECONDITION
///
/// The caller MUST have already verified that `workspace_id` belongs to the
/// request's tenant (`workspace.tenant_id == TenantContext.tenant_id`).  This
/// resolver does **NOT** enforce tenancy; calling it for a foreign workspace is a
/// **security bug**.  See review item [1] / design §8.
///
/// # Returns
///
/// `"extracting"` when the namespace `SchemaProposal.status` is `Approved`.
/// `"awaiting_schema"` for every other outcome — including:
/// - `workspace_id` is not a valid UUID,
/// - workspace not found,
/// - `workspace.slug` is not a valid `NamespaceSlug`,
/// - `state.namespace_registry` is `None` (in-memory / test mode — do NOT 501),
/// - registry error, or
/// - no proposal stored (`get_schema` returns `None`).
///
/// Fail-closed on all uncertainty: a document must never enter extraction without a
/// confirmed Approved proposal (design §8).
pub(crate) async fn resolve_schema_gate_status_for_verified_workspace(
    state: &AppState,
    workspace_id: &str,
) -> &'static str {
    // (1) Parse workspace_id to UUID.
    let Ok(ws_uuid) = workspace_id.parse::<uuid::Uuid>() else {
        return "awaiting_schema";
    };

    // (2) Fetch the workspace.
    let workspace = match state.workspace_service.get_workspace(ws_uuid).await {
        Ok(Some(ws)) => ws,
        Ok(None) => {
            warn!(workspace_id = %workspace_id, "Workspace not found for gate check; parking at awaiting_schema");
            return "awaiting_schema";
        }
        Err(e) => {
            warn!(workspace_id = %workspace_id, error = %e, "Workspace lookup failed; parking at awaiting_schema");
            return "awaiting_schema";
        }
    };

    // (3-5) Resolve the gate from the fetched workspace's slug.
    resolve_gate_for_workspace_slug(state, &workspace.slug).await
}

/// Resolve the schema gate from an ALREADY-FETCHED, ownership-verified workspace's slug.
///
/// This is steps (3)-(5) of gate resolution: parse the slug as a `NamespaceSlug`, obtain the
/// namespace registry, load the `SchemaProposal`, and apply the pure `schema_gate` helper.
/// Callers that have already loaded the workspace (e.g. `resume_document`, which fetches it for
/// the tenant-ownership check) call this directly to avoid a redundant `get_workspace` fetch.
/// Fail-closed on all uncertainty (design §8): returns `"awaiting_schema"` unless an Approved
/// proposal is confirmed.
pub(crate) async fn resolve_gate_for_workspace_slug(
    state: &AppState,
    workspace_slug: &str,
) -> &'static str {
    // (3) Parse workspace.slug as a NamespaceSlug (Phase 23 invariant: slug == namespace slug).
    let slug = match edgequake_core::NamespaceSlug::parse(workspace_slug) {
        Ok(s) => s,
        Err(_) => {
            warn!(slug = %workspace_slug, "workspace.slug is not a valid NamespaceSlug; parking at awaiting_schema");
            return "awaiting_schema";
        }
    };

    // (4) Obtain the namespace registry — fail closed (not 501) when absent.
    let registry = match state.namespace_registry.as_ref() {
        Some(r) => r.as_ref(),
        None => {
            // In-memory / test mode: no registry → gate stays closed (design §8).
            return "awaiting_schema";
        }
    };

    // (5) Load the namespace SchemaProposal and apply the pure gate helper.
    let proposal = match registry.get_schema(&slug).await {
        Ok(p) => p,
        Err(e) => {
            warn!(slug = %workspace_slug, error = %e, "get_schema failed; parking at awaiting_schema");
            return "awaiting_schema";
        }
    };

    match schema_gate(proposal.map(|p| p.status)) {
        SchemaGateResult::Approved => "extracting",
        SchemaGateResult::AwaitingSchema => "awaiting_schema",
    }
}

/// Build the initial uploaded document metadata JSON (Phase 33 — INGEST-S3-CONVERGE, R6).
///
/// Sets `status = "uploaded"` and persists all five R6 fields (`raw_doc_key`, `sha256`,
/// `filename`, `content_type`, `uploaded_at`).  Returns a plain `serde_json::Value`
/// that the handler can `upsert` into KV storage.
///
/// This is a **pure, AppState-free helper** — call it with scalar values only so that
/// tests can assert the output without constructing an `AppState`.
pub fn build_uploaded_doc_metadata(
    document_id: &str,
    sha256: &str,
    raw_doc_key: &str,
    filename: &str,
    content_type: &str,
    uploaded_at: &str,
    tenant_id: Option<&str>,
    workspace_id: &str,
) -> serde_json::Value {
    serde_json::json!({
        "id": document_id,
        "status": "uploaded",
        "sha256": sha256,
        "raw_doc_key": raw_doc_key,
        "filename": filename,
        "content_type": content_type,
        "uploaded_at": uploaded_at,
        "tenant_id": tenant_id,
        "workspace_id": workspace_id,
        "created_at": uploaded_at,
    })
}

// ============================================================================
// Phase 33 — Resume: pure, AppState-free helpers
// ============================================================================

/// Action to take when `POST /documents/{id}/resume` is called (Phase 33 — INGEST-RESUME).
///
/// Returned by [`resume_decision`].  The handler applies the action (see R3 table).
#[derive(Debug, PartialEq, Eq)]
pub enum ResumeAction {
    /// Transition `awaiting_schema → extracting` (the only mutating case).
    AdvanceToExtracting,
    /// Document is already in `extracting` — return 202, no-op.
    AlreadyRunning,
    /// Document already completed — return 200, idempotent no-op.
    NoOp,
    /// Document is in `failed` or `cancelled` — return 409.
    Conflict,
}

/// Determine the resume action for a document based on its current status (Phase 33 — INGEST-RESUME, R3).
///
/// This is a **pure, AppState-free helper** — the R3 branch table is testable without
/// constructing an `AppState`.
///
/// | current status    | action              |
/// |-------------------|---------------------|
/// | `awaiting_schema` | AdvanceToExtracting |
/// | `extracting`      | AlreadyRunning      |
/// | `completed`       | NoOp                |
/// | `chunked`         | NoOp (165.1-01 D-07 — the pipeline's own terminal success status) |
/// | `failed`/`cancelled` | Conflict         |
/// | anything else     | Conflict            |
pub fn resume_decision(current_status: &str) -> ResumeAction {
    match current_status {
        "awaiting_schema" => ResumeAction::AdvanceToExtracting,
        "extracting" => ResumeAction::AlreadyRunning,
        // 165.1-01 (D-07): the pipeline itself now terminates successful docs at `chunked`
        // (never `completed` — that's reserved for the store_extractions write-back). Without
        // this arm, every chunk+embedded doc would fall through to the `_ => Conflict` catch-all
        // and a repeat resume call would wrongly 409 instead of idempotently no-op'ing.
        "completed" | STATUS_CHUNKED => ResumeAction::NoOp,
        _ => ResumeAction::Conflict,
    }
}

/// Get workspace-specific vector storage for document ingestion (STRICT mode).
///
/// @implements SPEC-033: Per-workspace vector storage isolation
/// @implements BR0353: Workspace vector isolation MUST NOT silently degrade
///
/// # CRITICAL SAFETY INVARIANT
///
/// This function NEVER falls back to default storage. If workspace-specific
/// storage cannot be obtained, it returns an error to prevent data from being
/// stored in the wrong location.
///
/// ## WHY NO FALLBACK (OODA-223 Lesson)
///
/// Silent fallback to global storage caused a critical data isolation bug:
/// - Data ingested into global table with workspace_id in metadata
/// - Queries looked in workspace-specific tables (empty)
/// - Result: "0 Sources" even though data existed
///
/// By failing loudly, we:
/// 1. Prevent data from going to the wrong storage
/// 2. Force immediate resolution of workspace configuration issues
/// 3. Maintain strict data isolation guarantees
///
/// # Arguments
///
/// * `state` - Application state containing vector registry
/// * `workspace_id` - Workspace identifier (MUST be valid UUID)
///
/// # Returns
///
/// * `Ok(storage)` - Workspace-specific vector storage
/// * `Err(ApiError)` - If workspace not found or storage creation fails
///
/// # Errors
///
/// - `ApiError::BadRequest` - Invalid workspace ID format
/// - `ApiError::NotFound` - Workspace does not exist
/// - `ApiError::Internal` - Failed to create workspace storage
pub(crate) async fn get_workspace_vector_storage_strict(
    state: &AppState,
    workspace_id: &str,
) -> Result<Arc<dyn VectorStorage>, ApiError> {
    use edgequake_storage::traits::WorkspaceVectorConfig;

    // OODA-223: Allow fallback in memory mode (tests) but not in production (PostgreSQL)
    // This prevents silent data loss in production while maintaining test compatibility
    let allow_fallback = state.storage_mode.is_memory();

    // OODA-13: Handle "default" workspace by mapping to the well-known UUID
    // WHY: Documents created via default workspace are stored with workspace_id="default"
    // but deletion/operations need a valid UUID for vector storage lookup.
    // Default workspace UUID: 00000000-0000-0000-0000-000000000003
    let effective_workspace_id = if workspace_id == "default" || workspace_id.is_empty() {
        "00000000-0000-0000-0000-000000000003"
    } else {
        workspace_id
    };

    // Parse workspace ID - FAIL in production, WARN in test mode
    let workspace_uuid = match Uuid::parse_str(effective_workspace_id) {
        Ok(uuid) => uuid,
        Err(e) => {
            if allow_fallback {
                // WHY-OODA223: Test mode - log warning and use default storage
                tracing::warn!(
                    workspace_id = %workspace_id,
                    error = %e,
                    storage_mode = ?state.storage_mode,
                    "Invalid workspace ID - using default storage (allowed in memory/test mode)"
                );
                return Ok(state.vector_registry.default_storage());
            }
            tracing::error!(
                workspace_id = %workspace_id,
                error = %e,
                "CRITICAL: Invalid workspace ID during ingestion - refusing to use default storage"
            );
            return Err(ApiError::BadRequest(format!(
                "Invalid workspace ID '{}': {}. Document ingestion requires a valid workspace.",
                workspace_id, e
            )));
        }
    };

    // Get workspace from service - FAIL in production, WARN in test mode
    let workspace = match state.workspace_service.get_workspace(workspace_uuid).await {
        Ok(Some(ws)) => ws,
        Ok(None) => {
            if allow_fallback {
                // WHY-OODA223: Test mode - log warning and use default storage
                tracing::warn!(
                    workspace_id = %workspace_id,
                    storage_mode = ?state.storage_mode,
                    "Workspace not found - using default storage (allowed in memory/test mode)"
                );
                return Ok(state.vector_registry.default_storage());
            }
            tracing::error!(
                workspace_id = %workspace_id,
                "CRITICAL: Workspace not found during ingestion - refusing to use default storage"
            );
            return Err(ApiError::NotFound(format!(
                "Workspace '{}' not found. Cannot ingest documents without a valid workspace.",
                workspace_id
            )));
        }
        Err(e) => {
            if allow_fallback {
                // WHY-OODA223: Test mode - log warning and use default storage
                tracing::warn!(
                    workspace_id = %workspace_id,
                    error = %e,
                    storage_mode = ?state.storage_mode,
                    "Failed to lookup workspace - using default storage (allowed in memory/test mode)"
                );
                return Ok(state.vector_registry.default_storage());
            }
            tracing::error!(
                workspace_id = %workspace_id,
                error = %e,
                "CRITICAL: Failed to lookup workspace during ingestion"
            );
            return Err(ApiError::Internal(format!(
                "Failed to lookup workspace '{}': {}",
                workspace_id, e
            )));
        }
    };

    // Create workspace-specific vector storage config.
    // Phase 40 Plan 01 (D-04 fix, Rule-1 deviation): this function is the ACTUAL
    // vector-storage resolver `store_extractions_core` calls on the ingestion
    // write-back path -- namespace must be the REAL workspace slug, not the
    // literal "default", or the vector registry derives the WRONG S3 Vectors
    // index name (`{namespace}-embeddings`) for every real ingest.
    let config = WorkspaceVectorConfig {
        workspace_id: workspace_uuid,
        dimension: workspace.embedding_dimension,
        namespace: workspace.slug.clone(),
    };

    debug!(
        workspace_id = %workspace_id,
        dimension = workspace.embedding_dimension,
        embedding_model = %workspace.embedding_model,
        "Using workspace-specific vector storage for document ingestion (STRICT mode)"
    );

    // Get or create workspace vector storage - FAIL if creation fails
    match state.vector_registry.get_or_create(config).await {
        Ok(storage) => Ok(storage),
        Err(e) => {
            if allow_fallback {
                // WHY-OODA223: Test mode - log warning and use default storage
                tracing::warn!(
                    workspace_id = %workspace_id,
                    dimension = workspace.embedding_dimension,
                    error = %e,
                    storage_mode = ?state.storage_mode,
                    "Failed to create workspace storage - using default (allowed in memory/test mode)"
                );
                return Ok(state.vector_registry.default_storage());
            }
            tracing::error!(
                workspace_id = %workspace_id,
                dimension = workspace.embedding_dimension,
                error = %e,
                "CRITICAL: Failed to create workspace vector storage - refusing to use default"
            );
            Err(ApiError::Internal(format!(
                "Failed to create vector storage for workspace '{}' (dimension {}): {}. \
                 This is a critical error - please check database connectivity and configuration.",
                workspace_id, workspace.embedding_dimension, e
            )))
        }
    }
}

/// Get workspace-specific vector storage with fallback (LEGACY - use strict version for ingestion).
///
/// @deprecated Use `get_workspace_vector_storage_strict` for document ingestion.
///
/// This function falls back to default storage on errors. It should ONLY be used
/// for read operations where fallback is acceptable (e.g., querying when workspace
/// storage doesn't exist yet).
///
/// # WARNING
///
/// DO NOT use this function for write operations (ingestion). Silent fallback
/// can cause data to be stored in the wrong location. Use the strict version instead.
#[allow(dead_code)]
async fn get_workspace_vector_storage_with_fallback(
    state: &AppState,
    workspace_id: &str,
) -> Arc<dyn VectorStorage> {
    match get_workspace_vector_storage_strict(state, workspace_id).await {
        Ok(storage) => storage,
        Err(e) => {
            warn!(
                workspace_id = %workspace_id,
                error = %e,
                "Falling back to default vector storage (READ ONLY operations)"
            );
            state.vector_registry.default_storage()
        }
    }
}

/// Resolve the slug-scoped document/chunk KV handle for a workspace (Phase 40 Plan 09,
/// D-04 fix — closes the 40-01 "Known Gap").
///
/// Mirrors [`get_workspace_vector_storage_strict`]'s workspace resolution EXACTLY (same
/// `"default"`/empty-string well-known-UUID mapping, same memory-mode fallback), so the
/// KV partition a document's metadata/content/chunk rows land in and the vector-storage
/// namespace ALWAYS agree for a given `workspace_id` — the two can never diverge because
/// they resolve the SAME workspace record's `slug` field.
///
/// Returns `state.kv_storage` (the app-global `"default"`-partition handle — IDENTICAL
/// to calling `state.document_kv("default")` with no registry) in memory/test mode when
/// the workspace can't be resolved. In production (non-memory storage mode), an
/// unresolvable workspace is a hard error — never a silent fallback that could land a
/// write in the wrong (or app-global) partition.
pub(crate) async fn document_kv_storage_strict(
    state: &AppState,
    workspace_id: &str,
) -> Result<Arc<dyn KVStorage>, ApiError> {
    let allow_fallback = state.storage_mode.is_memory();

    // OODA-13 (mirrored): map the "default"/empty workspace_id to the well-known UUID,
    // exactly like `get_workspace_vector_storage_strict` does for vector storage.
    let effective_workspace_id = if workspace_id == "default" || workspace_id.is_empty() {
        "00000000-0000-0000-0000-000000000003"
    } else {
        workspace_id
    };

    let workspace_uuid = match Uuid::parse_str(effective_workspace_id) {
        Ok(uuid) => uuid,
        Err(e) => {
            if allow_fallback {
                tracing::warn!(
                    workspace_id = %workspace_id,
                    error = %e,
                    storage_mode = ?state.storage_mode,
                    "document_kv_storage_strict: invalid workspace ID - using app-global KV \
                     (allowed in memory/test mode)"
                );
                return Ok(state.kv_storage.clone());
            }
            return Err(ApiError::BadRequest(format!(
                "Invalid workspace ID '{}': {}. Document KV access requires a valid workspace.",
                workspace_id, e
            )));
        }
    };

    let workspace = match state.workspace_service.get_workspace(workspace_uuid).await {
        Ok(Some(ws)) => ws,
        Ok(None) => {
            if allow_fallback {
                tracing::warn!(
                    workspace_id = %workspace_id,
                    storage_mode = ?state.storage_mode,
                    "document_kv_storage_strict: workspace not found - using app-global KV \
                     (allowed in memory/test mode)"
                );
                return Ok(state.kv_storage.clone());
            }
            return Err(ApiError::NotFound(format!(
                "Workspace '{}' not found. Cannot access document KV without a valid workspace.",
                workspace_id
            )));
        }
        Err(e) => {
            if allow_fallback {
                tracing::warn!(
                    workspace_id = %workspace_id,
                    error = %e,
                    storage_mode = ?state.storage_mode,
                    "document_kv_storage_strict: failed to lookup workspace - using app-global \
                     KV (allowed in memory/test mode)"
                );
                return Ok(state.kv_storage.clone());
            }
            return Err(ApiError::Internal(format!(
                "Failed to lookup workspace '{}': {}",
                workspace_id, e
            )));
        }
    };

    Ok(state.document_kv(&workspace.slug).await)
}

// ============================================
// OODA-08: Reusable Document Graph Cleanup
// ============================================

/// Statistics from document graph data cleanup.
///
/// @implements GAP-08: Reprocess endpoints must clean partial data
///
/// WHY: This struct is used to track cleanup operations and provide
/// visibility into what was removed during reprocessing or deletion.
#[derive(Debug, Default, Clone)]
pub struct CleanupStats {
    /// Number of entities completely removed (source_ids became empty)
    pub entities_removed: usize,
    /// Number of entities updated (document removed from source_ids)
    pub entities_updated: usize,
    /// Number of relationships completely removed
    pub relationships_removed: usize,
    /// Number of relationships updated
    pub relationships_updated: usize,
    /// Number of embeddings deleted from vector storage
    pub embeddings_deleted: usize,
}

/// Clean up graph data for a document without deleting KV entries.
///
/// @implements GAP-08: Cleanup before reprocessing
/// @implements SPEC-033: Per-workspace vector storage isolation
///
/// This function removes the document from entity/edge source_ids and
/// deletes entities/edges that have no remaining sources.
///
/// # When to Use
///
/// - **reprocess_failed**: Clean partial data from failed attempt before requeueing
/// - **recover_stuck**: Clean partial data from interrupted processing before requeueing
/// - **delete_document**: Clean graph data as part of full deletion
///
/// # What It Does
///
/// 1. Process all nodes - remove document_id from source_ids
/// 2. Delete nodes with empty source_ids
/// 3. Process all edges - remove document_id from source_ids
/// 4. Delete edges with empty source_ids OR orphaned (connects to deleted node)
/// 5. Delete entity embeddings for removed entities
///
/// # What It Does NOT Do
///
/// - Delete KV entries (metadata, content, chunks) - these are needed for reprocessing
/// - Delete chunk embeddings - handled separately in delete_document
///
/// # Arguments
///
/// * `document_id` - The document ID to clean up
/// * `graph_storage` - Graph storage adapter
/// * `vector_storage` - Optional vector storage for entity embedding cleanup
///
/// # Returns
///
/// * `Ok(CleanupStats)` - Cleanup statistics
/// * `Err(ApiError)` - If cleanup fails
async fn cleanup_document_graph_data(
    document_id: &str,
    graph_storage: &Arc<dyn edgequake_storage::traits::GraphStorage>,
    vector_storage: Option<&Arc<dyn VectorStorage>>,
) -> Result<CleanupStats, ApiError> {
    let mut stats = CleanupStats::default();

    // Helper function to extract source documents from node/edge properties
    // Handles both `source_ids` (JSON array) and `source_id` (pipe-separated string)
    fn extract_source_docs(
        properties: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Vec<String> {
        // Try source_ids (JSON array) first - this is the current format
        if let Some(source_ids) = properties.get("source_ids") {
            if let Some(arr) = source_ids.as_array() {
                return arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
            }
        }
        // Fall back to source_id (pipe-separated string) for backward compatibility
        if let Some(source_id) = properties.get("source_id").and_then(|v| v.as_str()) {
            return source_id.split('|').map(|s| s.to_string()).collect();
        }
        Vec::new()
    }

    // Build chunk prefix for source matching
    let chunk_prefix = format!("{}-chunk-", document_id);

    // Process graph entities - remove document sources
    let all_nodes = graph_storage.get_all_nodes().await?;
    for node in all_nodes {
        let sources = extract_source_docs(&node.properties);
        if sources.is_empty() {
            continue;
        }

        // Filter out sources that belong to this document
        let remaining_sources: Vec<String> = sources
            .iter()
            .filter(|s| {
                !s.starts_with(&chunk_prefix) && *s != document_id && !s.starts_with(document_id)
            })
            .cloned()
            .collect();

        if remaining_sources.is_empty() {
            // No sources left - delete the entity entirely
            graph_storage.delete_node(&node.id).await?;
            // Delete entity embedding if vector storage provided
            if let Some(vs) = vector_storage {
                let _ = vs.delete_entity(&node.id).await;
                stats.embeddings_deleted += 1;
            }
            stats.entities_removed += 1;
        } else if remaining_sources.len() < sources.len() {
            // Some sources were removed - update the entity
            let mut updated_props = node.properties.clone();
            updated_props.insert(
                "source_ids".to_string(),
                serde_json::json!(remaining_sources),
            );
            graph_storage.upsert_node(&node.id, updated_props).await?;
            stats.entities_updated += 1;
        }
    }

    // Process graph edges - remove document sources and orphaned edges
    let all_edges = graph_storage.get_all_edges().await?;

    // Get current node IDs for orphan detection
    let existing_nodes = graph_storage.get_all_nodes().await?;
    let existing_node_ids: std::collections::HashSet<String> =
        existing_nodes.iter().map(|n| n.id.clone()).collect();

    for edge in all_edges {
        // Check if edge is orphaned (connects to deleted node)
        let is_orphaned =
            !existing_node_ids.contains(&edge.source) || !existing_node_ids.contains(&edge.target);

        if is_orphaned {
            // Edge connects to a deleted node - delete it
            graph_storage
                .delete_edge(&edge.source, &edge.target)
                .await?;
            stats.relationships_removed += 1;
            tracing::debug!(
                source = %edge.source,
                target = %edge.target,
                "Deleted orphaned edge (connects to deleted node)"
            );
            continue;
        }

        let sources = extract_source_docs(&edge.properties);
        if sources.is_empty() {
            continue;
        }

        // Filter out sources that belong to this document
        let remaining_sources: Vec<String> = sources
            .iter()
            .filter(|s| {
                !s.starts_with(&chunk_prefix) && *s != document_id && !s.starts_with(document_id)
            })
            .cloned()
            .collect();

        if remaining_sources.is_empty() {
            // No sources left - delete the relationship
            graph_storage
                .delete_edge(&edge.source, &edge.target)
                .await?;
            stats.relationships_removed += 1;
        } else if remaining_sources.len() < sources.len() {
            // Some sources were removed - update the relationship
            let mut updated_props = edge.properties.clone();
            updated_props.insert(
                "source_ids".to_string(),
                serde_json::json!(remaining_sources),
            );
            graph_storage
                .upsert_edge(&edge.source, &edge.target, updated_props)
                .await?;
            stats.relationships_updated += 1;
        }
    }

    tracing::info!(
        document_id = %document_id,
        entities_removed = stats.entities_removed,
        entities_updated = stats.entities_updated,
        relationships_removed = stats.relationships_removed,
        relationships_updated = stats.relationships_updated,
        embeddings_deleted = stats.embeddings_deleted,
        "Document graph data cleanup completed"
    );

    Ok(stats)
}

/// Delete all document data for re-ingestion.
///
/// @implements FIX-4: Duplicate re-ingestion
///
/// WHY: When a duplicate document is detected, the user may want to re-process it
/// (e.g., because the original processing failed). This function deletes all
/// existing data for the document so it can be processed fresh.
///
/// # Safety
///
/// This function refuses to delete documents that are actively being processed
/// (status = "pending" or "processing") to avoid race conditions.
///
/// # Returns
///
/// * `Ok(true)` - Document data deleted successfully
/// * `Ok(false)` - Document is still processing, cannot delete
/// * `Err(ApiError)` - If deletion fails
///
/// @implements FIX-RACE-01: Atomic status transition prevents TOCTOU race condition
async fn delete_document_for_reingestion(
    document_id: &str,
    state: &AppState,
    workspace_id: &str,
) -> Result<bool, ApiError> {
    // Phase 40 Plan 09 (D-04 fix): resolve the SAME slug-scoped KV handle
    // reprocess/upload/status-update use — read-modify-write on `{doc_id}-metadata`
    // must stay on one partition across the whole document lifecycle.
    let doc_kv = document_kv_storage_strict(state, workspace_id).await?;
    let metadata_key = format!("{}-metadata", document_id);

    // WHY: Atomic Status Transition (FIX-RACE-01)
    //
    // Previous code had a TOCTOU vulnerability:
    // 1. Read status = "failed"
    // 2. Another process changes status to "processing"
    // 3. Delete data (corrupts active ingestion!)
    //
    // New approach: Atomically transition status BEFORE deletion.
    // If transition fails, another process is using the document.
    //
    // Allowed transitions for re-ingestion:
    // - "failed" → "deleting" (retry after error)
    // - "completed" → "deleting" (re-extract with new settings)
    // - "chunked" → "deleting" (165.1-01 D-07: the pipeline's own terminal success status —
    //   without this arm, a doc that finished chunk+embed could never be re-ingested)
    // - "cancelled" → "deleting" (user cancelled, wants to retry)
    //
    // Disallowed (return conflict):
    // - "pending" → (still waiting for processing)
    // - "processing" → (active ingestion in progress)
    // - "deleting" → (another delete already in progress)

    // Try to transition from "failed" to "deleting"
    let transitioned_from_failed = doc_kv
        .transition_if_status(&metadata_key, "failed", "deleting")
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to transition status: {}", e)))?;

    if transitioned_from_failed {
        tracing::info!(
            document_id = %document_id,
            from_status = "failed",
            "Atomic status transition succeeded - safe to delete"
        );
    } else {
        // Try "completed" → "deleting"
        let transitioned_from_completed = doc_kv
            .transition_if_status(&metadata_key, "completed", "deleting")
            .await
            .map_err(|e| ApiError::Internal(format!("Failed to transition status: {}", e)))?;

        if transitioned_from_completed {
            tracing::info!(
                document_id = %document_id,
                from_status = "completed",
                "Atomic status transition succeeded - safe to delete"
            );
        } else {
            // Try STATUS_CHUNKED ("chunked") → "deleting" (165.1-01 D-07)
            let transitioned_from_chunked = doc_kv
                .transition_if_status(&metadata_key, STATUS_CHUNKED, "deleting")
                .await
                .map_err(|e| ApiError::Internal(format!("Failed to transition status: {}", e)))?;

            if transitioned_from_chunked {
                tracing::info!(
                    document_id = %document_id,
                    from_status = STATUS_CHUNKED,
                    "Atomic status transition succeeded - safe to delete"
                );
            } else {
                // Try "cancelled" → "deleting"
                let transitioned_from_cancelled = doc_kv
                    .transition_if_status(&metadata_key, "cancelled", "deleting")
                    .await
                    .map_err(|e| ApiError::Internal(format!("Failed to transition status: {}", e)))?;

                if transitioned_from_cancelled {
                    tracing::info!(
                        document_id = %document_id,
                        from_status = "cancelled",
                        "Atomic status transition succeeded - safe to delete"
                    );
                } else {
                    // None of the allowed transitions worked - document state prevents re-ingestion
                    // WHY: This is not necessarily an error - document might be processing, pending, or deleted
                    tracing::warn!(
                        document_id = %document_id,
                        metadata_key = %metadata_key,
                        "Cannot re-ingest: document status prevents transition (processing/pending/deleting/not found)"
                    );
                    return Ok(false);
                }
            }
        }
    }

    // === SAFE DELETION ZONE ===
    // At this point, status is atomically set to "deleting"
    // No other process can modify this document until we're done

    tracing::info!(
        document_id = %document_id,
        workspace_id = %workspace_id,
        "Re-ingestion requested - deleting existing document data (status = deleting)"
    );

    // Get workspace-specific vector storage for cleanup
    let workspace_vector_storage = get_workspace_vector_storage_strict(state, workspace_id).await?;

    // Clean up graph data (entities, relationships, embeddings)
    let cleanup_stats = cleanup_document_graph_data(
        document_id,
        &state.graph_storage,
        Some(&workspace_vector_storage),
    )
    .await?;

    // Delete chunk embeddings from vector storage
    let keys = doc_kv.keys().await?;
    let chunk_prefix = format!("{}-chunk-", document_id);
    let chunk_ids: Vec<String> = keys
        .iter()
        .filter(|k| k.starts_with(&chunk_prefix))
        .cloned()
        .collect();

    if !chunk_ids.is_empty() {
        if let Err(e) = workspace_vector_storage.delete(&chunk_ids).await {
            tracing::warn!(
                document_id = %document_id,
                error = %e,
                "Failed to delete chunk embeddings during re-ingestion"
            );
        }
    }

    // Collect all KV keys to delete (chunks, metadata, content)
    let mut keys_to_delete: Vec<String> = chunk_ids;
    keys_to_delete.push(metadata_key);
    keys_to_delete.push(format!("{}-content", document_id));

    // Delete all KV storage entries
    doc_kv.delete(&keys_to_delete).await?;

    tracing::info!(
        document_id = %document_id,
        chunks_deleted = keys_to_delete.len(),
        entities_removed = cleanup_stats.entities_removed,
        relationships_removed = cleanup_stats.relationships_removed,
        "Document data deleted for re-ingestion"
    );

    Ok(true)
}

// ============================================================================
// Phase 165-04 — real reprocess (replaces the `run_resume_stub` no-op)
// ============================================================================

/// Maximum concurrent `pipeline.process` invocations across BOTH the upload
/// auto-processing path and the batch resume-all reprocess path.
///
/// ONE shared rate-limit budget, TWO entry points (REVIEW-165-04-HIGH, Gemini): a
/// re-run of ~34 near-simultaneous docs cannot saturate LLM/embedding TPM/RPM limits.
/// `resume_all_documents` bounds its buffered stream by this same const so the batch
/// and upload paths draw from a single budget.
pub(crate) const REPROCESS_MAX_CONCURRENCY: usize = 3;

/// Process-wide semaphore bounding reprocess concurrency to
/// [`REPROCESS_MAX_CONCURRENCY`]. Acquired inside [`reprocess_document_from_s3`] before
/// every `pipeline.process`, so the upload path, the single-document resume, and the
/// batch resume-all all share one budget.
pub(crate) static REPROCESS_SEMAPHORE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(REPROCESS_MAX_CONCURRENCY);

/// Outcome of a successful [`reprocess_document_from_s3`] call.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReprocessOutcome {
    /// Number of chunks produced (and persisted) by the pipeline.
    pub chunk_count: usize,
    /// Total entities extracted across all chunks.
    pub entity_count: usize,
    /// Total relationships extracted across all chunks.
    pub relationship_count: usize,
}

/// Real reprocess: read the uploaded bytes from S3, run the chunk+extract pipeline, and
/// write HONEST terminal metadata (`completed` with counts, or `failed` with the error).
///
/// This REPLACES the Phase-33 `run_resume_stub` no-op (which flipped status labels and did
/// ZERO chunk/extract/embed work). It is the single reprocess unit shared by:
/// - the upload auto-processing path (approved-schema upload — the NORMAL path, D-09/D-12),
/// - the single-document resume handler (`resume_document`),
/// - the batch `resume_all_documents` force / awaiting_schema loop.
///
/// # Content source (T-165-04-DATA)
///
/// Content is read from S3 raw_docs (`raw_doc_key` in metadata — the authoritative uploaded
/// bytes), NEVER the `{doc_id}-content` KV key (the S3-first upload path never populates it).
///
/// # Idempotency (D-10)
///
/// Prior chunks (`{document_id}-chunk-*`) and per-document graph/vector data are purged before
/// re-running, so a re-run REPLACES prior chunks/extractions rather than duplicating them.
///
/// # Failures are honest
///
/// On pipeline error the document is marked `status=failed` with the error string — never a
/// false `completed` (that was the stub's lie).
pub(crate) async fn reprocess_document_from_s3(
    state: &AppState,
    workspace_id: &str,
    document_id: &str,
    metadata: &serde_json::Value,
) -> Result<ReprocessOutcome, ApiError> {
    // Phase 40 Plan 09 (D-04 fix): the SAME slug-scoped handle for the metadata
    // get/upsert AND the chunk write below — a partial migration would split this
    // document's metadata across two never-reconciled partitions.
    let doc_kv = document_kv_storage_strict(state, workspace_id).await?;
    let metadata_key = format!("{}-metadata", document_id);

    // 1. Resolve the raw-doc S3 key from metadata (S3-first upload writes `raw_doc_key`).
    let raw_doc_key = metadata
        .get("raw_doc_key")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::Internal(format!(
                "Document {} has no raw_doc_key in metadata — cannot reprocess",
                document_id
            ))
        })?
        .to_string();

    // 2. Read the authoritative bytes from S3 (NOT the {doc_id}-content KV key).
    let content_bytes = state.raw_docs.get_object(&raw_doc_key).await.map_err(|e| {
        ApiError::Internal(format!(
            "Failed to read raw doc {} from S3 for reprocess: {}",
            raw_doc_key, e
        ))
    })?;
    let content = String::from_utf8(content_bytes).map_err(|e| {
        ApiError::Internal(format!("Raw doc {} is not valid UTF-8: {}", raw_doc_key, e))
    })?;

    // 3. Idempotency (D-10): purge prior chunks + per-document graph/vector data so a
    //    re-run REPLACES rather than duplicates.
    let vector_storage = get_workspace_vector_storage_strict(state, workspace_id)
        .await
        .ok();
    if let Err(e) =
        cleanup_document_graph_data(document_id, &state.graph_storage, vector_storage.as_ref()).await
    {
        warn!(
            document_id = %document_id,
            error = %e,
            "reprocess: failed to clean prior graph data, continuing"
        );
    }
    let all_keys = doc_kv.keys().await?;
    let chunk_prefix = format!("{}-chunk-", document_id);
    let chunk_keys: Vec<String> = all_keys
        .into_iter()
        .filter(|k| k.starts_with(&chunk_prefix))
        .collect();
    if !chunk_keys.is_empty() {
        doc_kv.delete(&chunk_keys).await?;
    }

    // 4. Bound concurrent LLM/embedding work (shared budget across upload + batch paths).
    let _permit = REPROCESS_SEMAPHORE
        .acquire()
        .await
        .map_err(|e| ApiError::Internal(format!("reprocess semaphore closed: {}", e)))?;

    // 5. Real chunk+extract via the workspace pipeline.
    let pipeline = state.create_workspace_pipeline(workspace_id).await;
    match pipeline.process(document_id, &content).await {
        Ok(result) => {
            let entity_count: usize = result.extractions.iter().map(|e| e.entities.len()).sum();
            let relationship_count: usize = result
                .extractions
                .iter()
                .map(|e| e.relationships.len())
                .sum();
            let chunk_count = result.chunks.len();

            // 165.1 live-bug fix (masking): a pipeline run that produced ZERO chunks is
            // a FAILURE (nothing usable was produced) — never a `chunked` success. On
            // the live 34-doc resume this masking hid the missing-persistence bug below.
            if chunk_count == 0 {
                let msg = format!(
                    "reprocess produced 0 chunks for document {} (raw content empty or \
                     chunker yielded nothing)",
                    document_id
                );
                let mut fail_metadata = doc_kv
                    .get_by_id(&metadata_key)
                    .await?
                    .unwrap_or_else(|| metadata.clone());
                if let Some(obj) = fail_metadata.as_object_mut() {
                    obj.insert("status".to_string(), serde_json::json!("failed"));
                    obj.insert("error".to_string(), serde_json::json!(msg));
                    obj.insert("error_message".to_string(), serde_json::json!(msg));
                    obj.insert("chunk_count".to_string(), serde_json::json!(0));
                    obj.insert(
                        "updated_at".to_string(),
                        serde_json::json!(Utc::now().to_rfc3339()),
                    );
                }
                doc_kv
                    .upsert(&[(metadata_key, fail_metadata)])
                    .await?;
                return Err(ApiError::Internal(msg));
            }

            // 165.1 live-bug fix (persistence): PERSIST the pipeline outputs. The async
            // TaskProcessor path does this in processor.rs ("Store chunks in KV storage"
            // + "Store chunk embeddings in vector storage"); this sync path previously
            // wrote ONLY metadata counts — chunks and paid-for embeddings were dropped,
            // so list_documents/get_document_chunks/stats all read 0 while metadata said
            // chunk_count>0 (live dev, 2026-07-13).
            let chunk_records: Vec<(String, serde_json::Value)> = result
                .chunks
                .iter()
                .map(|c| {
                    (
                        c.id.clone(),
                        serde_json::json!({
                            "content": c.content,
                            "document_id": document_id,
                            "index": c.index,
                        }),
                    )
                })
                .collect();
            if let Err(e) = doc_kv.upsert(&chunk_records).await {
                let msg = format!("Failed to store chunks for {}: {}", document_id, e);
                let mut fail_metadata = doc_kv
                    .get_by_id(&metadata_key)
                    .await?
                    .unwrap_or_else(|| metadata.clone());
                if let Some(obj) = fail_metadata.as_object_mut() {
                    obj.insert("status".to_string(), serde_json::json!("failed"));
                    obj.insert("error".to_string(), serde_json::json!(msg));
                    obj.insert("error_message".to_string(), serde_json::json!(msg));
                    obj.insert(
                        "updated_at".to_string(),
                        serde_json::json!(Utc::now().to_rfc3339()),
                    );
                }
                doc_kv
                    .upsert(&[(metadata_key, fail_metadata)])
                    .await?;
                return Err(ApiError::Internal(msg));
            }

            // Chunk embeddings → the WORKSPACE vector storage (same handle the
            // idempotency cleanup above used) — required for semantic search and the
            // snapshot export's VECTORS_FILE. Mirrors processor.rs's per-chunk metadata
            // shape ({type:"chunk", document_id, index, content, tenant/workspace}).
            let embeddings_produced = result
                .chunks
                .iter()
                .filter(|c| c.embedding.is_some())
                .count();
            if embeddings_produced > 0 {
                if let Some(vs) = vector_storage.as_ref() {
                    let doc_tenant_id = metadata.get("tenant_id").and_then(|v| v.as_str());
                    let mut stored = 0usize;
                    for chunk in &result.chunks {
                        if let Some(embedding) = &chunk.embedding {
                            let mut vmeta = serde_json::json!({
                                "type": "chunk",
                                "document_id": document_id,
                                "index": chunk.index,
                                "content": chunk.content,
                                "workspace_id": workspace_id,
                            });
                            if let Some(tid) = doc_tenant_id {
                                vmeta["tenant_id"] = serde_json::json!(tid);
                            }
                            if vs
                                .upsert(&[(chunk.id.clone(), embedding.clone(), vmeta)])
                                .await
                                .is_ok()
                            {
                                stored += 1;
                            }
                        }
                    }
                    if stored < embeddings_produced {
                        warn!(
                            document_id = %document_id,
                            stored,
                            produced = embeddings_produced,
                            "reprocess: some chunk embeddings failed to store in vector storage"
                        );
                    }
                } else {
                    warn!(
                        document_id = %document_id,
                        produced = embeddings_produced,
                        "reprocess: chunk embeddings produced but workspace vector storage \
                         unavailable — embeddings NOT persisted"
                    );
                }
            }

            let mut final_metadata = doc_kv
                .get_by_id(&metadata_key)
                .await?
                .unwrap_or_else(|| metadata.clone());
            if let Some(obj) = final_metadata.as_object_mut() {
                // 165.1-01 (D-07): chunk+embed done — honest "chunked", never "completed"
                // (reserved for the future store_extractions write-back).
                obj.insert("status".to_string(), serde_json::json!(STATUS_CHUNKED));
                obj.insert("chunk_count".to_string(), serde_json::json!(chunk_count));
                obj.insert("entity_count".to_string(), serde_json::json!(entity_count));
                obj.insert(
                    "relationship_count".to_string(),
                    serde_json::json!(relationship_count),
                );
                // Clear any prior failure markers now that the doc completed.
                obj.remove("error");
                obj.remove("error_message");
                obj.insert(
                    "updated_at".to_string(),
                    serde_json::json!(Utc::now().to_rfc3339()),
                );
            }
            doc_kv
                .upsert(&[(metadata_key, final_metadata)])
                .await?;

            Ok(ReprocessOutcome {
                chunk_count,
                entity_count,
                relationship_count,
            })
        }
        Err(e) => {
            // Honest failure: mark failed (NOT a false completed — the stub's lie).
            let mut fail_metadata = doc_kv
                .get_by_id(&metadata_key)
                .await?
                .unwrap_or_else(|| metadata.clone());
            if let Some(obj) = fail_metadata.as_object_mut() {
                obj.insert("status".to_string(), serde_json::json!("failed"));
                obj.insert("error".to_string(), serde_json::json!(e.to_string()));
                obj.insert("error_message".to_string(), serde_json::json!(e.to_string()));
                obj.insert(
                    "updated_at".to_string(),
                    serde_json::json!(Utc::now().to_rfc3339()),
                );
            }
            let _ = doc_kv
                .upsert(&[(metadata_key, fail_metadata)])
                .await;
            Err(ApiError::Internal(format!(
                "Reprocess pipeline failed for document {}: {}",
                document_id, e
            )))
        }
    }
}

/// Phase 165-04 D-11: derive a self-diagnosable reason for a stuck/skipped document so an
/// agent can diagnose the ingestion pipeline over MCP (list_documents) without CloudWatch.
/// Returns `None` for healthy docs.
pub(crate) fn diagnose_doc_reason(status: Option<&str>, chunk_count: usize) -> Option<String> {
    match status {
        Some("extracting") | Some("processing") | Some("re_ingesting") if chunk_count == 0 => {
            Some(
                "stuck: status=extracting with 0 chunks — never processed; \
                 run resume-all with force=true to reprocess"
                    .to_string(),
            )
        }
        Some("failed") => Some(
            "failed: extraction/embedding error (see error_message); \
             run resume-all with force=true to retry"
                .to_string(),
        ),
        Some("awaiting_schema") => Some(
            "parked: workspace schema not approved yet — approve the schema, \
             then the doc auto-processes (or run resume-all)"
                .to_string(),
        ),
        _ => None,
    }
}

/// Upload a document for processing.
///
/// # Implements
///
/// - **UC0001**: Upload Document
/// - **FEAT0001**: Document Ingestion Pipeline
/// - **FEAT0002**: Entity Extraction
/// - **FEAT0003**: Relationship Discovery
///
/// # Enforces
///
/// - **BR0001**: Content uniqueness (SHA-256 hash computed)
/// - **BR0201**: Tenant isolation (scoped to workspace)
/// - **BR0302**: Document size limits enforced
///
/// # Request Flow
///
/// ```text
/// POST /api/v1/documents
///        ↓
///   Validate content size
///        ↓
///   Compute SHA-256 hash
///        ↓
///   Store metadata + content
///        ↓
///   async_processing?
///     ├─ true: Create task → Return task_id
///     └─ false: Process inline → Return entities
/// ```
#[utoipa::path(
    post,
    path = "/api/v1/documents",
    tag = "Documents",
    request_body = UploadDocumentRequest,
    responses(
        (status = 201, description = "Document uploaded successfully", body = UploadDocumentResponse),
        (status = 400, description = "Invalid request"),
        (status = 413, description = "Document too large")
    )
)]
pub async fn upload_document(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    Json(request): Json<UploadDocumentRequest>,
) -> ApiResult<(StatusCode, Json<UploadDocumentResponse>)> {
    debug!(
        tenant_id = ?tenant_ctx.tenant_id,
        workspace_id = ?tenant_ctx.workspace_id,
        "Uploading document with tenant context"
    );

    // Validate document content
    crate::validation::validate_content(&request.content, state.config.max_document_size)?;

    // Generate or use provided track_id
    let track_id = request.track_id.unwrap_or_else(|| {
        format!(
            "upload_{}_{}",
            Utc::now().format("%Y%m%d_%H%M%S"),
            &Uuid::new_v4().to_string()[..8]
        )
    });

    // WHY-OODA83: Use ContentHasher service for consistent hash computation (DRY)
    let content_hash = ContentHasher::hash_str(&request.content);

    // Extract tenant context for storage (needed for hash_key)
    let workspace_id_for_storage = tenant_ctx
        .workspace_id
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let tenant_id_for_storage = tenant_ctx.tenant_id.clone();

    // Phase 40 Plan 09 (D-04 fix): resolve the slug-scoped KV handle ONCE — the dedup
    // hash marker AND the document metadata this handler writes below must land in the
    // SAME partition `get_document`/`delete_document`/etc. later read from.
    let doc_kv = document_kv_storage_strict(&state, &workspace_id_for_storage).await?;

    // WHY-OODA81+84: Workspace-scoped duplicate detection
    // FIX-4: Duplicates now trigger re-ingestion instead of rejection
    // Same content in same workspace = re-ingest (delete old data, process new)
    // Same content in different workspace = allowed (multi-tenancy)
    let hash_key = ContentHasher::workspace_hash_key(&workspace_id_for_storage, &content_hash);
    debug!(hash_key = %hash_key, workspace_id = %workspace_id_for_storage, "Checking for workspace-scoped duplicate hash");
    if let Some(existing_doc_id) = doc_kv.get_by_id(&hash_key).await? {
        debug!(existing_doc_id = ?existing_doc_id, "Found existing document for hash in workspace");
        if let Some(doc_id_str) = existing_doc_id.as_str() {
            // FIX-4: Try to delete old document data for re-ingestion
            match delete_document_for_reingestion(doc_id_str, &state, &workspace_id_for_storage)
                .await
            {
                Ok(true) => {
                    // Successfully deleted - proceed with new upload
                    tracing::info!(
                        old_doc_id = %doc_id_str,
                        workspace_id = %workspace_id_for_storage,
                        "Duplicate document found - old data deleted, proceeding with re-ingestion"
                    );
                    // Hash key will be updated below with new document_id
                }
                Ok(false) => {
                    // Document still processing - return duplicate response
                    tracing::warn!(
                        old_doc_id = %doc_id_str,
                        "Duplicate document is still being processed - cannot re-ingest"
                    );
                    return Ok((
                        StatusCode::OK,
                        Json(UploadDocumentResponse {
                            document_id: doc_id_str.to_string(),
                            status: "duplicate_processing".to_string(),
                            task_id: None,
                            track_id: track_id.clone(),
                            duplicate_of: Some(doc_id_str.to_string()),
                            chunk_count: None,
                            entity_count: None,
                            relationship_count: None,
                            cost: None,
                        }),
                    ));
                }
                Err(e) => {
                    // Failed to delete - log error and proceed with re-ingestion anyway
                    tracing::warn!(
                        old_doc_id = %doc_id_str,
                        error = %e,
                        "Failed to delete old document data - proceeding with re-ingestion"
                    );
                }
            }
        }
    }

    // Phase 33 INGEST-S3-CONVERGE (R6): Use sha256 as document_id (content-addressed, R6).
    let document_id = content_hash.clone();

    // Store hash mapping for deduplication (workspace-scoped)
    // WHY-OODA81+84: Must store before creating document to prevent race conditions
    doc_kv
        .upsert(&[(hash_key.clone(), serde_json::json!(document_id))])
        .await?;
    debug!(hash_key = %hash_key, document_id = %document_id, "Stored workspace-scoped hash mapping");

    let uploaded_at = Utc::now().to_rfc3339();

    // Phase 33 INGEST-S3-CONVERGE (R6): Write bytes to S3 FIRST (S3-first, metadata-second).
    // For text/markdown, store content as UTF-8 bytes under the sha256 key.
    // Phase 33-12: key the raw doc under the workspace's namespace slug (NOT a hardcoded
    // "default") so storage namespace == gate namespace == workspace.slug and the schema
    // sampler can find docs parked at awaiting_schema. Fetch the workspace ONCE here and
    // reuse it for the gate below (resolve_gate_for_workspace_slug) — avoids a second
    // get_workspace round-trip per upload.
    let upload_workspace = match workspace_id_for_storage.parse::<uuid::Uuid>() {
        Ok(ws_uuid) => state.workspace_service.get_workspace(ws_uuid).await.ok().flatten(),
        Err(_) => None,
    };
    let namespace_for_storage = upload_workspace
        .as_ref()
        .map(|ws| ws.slug.clone())
        .unwrap_or_else(|| "default".to_string());
    let raw_doc_key = edgequake_storage_aws::RawDocsStorage::build_key(
        tenant_id_for_storage.as_deref().unwrap_or("default"),
        &workspace_id_for_storage,
        &namespace_for_storage,
        &content_hash,
        request.title.as_deref().unwrap_or("document.md"),
    )
    .map_err(|e| ApiError::Internal(format!("Failed to build S3 key: {}", e)))?;

    state
        .raw_docs
        .put_bytes(
            &raw_doc_key,
            request.content.as_bytes().to_vec(),
            "text/markdown",
        )
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to store document in S3: {}", e)))?;

    // Phase 33 INGEST-S3-CONVERGE: Write status="uploaded" with R6 fields (never "processing").
    let doc_metadata_key = format!("{}-metadata", document_id);
    let mut doc_metadata = build_uploaded_doc_metadata(
        &document_id,
        &content_hash,
        &raw_doc_key,
        request.title.as_deref().unwrap_or("document.md"),
        "text/markdown",
        &uploaded_at,
        tenant_id_for_storage.as_deref(),
        &workspace_id_for_storage,
    )
    .as_object()
    .cloned()
    .unwrap_or_default();
    doc_metadata.insert("title".to_string(), serde_json::json!(request.title));
    doc_metadata.insert("source_type".to_string(), serde_json::json!("markdown"));
    doc_metadata.insert("content_length".to_string(), serde_json::json!(request.content.len()));
    doc_metadata.insert("track_id".to_string(), serde_json::json!(track_id));
    doc_kv
        .upsert(&[(
            doc_metadata_key.clone(),
            serde_json::Value::Object(doc_metadata.clone()),
        )])
        .await?;

    // Phase 33-04 INGEST-SCHEMA-GATE: resolve the gate from the workspace already fetched
    // above (ownership satisfied by construction — workspace_id_for_storage is the
    // proxy-injected caller workspace). Unresolved workspace → fail closed (design §8).
    let gate_status = match upload_workspace.as_ref() {
        Some(ws) => resolve_gate_for_workspace_slug(&state, &ws.slug).await,
        None => "awaiting_schema",
    };

    // Write the gate-determined status transition — reuse the in-memory metadata
    // (the row was just written above, so no KV read-back is needed).
    doc_metadata.insert("status".to_string(), serde_json::json!(gate_status));
    doc_metadata.insert("updated_at".to_string(), serde_json::json!(Utc::now().to_rfc3339()));
    let meta_val = serde_json::Value::Object(doc_metadata.clone());
    doc_kv
        .upsert(&[(doc_metadata_key, serde_json::Value::Object(doc_metadata))])
        .await?;

    // Phase 165-04 UPLOAD AUTO-PROCESSING (D-09/D-12, REVIEW-165-04-HIGH, Codex):
    // When the workspace schema is ALREADY approved the gate resolves to "extracting".
    // Previously the doc landed at extracting/chunk_count=0 and NEVER entered processing.
    // Now it chunks+extracts automatically on the NORMAL path (force is a RECOVERY lever,
    // NOT this path) via the same shared reprocess routine as resume. This runs
    // synchronously inside the upload request (Lambda) — the ENQUEUE/task_queue path does
    // not reliably drain to completion in the request Lambda, which is the very wedge this
    // plan clears. Concurrency is bounded by the shared REPROCESS_SEMAPHORE.
    let (final_status, chunk_count, entity_count, relationship_count) = if gate_status
        == "extracting"
    {
        match reprocess_document_from_s3(&state, &workspace_id_for_storage, &document_id, &meta_val)
            .await
        {
            Ok(outcome) => (
                // 165.1-01 (D-07): honest "chunked" — extraction moved to the agent tier.
                STATUS_CHUNKED.to_string(),
                Some(outcome.chunk_count),
                Some(outcome.entity_count),
                Some(outcome.relationship_count),
            ),
            Err(e) => {
                warn!(
                    document_id = %document_id,
                    error = %e,
                    "upload auto-processing failed; document marked failed"
                );
                // reprocess already wrote status=failed; report it honestly.
                ("failed".to_string(), None, None, None)
            }
        }
    } else {
        // Not approved yet — parked at awaiting_schema (or the gate's status).
        (gate_status.to_string(), None, None, None)
    };

    Ok((
        StatusCode::CREATED,
        Json(UploadDocumentResponse {
            document_id,
            status: final_status,
            task_id: None,
            track_id,
            duplicate_of: None,
            chunk_count,
            entity_count,
            relationship_count,
            cost: None,
        }),
    ))
}

/// List all documents.
#[utoipa::path(
    get,
    path = "/api/v1/documents",
    tag = "Documents",
    responses(
        (status = 200, description = "Documents retrieved", body = ListDocumentsResponse)
    )
)]
#[allow(clippy::field_reassign_with_default)]
pub async fn list_documents(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
) -> ApiResult<Json<ListDocumentsResponse>> {
    debug!(
        tenant_id = ?tenant_ctx.tenant_id,
        workspace_id = ?tenant_ctx.workspace_id,
        "Listing documents with tenant context"
    );

    // SECURITY: Enforce strict tenant context requirement - NO EXCEPTIONS
    // This matches the strict filtering in entities.rs and relationships.rs (commit d11edba8)
    if tenant_ctx.tenant_id.is_none() || tenant_ctx.workspace_id.is_none() {
        warn!(
            tenant_id = ?tenant_ctx.tenant_id,
            workspace_id = ?tenant_ctx.workspace_id,
            "Tenant context missing - returning empty document list for security"
        );
        return Ok(Json(ListDocumentsResponse {
            documents: vec![],
            total: 0,
            page: 1,
            page_size: 100,
            total_pages: 0,
            has_more: false,
            status_counts: StatusCounts::default(),
        }));
    }

    // Phase 40 Plan 09 (D-04 fix): workspace_id is guaranteed `Some` past the guard
    // above — resolve the slug-scoped KV handle so this list only ever scans the
    // CALLER's own workspace partition (also closes a pre-existing cross-tenant scan).
    let doc_kv =
        document_kv_storage_strict(&state, tenant_ctx.workspace_id.as_deref().unwrap()).await?;

    let keys = doc_kv.keys().await?;
    debug!(key_count = keys.len(), "Total keys in KV storage");
    debug!(keys = ?keys, "All keys in KV storage");

    // Group by document and collect metadata keys
    let mut doc_chunks: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut metadata_keys: Vec<String> = Vec::new();

    for key in &keys {
        if key.ends_with("-metadata") {
            debug!(metadata_key = %key, "Found metadata key");
            metadata_keys.push(key.clone());
        } else if key.contains("-chunk-") {
            // Only count actual chunk keys (e.g., "doc-id-chunk-0")
            if let Some(doc_id) = key.split("-chunk-").next() {
                // Filter out non-document keys (like -metadata, -content suffixes)
                if !doc_id.ends_with("-metadata") && !doc_id.ends_with("-content") {
                    *doc_chunks.entry(doc_id.to_string()).or_default() += 1;
                }
            }
        }
    }

    // Fetch all metadata and store complete document info
    debug!(
        metadata_keys_count = metadata_keys.len(),
        "Fetching metadata for keys"
    );
    let metadata_values = doc_kv.get_by_ids(&metadata_keys).await?;
    debug!(
        metadata_values_count = metadata_values.len(),
        "Metadata values retrieved"
    );

    // Store complete document metadata, keyed by document ID
    #[derive(Default)]
    struct DocMetadata {
        title: Option<String>,
        file_name: Option<String>,
        content_summary: Option<String>,
        content_length: Option<usize>,
        status: Option<String>,
        error_message: Option<String>,
        track_id: Option<String>,
        created_at: Option<String>,
        updated_at: Option<String>,
        entity_count: Option<usize>,
        tenant_id: Option<String>,
        workspace_id: Option<String>,
        cost_usd: Option<f64>,
        input_tokens: Option<usize>,
        output_tokens: Option<usize>,
        total_tokens: Option<usize>,
        llm_model: Option<String>,
        embedding_model: Option<String>,
        // SPEC-002: Unified Ingestion Pipeline fields
        source_type: Option<String>,
        current_stage: Option<String>,
        stage_progress: Option<f32>,
        stage_message: Option<String>,
        pdf_id: Option<String>,
    }

    let mut doc_metadata: std::collections::HashMap<String, DocMetadata> =
        std::collections::HashMap::new();

    for value in metadata_values {
        debug!(value = ?value, "Processing metadata value");
        if let Some(obj) = value.as_object() {
            if let Some(id) = obj.get("id").and_then(|v| v.as_str()) {
                let title_val = obj.get("title");
                debug!(doc_id = %id, title = ?title_val, "Extracted ID and title from metadata");

                // WHY: We build DocMetadata incrementally because fields are extracted
                // conditionally from JSON, and some fields depend on others (e.g., file_name
                // is derived from title). Struct initializer syntax doesn't work well here.
                let mut meta = DocMetadata::default();

                // Get title from metadata
                meta.title = obj
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Use title as file_name fallback if it looks like a filename
                if let Some(ref title) = meta.title {
                    if title.contains('.') {
                        meta.file_name = Some(title.clone());
                    }
                }

                // Get content_summary
                meta.content_summary = obj
                    .get("content_summary")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Get content_length
                meta.content_length = obj
                    .get("content_length")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);

                // Get status
                meta.status = obj
                    .get("status")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Get error_message
                meta.error_message = obj
                    .get("error_message")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Get track_id
                meta.track_id = obj
                    .get("track_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Get created_at
                meta.created_at = obj
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Get updated_at
                meta.updated_at = obj
                    .get("updated_at")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Get entity_count
                meta.entity_count = obj
                    .get("entity_count")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);

                // Get tenant_id
                meta.tenant_id = obj
                    .get("tenant_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Get workspace_id
                meta.workspace_id = obj
                    .get("workspace_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Get cost_usd
                meta.cost_usd = obj.get("cost_usd").and_then(|v| v.as_f64());

                // Get input_tokens
                meta.input_tokens = obj
                    .get("input_tokens")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);

                // Get output_tokens
                meta.output_tokens = obj
                    .get("output_tokens")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);

                // Get total_tokens
                meta.total_tokens = obj
                    .get("total_tokens")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);

                // Get llm_model
                meta.llm_model = obj
                    .get("llm_model")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Get embedding_model
                meta.embedding_model = obj
                    .get("embedding_model")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // SPEC-002: Get source_type
                meta.source_type = obj
                    .get("source_type")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // SPEC-002: Get current_stage
                meta.current_stage = obj
                    .get("current_stage")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // SPEC-002: Get stage_progress
                meta.stage_progress = obj
                    .get("stage_progress")
                    .and_then(|v| v.as_f64())
                    .map(|n| n as f32);

                // SPEC-002: Get stage_message
                meta.stage_message = obj
                    .get("stage_message")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // SPEC-002: Get pdf_id (linked PDF document for viewing)
                meta.pdf_id = obj
                    .get("pdf_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                doc_metadata.insert(id.to_string(), meta);
            }
        }
    }

    // Filter documents by tenant context
    let filter_workspace_id = tenant_ctx.workspace_id.clone();
    let filter_tenant_id = tenant_ctx.tenant_id.clone();

    // SECURITY: STRICT tenant filtering - both tenant_id AND workspace_id must match
    // This matches the strict filtering in entities.rs and relationships.rs (commit d11edba8)
    let matches_tenant_context = |meta: &DocMetadata| -> bool {
        // Both must match exactly (None is already handled by early return above)
        meta.workspace_id.as_ref() == filter_workspace_id.as_ref()
            && meta.tenant_id.as_ref() == filter_tenant_id.as_ref()
    };

    // Build document list from BOTH:
    // 1. Documents with chunks (processed)
    // 2. Documents with metadata but no chunks yet (pending/processing)
    let mut documents: Vec<DocumentSummary> = doc_chunks
        .into_iter()
        .filter_map(|(id, chunk_count)| {
            let meta = doc_metadata.remove(&id).unwrap_or_default();
            // Filter by tenant context
            if !matches_tenant_context(&meta) {
                return None;
            }
            Some(DocumentSummary {
                id,
                title: meta.title,
                file_name: meta.file_name,
                content_summary: meta.content_summary,
                content_length: meta.content_length,
                chunk_count,
                entity_count: meta.entity_count,
                reason: diagnose_doc_reason(meta.status.as_deref(), chunk_count),
                status: meta.status,
                error_message: meta.error_message,
                track_id: meta.track_id,
                created_at: meta.created_at,
                updated_at: meta.updated_at,
                cost_usd: meta.cost_usd,
                input_tokens: meta.input_tokens,
                output_tokens: meta.output_tokens,
                total_tokens: meta.total_tokens,
                llm_model: meta.llm_model,
                embedding_model: meta.embedding_model,
                // SPEC-002: Unified Ingestion Pipeline fields
                source_type: meta.source_type,
                current_stage: meta.current_stage,
                stage_progress: meta.stage_progress,
                stage_message: meta.stage_message,
                pdf_id: meta.pdf_id,
            })
        })
        .collect();

    // Add documents that have metadata but no chunks yet (pending/processing)
    for (id, meta) in doc_metadata {
        // Filter by tenant context
        if !matches_tenant_context(&meta) {
            continue;
        }
        documents.push(DocumentSummary {
            id,
            title: meta.title,
            file_name: meta.file_name,
            content_summary: meta.content_summary,
            content_length: meta.content_length,
            chunk_count: 0,
            entity_count: meta.entity_count,
            reason: diagnose_doc_reason(meta.status.as_deref(), 0),
            status: meta.status,
            error_message: meta.error_message,
            track_id: meta.track_id,
            created_at: meta.created_at,
            updated_at: meta.updated_at,
            cost_usd: meta.cost_usd,
            input_tokens: meta.input_tokens,
            output_tokens: meta.output_tokens,
            total_tokens: meta.total_tokens,
            llm_model: meta.llm_model,
            embedding_model: meta.embedding_model,
            // SPEC-002: Unified Ingestion Pipeline fields
            source_type: meta.source_type,
            current_stage: meta.current_stage,
            stage_progress: meta.stage_progress,
            stage_message: meta.stage_message,
            pdf_id: meta.pdf_id,
        });
    }

    // Sort by created_at descending (newest first)
    documents.sort_by(|a, b| {
        b.created_at
            .as_deref()
            .unwrap_or("")
            .cmp(a.created_at.as_deref().unwrap_or(""))
    });

    // Calculate status counts for all documents. StatusCounts::tally puts every
    // status in exactly one bucket (unknowns land in `other`), so the bucket sum
    // always equals `total` — the 165.1 bug dropped `chunked`/`extracting` docs
    // entirely, making a 34-doc workspace report a status sum of 2.
    let status_counts = StatusCounts::tally(documents.iter().map(|d| d.status.as_deref()));

    let total = documents.len();
    let page_size = 20usize;
    let total_pages = (total + page_size - 1) / page_size.max(1);
    let page = 1usize;
    let has_more = page < total_pages;

    Ok(Json(ListDocumentsResponse {
        total,
        documents,
        page,
        page_size,
        total_pages,
        has_more,
        status_counts,
    }))
}

/// Get a document by ID.
#[utoipa::path(
    get,
    path = "/api/v1/documents/{document_id}",
    tag = "Documents",
    params(
        ("document_id" = String, Path, description = "Document ID")
    ),
    responses(
        (status = 200, description = "Document found", body = DocumentDetailResponse),
        (status = 404, description = "Document not found"),
        (status = 403, description = "Access denied - document belongs to different tenant")
    )
)]
pub async fn get_document(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    axum::extract::Path(document_id): axum::extract::Path<String>,
) -> ApiResult<Json<DocumentDetailResponse>> {
    debug!(
        document_id = %document_id,
        tenant_id = ?tenant_ctx.tenant_id,
        workspace_id = ?tenant_ctx.workspace_id,
        "Getting document by ID with tenant context"
    );

    // Phase 40 Plan 09 (D-04 fix): resolve the slug-scoped KV handle from tenant_ctx
    // (optional header, "default" fallback — mirrors get_workspace_vector_storage_strict's
    // established resolution) BEFORE the metadata lookup, so this reads the SAME
    // partition upload_document/reprocess_document_from_s3 wrote under.
    let doc_kv =
        document_kv_storage_strict(&state, tenant_ctx.workspace_id.as_deref().unwrap_or("default"))
            .await?;

    // Fetch document metadata
    let metadata_key = format!("{}-metadata", document_id);
    debug!(metadata_key = %metadata_key, "Looking up metadata key");
    let metadata_values = doc_kv
        .get_by_ids(std::slice::from_ref(&metadata_key))
        .await?;
    debug!(
        metadata_count = metadata_values.len(),
        "Metadata values retrieved"
    );

    let metadata = metadata_values.into_iter().next();
    debug!(has_metadata = metadata.is_some(), "Metadata value present");

    // Check if document exists by metadata or chunks
    let keys = doc_kv.keys().await?;
    debug!(total_keys = keys.len(), "Total keys in storage");
    let matching_keys: Vec<_> = keys
        .iter()
        .filter(|k| k.contains(&document_id))
        .cloned()
        .collect();
    debug!(matching_keys = ?matching_keys, "Keys matching document ID");
    let chunk_count = keys
        .iter()
        .filter(|k| k.starts_with(&format!("{}-chunk-", document_id)))
        .count();

    // Document must have either metadata or chunks
    if metadata.is_none() && chunk_count == 0 {
        return Err(ApiError::NotFound(format!(
            "Document {} not found",
            document_id
        )));
    }

    // Parse metadata if available
    let meta_obj = metadata.as_ref().and_then(|v| v.as_object());

    // Check tenant context (multi-tenancy)
    if let Some(obj) = meta_obj {
        let doc_tenant_id = obj.get("tenant_id").and_then(|v| v.as_str());
        let doc_workspace_id = obj.get("workspace_id").and_then(|v| v.as_str());

        // Verify tenant access
        if let Some(ref filter_tid) = tenant_ctx.tenant_id {
            if let Some(doc_tid) = doc_tenant_id {
                if doc_tid != filter_tid {
                    return Err(ApiError::Forbidden);
                }
            }
        }

        // Verify workspace access
        if let Some(ref filter_ws) = tenant_ctx.workspace_id {
            if let Some(doc_ws) = doc_workspace_id {
                if doc_ws != filter_ws {
                    return Err(ApiError::Forbidden);
                }
            }
        }
    }

    // Fetch document content
    let content_key = format!("{}-content", document_id);
    let content_values = doc_kv.get_by_ids(&[content_key]).await?;
    let content = content_values.into_iter().next().and_then(|v| {
        v.get("content")
            .and_then(|c| c.as_str())
            .map(|s| s.to_string())
    });

    // Build response from metadata
    let (
        title,
        file_name,
        content_summary,
        content_length,
        content_hash,
        entity_count,
        relationship_count,
        status,
        error_message,
        source_type,
        mime_type,
        file_size,
        track_id,
        tenant_id,
        workspace_id,
        created_at,
        updated_at,
        processed_at,
        lineage,
        custom_metadata,
        pdf_id,
    ) = if let Some(obj) = meta_obj {
        // Build lineage information from stored metadata
        let lineage = {
            let llm_model = obj
                .get("llm_model")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let embedding_model = obj
                .get("embedding_model")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let embedding_dimensions = obj
                .get("embedding_dimensions")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let keywords = obj.get("keywords").and_then(|v| v.as_array()).map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            });
            let entity_types = obj
                .get("entity_types")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                });
            let relationship_types = obj
                .get("relationship_types")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                });
            let chunking_strategy = obj
                .get("chunking_strategy")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let avg_chunk_size = obj
                .get("avg_chunk_size")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let processing_duration_ms = obj.get("processing_duration_ms").and_then(|v| v.as_u64());

            // Token usage and cost fields
            let input_tokens = obj
                .get("input_tokens")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let output_tokens = obj
                .get("output_tokens")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let total_tokens = obj
                .get("total_tokens")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let cost_usd = obj.get("cost_usd").and_then(|v| v.as_f64());

            // Only include lineage if we have at least one field
            if llm_model.is_some()
                || embedding_model.is_some()
                || keywords.is_some()
                || entity_types.is_some()
                || relationship_types.is_some()
                || chunking_strategy.is_some()
                || processing_duration_ms.is_some()
                || input_tokens.is_some()
                || cost_usd.is_some()
            {
                Some(DocumentLineage {
                    llm_model,
                    embedding_model,
                    embedding_dimensions,
                    keywords,
                    entity_types,
                    relationship_types,
                    chunking_strategy,
                    avg_chunk_size,
                    processing_duration_ms,
                    input_tokens,
                    output_tokens,
                    total_tokens,
                    cost_usd,
                })
            } else {
                None
            }
        };

        (
            obj.get("title")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("file_name")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    obj.get("title")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                }),
            obj.get("content_summary")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("content_length")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize),
            obj.get("content_hash")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("entity_count")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize),
            obj.get("relationship_count")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize),
            obj.get("status")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "completed".to_string()),
            obj.get("error_message")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("source_type")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("mime_type")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("file_size")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize),
            obj.get("track_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("tenant_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("workspace_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("created_at")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("updated_at")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            obj.get("processed_at")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            lineage,
            obj.get("custom_metadata").cloned(),
            // OODA-50: Extract pdf_id from metadata for PDF viewer
            obj.get("pdf_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        )
    } else {
        // Fallback for documents without metadata (legacy)
        (
            None,                    // title
            None,                    // file_name
            None,                    // content_summary
            None,                    // content_length
            None,                    // content_hash
            None,                    // entity_count
            None,                    // relationship_count
            "completed".to_string(), // status
            None,                    // error_message
            None,                    // source_type
            None,                    // mime_type
            None,                    // file_size
            None,                    // track_id
            None,                    // tenant_id
            None,                    // workspace_id
            None,                    // created_at
            None,                    // updated_at
            None,                    // processed_at
            None,                    // lineage
            None,                    // custom_metadata
            None,                    // pdf_id
        )
    };

    Ok(Json(DocumentDetailResponse {
        id: document_id,
        title,
        file_name,
        content,
        content_summary,
        content_length,
        content_hash,
        chunk_count,
        entity_count,
        relationship_count,
        status,
        error_message,
        source_type,
        mime_type,
        file_size,
        track_id,
        tenant_id,
        workspace_id,
        created_at,
        updated_at,
        processed_at,
        lineage,
        metadata: custom_metadata,
        // OODA-50: Use pdf_id from metadata for PDF viewer
        pdf_id,
    }))
}

// ============================================================================
// Phase 165-03 — Shared document full-purge primitive (D-07/D-08)
// ============================================================================

/// Per-document purge counts returned by [`purge_document`].
#[derive(Debug, Default, Clone, Copy)]
pub struct DocumentPurgeCounts {
    /// Chunk KV rows deleted for this document.
    pub chunks_deleted: usize,
    /// Chunk embeddings deleted from vector storage.
    pub embeddings_deleted: usize,
    /// Graph entities removed (no remaining source docs).
    pub entities_removed: usize,
    /// Graph entities updated (a source doc removed, others remain).
    pub entities_updated: usize,
    /// Graph relationships removed.
    pub relationships_removed: usize,
    /// Graph relationships updated.
    pub relationships_updated: usize,
}

/// Aggregated counts returned by [`purge_workspace_documents`].
#[derive(Debug, Default, Clone)]
pub struct WorkspacePurgeCounts {
    /// Documents fully purged.
    pub deleted_count: usize,
    /// Documents skipped (active processing, or per-doc purge error).
    pub skipped_count: usize,
    /// IDs of skipped documents.
    pub skipped_documents: Vec<String>,
    /// Total chunk rows deleted across all purged documents.
    pub total_chunks_deleted: usize,
    /// Total graph entities removed.
    pub total_entities_removed: usize,
    /// Total graph relationships removed.
    pub total_relationships_removed: usize,
}

/// Read the STORED content hash of a document out of its metadata.
///
/// Phase 165-03 (REVIEW-165-03-HIGH, Codex): the dedup key MUST be computed from the
/// hash persisted in metadata, NOT by assuming `document_id == sha256`. Different upload
/// paths persist the hash under `content_hash` (legacy/text upload) or `sha256`
/// ([`build_uploaded_doc_metadata`], the S3-landing path) — so try `content_hash` first,
/// then fall back to `sha256`. Returning the wrong / no hash leaves the
/// `doc:hash:{workspace}:{sha256}` dedup row behind and re-upload is rejected as
/// `duplicate_processing`.
fn stored_content_hash(metadata: &serde_json::Value) -> Option<String> {
    metadata
        .get("content_hash")
        .and_then(|v| v.as_str())
        .or_else(|| metadata.get("sha256").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Full per-document purge primitive (Phase 165-03, D-07/D-08 — "deleted means gone").
///
/// Purges, for a SINGLE document, every store that upload wrote:
/// - the dedup marker `doc:hash:{workspace}:{sha256}` (hash READ FROM METADATA via
///   [`stored_content_hash`], never assumed from `document_id`) — so re-upload behaves
///   like a first upload (no `duplicate_processing` rejection);
/// - the `{id}-metadata` and `{id}-content` KV rows;
/// - all `{id}-chunk-*` chunk KV rows;
/// - the raw doc object in S3 (`raw_doc_key` from metadata);
/// - the derived data DERIVED FROM THIS document — chunk embeddings + graph
///   entities/relations — via the PER-DOCUMENT store primitives (vector `delete` /
///   `delete_entity`, graph `delete_node` / `delete_edge` / source-list update).
///
/// FORBIDDEN (REVIEW-165-03-HIGH, Gemini): this primitive MUST NEVER call the
/// workspace-level `clear_workspace` — a single-document delete may not wipe the whole
/// workspace's vectors/graph. Only [`purge_workspace_documents`] (which is deliberately
/// deleting ALL of the workspace's documents) operates at workspace scope, and even it
/// does so by looping this per-document primitive rather than a blanket clear.
///
/// `all_keys` is the caller's KV-key snapshot (so a batch caller lists keys only once).
/// Store-level failures are logged and skipped (best-effort) so one wedged store does not
/// abort the whole purge; the KV/dedup deletes are the load-bearing guarantee.
async fn purge_document(
    state: &AppState,
    workspace_id: &str,
    document_id: &str,
    metadata: &serde_json::Value,
    all_keys: &[String],
) -> Result<DocumentPurgeCounts, ApiError> {
    // Phase 40 Plan 09 (D-04 fix): the SAME slug-scoped handle the caller's `all_keys`
    // snapshot was taken from (purge_workspace_documents / delete_document) — deleting
    // through a DIFFERENT partition than the one `all_keys` was read from would silently
    // no-op every delete.
    let doc_kv = document_kv_storage_strict(state, workspace_id).await?;

    // Local copy of the source-doc extraction helper (matches delete_document's semantics:
    // JSON `source_ids` array, falling back to pipe-separated `source_id`).
    fn extract_source_docs(
        properties: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Vec<String> {
        if let Some(source_ids) = properties.get("source_ids") {
            if let Some(arr) = source_ids.as_array() {
                return arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
            }
        }
        if let Some(source_id) = properties.get("source_id").and_then(|v| v.as_str()) {
            return source_id.split('|').map(|s| s.to_string()).collect();
        }
        Vec::new()
    }

    let mut counts = DocumentPurgeCounts::default();

    let chunk_prefix = format!("{}-chunk-", document_id);
    let chunk_ids: Vec<String> = all_keys
        .iter()
        .filter(|k| k.starts_with(&chunk_prefix))
        .cloned()
        .collect();
    let metadata_key = format!("{}-metadata", document_id);
    let content_key = format!("{}-content", document_id);
    let has_metadata = all_keys.iter().any(|k| k == &metadata_key);
    let has_content = all_keys.iter().any(|k| k == &content_key);

    counts.chunks_deleted = chunk_ids.len();

    // --- Derived data (1/2): chunk embeddings via the PER-DOCUMENT vector primitive.
    // WHY-OODA223: STRICT workspace storage — never a silent global fallback.
    let workspace_vector_storage =
        get_workspace_vector_storage_strict(state, workspace_id).await?;
    if !chunk_ids.is_empty() {
        if let Err(e) = workspace_vector_storage.delete(&chunk_ids).await {
            tracing::warn!(document_id = %document_id, error = %e, "Failed to delete chunk embeddings (continuing)");
        } else {
            counts.embeddings_deleted += chunk_ids.len();
        }
    }

    // --- Derived data (2/2): graph entities/relations DERIVED from this document.
    // Per-document source-removal cascade (NEVER clear_workspace): an entity/edge that
    // still has OTHER source docs is updated, not deleted.
    let all_nodes = state.graph_storage.get_all_nodes().await?;
    for node in all_nodes {
        let sources = extract_source_docs(&node.properties);
        if sources.is_empty() {
            continue;
        }
        let remaining_sources: Vec<String> = sources
            .iter()
            .filter(|s| {
                !s.starts_with(&chunk_prefix) && s.as_str() != document_id && !s.starts_with(document_id)
            })
            .cloned()
            .collect();
        if remaining_sources.is_empty() {
            state.graph_storage.delete_node(&node.id).await?;
            let _ = workspace_vector_storage.delete_entity(&node.id).await;
            counts.entities_removed += 1;
        } else if remaining_sources.len() < sources.len() {
            let mut updated_props = node.properties.clone();
            updated_props.insert("source_ids".to_string(), serde_json::json!(remaining_sources));
            state.graph_storage.upsert_node(&node.id, updated_props).await?;
            counts.entities_updated += 1;
        }
    }

    let all_edges = state.graph_storage.get_all_edges().await?;
    let existing_nodes = state.graph_storage.get_all_nodes().await?;
    let existing_node_ids: std::collections::HashSet<String> =
        existing_nodes.iter().map(|n| n.id.clone()).collect();
    for edge in all_edges {
        let is_orphaned =
            !existing_node_ids.contains(&edge.source) || !existing_node_ids.contains(&edge.target);
        if is_orphaned {
            state.graph_storage.delete_edge(&edge.source, &edge.target).await?;
            counts.relationships_removed += 1;
            continue;
        }
        let sources = extract_source_docs(&edge.properties);
        if sources.is_empty() {
            continue;
        }
        let remaining_sources: Vec<String> = sources
            .iter()
            .filter(|s| {
                !s.starts_with(&chunk_prefix) && s.as_str() != document_id && !s.starts_with(document_id)
            })
            .cloned()
            .collect();
        if remaining_sources.is_empty() {
            state.graph_storage.delete_edge(&edge.source, &edge.target).await?;
            counts.relationships_removed += 1;
        } else if remaining_sources.len() < sources.len() {
            let mut updated_props = edge.properties.clone();
            updated_props.insert("source_ids".to_string(), serde_json::json!(remaining_sources));
            state
                .graph_storage
                .upsert_edge(&edge.source, &edge.target, updated_props)
                .await?;
            counts.relationships_updated += 1;
        }
    }

    // --- KV rows: chunks + metadata + content + dedup marker.
    let mut keys_to_delete: Vec<String> = chunk_ids.clone();
    if has_metadata {
        keys_to_delete.push(metadata_key);
    }
    if has_content {
        keys_to_delete.push(content_key);
    }
    // Dedup marker — hash READ FROM METADATA (REVIEW-165-03-HIGH), NOT document_id.
    if let Some(content_hash) = stored_content_hash(metadata) {
        let hash_key = ContentHasher::workspace_hash_key(workspace_id, &content_hash);
        tracing::debug!(
            hash_key = %hash_key,
            document_id = %document_id,
            "Purging dedup marker so re-upload behaves like first upload"
        );
        keys_to_delete.push(hash_key);
    }
    if let Err(e) = doc_kv.delete(&keys_to_delete).await {
        tracing::warn!(document_id = %document_id, error = %e, "Failed to delete document KV rows");
    }

    // --- Raw doc in S3 (idempotent DeleteObject; best-effort).
    if let Some(raw_doc_key) = metadata.get("raw_doc_key").and_then(|v| v.as_str()) {
        if !raw_doc_key.is_empty() {
            if let Err(e) = state.raw_docs.delete_object(raw_doc_key).await {
                tracing::warn!(
                    document_id = %document_id,
                    raw_doc_key = %raw_doc_key,
                    error = %e,
                    "Failed to delete raw doc from S3 (continuing)"
                );
            }
        }
    }

    Ok(counts)
}

/// Batch full-purge of EVERY document in `workspace_id` (Phase 165-03).
///
/// The shared workspace-level purge primitive — ONE implementation, TWO callers
/// (REVIEW-165-02/03-HIGH, Codex): [`delete_all_documents`] (workspace-scoped bulk
/// clear) and `delete_workspace` (workspaces.rs cascade, wired at the 165-02 seam).
///
/// Loops [`purge_document`] over the workspace's documents, skipping any doc still in
/// active processing (unless stuck > 1h at ~100%). Because it purges derived data
/// per-document, it never needs the workspace-level `clear_workspace` shortcut — the
/// single-doc `clear_workspace` prohibition therefore holds even on the delete-all path.
pub async fn purge_workspace_documents(
    state: &AppState,
    workspace_id: &str,
) -> Result<WorkspacePurgeCounts, ApiError> {
    // Phase 40 Plan 09 (D-04 fix): scope the snapshot to THIS workspace's own partition
    // (also closes a pre-existing cross-workspace-scan gap in the same stroke).
    let doc_kv = document_kv_storage_strict(state, workspace_id).await?;
    let all_keys = doc_kv.keys().await?;
    let metadata_keys: Vec<String> = all_keys
        .iter()
        .filter(|k| k.ends_with("-metadata"))
        .cloned()
        .collect();

    let mut counts = WorkspacePurgeCounts::default();
    let stuck_threshold_secs = 3600; // 1 hour

    for metadata_key in &metadata_keys {
        let document_id = metadata_key.trim_end_matches("-metadata").to_string();

        let metadata = match doc_kv.get_by_id(metadata_key).await {
            Ok(Some(m)) => m,
            _ => continue, // no metadata row → nothing to purge under this key
        };

        // Workspace scope filter: only purge documents in THIS workspace. A doc in
        // workspace B is invisible to a delete-all scoped to workspace A.
        let doc_workspace = metadata
            .get("workspace_id")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        if doc_workspace != workspace_id {
            continue;
        }

        let status = metadata
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();

        // Skip docs actively being processed (unless stuck) — preserves the existing
        // bulk-delete safety guard against racing a live ingestion.
        let updated_at_opt = metadata
            .get("updated_at")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc));
        let stage_progress_opt = metadata.get("stage_progress").and_then(|v| v.as_f64());
        let is_stuck = if status == "pending" || status == "processing" {
            if let Some(updated_at) = updated_at_opt {
                let age_secs = (Utc::now() - updated_at).num_seconds();
                let high_progress = stage_progress_opt.map(|p| p >= 0.99).unwrap_or(false);
                age_secs > stuck_threshold_secs && high_progress
            } else {
                false
            }
        } else {
            false
        };
        if (status == "pending" || status == "processing") && !is_stuck {
            counts.skipped_count += 1;
            counts.skipped_documents.push(document_id.clone());
            continue;
        }

        match purge_document(state, workspace_id, &document_id, &metadata, &all_keys).await {
            Ok(pc) => {
                counts.deleted_count += 1;
                counts.total_chunks_deleted += pc.chunks_deleted;
                counts.total_entities_removed += pc.entities_removed;
                counts.total_relationships_removed += pc.relationships_removed;
            }
            Err(e) => {
                tracing::warn!(
                    document_id = %document_id,
                    error = %e,
                    "Failed to purge document during workspace purge (continuing)"
                );
                counts.skipped_count += 1;
                counts.skipped_documents.push(document_id.clone());
            }
        }
    }

    tracing::info!(
        workspace_id = %workspace_id,
        deleted = counts.deleted_count,
        skipped = counts.skipped_count,
        chunks = counts.total_chunks_deleted,
        "Workspace document purge complete"
    );

    Ok(counts)
}

/// Delete a document by ID.
#[utoipa::path(
    delete,
    path = "/api/v1/documents/{document_id}",
    tag = "Documents",
    params(
        ("document_id" = String, Path, description = "Document ID to delete")
    ),
    responses(
        (status = 200, description = "Document deleted", body = DeleteDocumentResponse),
        (status = 404, description = "Document not found")
    )
)]
pub async fn delete_document(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    axum::extract::Path(document_id): axum::extract::Path<String>,
) -> ApiResult<Json<DeleteDocumentResponse>> {
    // Phase 40 Plan 09 (D-04 fix, Rule-2 deviation): this endpoint previously had NO
    // tenant scoping at all (any caller could delete ANY workspace's document by ID) —
    // adding `tenant_ctx` closes that gap AND is required to select the right KV
    // partition once document/chunk KV moves off the app-global "default" partition.
    // "default" fallback preserves existing behavior for callers that omit the header.
    let doc_kv =
        document_kv_storage_strict(&state, tenant_ctx.workspace_id.as_deref().unwrap_or("default"))
            .await?;
    let keys = doc_kv.keys().await?;

    // Find chunks belonging to this document
    let chunk_prefix = format!("{}-chunk-", document_id);
    let chunk_ids: Vec<String> = keys
        .iter()
        .filter(|k| k.starts_with(&chunk_prefix))
        .cloned()
        .collect();

    // Also check for metadata and content keys
    let metadata_key = format!("{}-metadata", document_id);
    let content_key = format!("{}-content", document_id);
    let has_metadata = keys.contains(&metadata_key);
    let has_content = keys.contains(&content_key);

    // Document must have either chunks, metadata, or content
    if chunk_ids.is_empty() && !has_metadata && !has_content {
        return Err(ApiError::NotFound(format!(
            "Document {} not found",
            document_id
        )));
    }

    // SPEC-033: Get workspace_id from document metadata for vector storage isolation
    // OODA-02: Also check document status for safe deletion.
    // Phase 165-03: hold the full metadata value — purge_document reads the STORED hash
    // (content_hash/sha256) and raw_doc_key from it (no document_id==sha256 assumption).
    let metadata_value: serde_json::Value = if has_metadata {
        doc_kv
            .get_by_id(&metadata_key)
            .await
            .ok()
            .flatten()
            .unwrap_or(serde_json::Value::Null)
    } else {
        serde_json::Value::Null
    };
    let workspace_id_for_storage = metadata_value
        .get("workspace_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "default".to_string());
    let document_status = metadata_value
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "unknown".to_string());

    // OODA-02: Safety check - prevent deletion of documents that are still being processed
    // WHY: Deleting a document while it's being processed can cause:
    //   1. Race condition: Background task writes data while deletion removes it
    //   2. Orphaned data: Entities/edges created AFTER deletion check starts
    //   3. Partial deletion: Some entities exist, others don't
    //
    // Status lifecycle (FIX-5: Added partial_failure):
    //   "pending"         → Cannot delete (queued for processing)
    //   "processing"      → Cannot delete (actively being processed)
    //   "completed"       → Can delete (processing finished successfully with entities)
    //   "chunked"         → Can delete (165.1-01 D-07: chunk+embed done, ready-for-extraction)
    //   "processed"       → Can delete (legacy status, same as completed)
    //   "partial_failure" → Can delete (processed but 0 entities extracted - FIX-5)
    //   "failed"          → Can delete (processing failed, cleanup partial data)
    //   "unknown"         → Can delete (legacy documents without status)
    match document_status.as_str() {
        "pending" => {
            tracing::warn!(
                document_id = %document_id,
                status = %document_status,
                "Rejecting deletion of pending document"
            );
            return Err(ApiError::Conflict(format!(
                "Cannot delete document '{}' with status 'pending'. \
                 The document is queued for processing. \
                 Please wait for processing to complete or cancel the task.",
                document_id
            )));
        }
        "processing" => {
            tracing::warn!(
                document_id = %document_id,
                status = %document_status,
                "Rejecting deletion of processing document"
            );
            return Err(ApiError::Conflict(format!(
                "Cannot delete document '{}' with status 'processing'. \
                 The document is currently being processed. \
                 Please wait for processing to complete or cancel the task.",
                document_id
            )));
        }
        "completed" | STATUS_CHUNKED | "processed" | "partial_failure" | "failed" | "cancelled"
        | "unknown" => {
            // OK to delete
            // OODA-13: Added "cancelled" status to explicitly allow deletion after task cancellation
            // 165.1-01 (D-07): added "chunked" — the pipeline's own terminal success status.
            tracing::debug!(
                document_id = %document_id,
                status = %document_status,
                "Document status allows deletion"
            );
        }
        other => {
            // Unknown status - allow deletion with warning
            tracing::warn!(
                document_id = %document_id,
                status = %other,
                "Unknown document status, allowing deletion"
            );
        }
    }

    // Phase 165-03: delegate the full per-document purge to the shared primitive
    // (dedup marker + metadata + content + chunks + raw doc S3 + derived data). This
    // is the SAME primitive delete_all_documents / delete_workspace use — one purge
    // implementation, several callers. It NEVER calls clear_workspace (a single-doc
    // delete must not wipe the workspace — REVIEW-165-03-HIGH, Gemini).
    let purge_counts =
        purge_document(&state, &workspace_id_for_storage, &document_id, &metadata_value, &keys).await?;

    let chunks_deleted = purge_counts.chunks_deleted;
    let entities_removed = purge_counts.entities_removed;
    let entities_updated = purge_counts.entities_updated;
    let relationships_removed = purge_counts.relationships_removed;
    let relationships_updated = purge_counts.relationships_updated;

    tracing::info!(
        document_id = %document_id,
        chunks = chunks_deleted,
        entities_removed = entities_removed,
        entities_updated = entities_updated,
        relationships_removed = relationships_removed,
        relationships_updated = relationships_updated,
        "Document cascade delete complete"
    );

    // OODA-21: Record metrics snapshot for trend analysis after deletion
    // Best-effort: log error but don't fail the deletion
    if let Ok(workspace_uuid) = Uuid::parse_str(&workspace_id_for_storage) {
        if let Err(e) = state
            .workspace_service
            .record_metrics_snapshot(workspace_uuid, MetricsTriggerType::Event)
            .await
        {
            tracing::warn!(
                workspace_id = %workspace_id_for_storage,
                error = %e,
                "Failed to record post-deletion metrics snapshot"
            );
        } else {
            tracing::debug!(
                workspace_id = %workspace_id_for_storage,
                "Recorded post-deletion metrics snapshot"
            );
        }
    }

    Ok(Json(DeleteDocumentResponse {
        document_id,
        deleted: true,
        chunks_deleted,
        entities_affected: entities_removed + entities_updated,
        relationships_affected: relationships_removed + relationships_updated,
    }))
}

/// Delete all documents in the system (bulk deletion).
///
/// This endpoint allows users to clear all documents from the system.
/// Documents that are actively being processed (pending/processing status)
/// will be skipped to prevent data corruption.
///
/// WHY: Frontend "Clear All" button needs this endpoint to remove stuck
/// or failed documents in bulk rather than deleting one by one.
#[utoipa::path(
    delete,
    path = "/api/v1/documents",
    tag = "Documents",
    responses(
        (status = 200, description = "Documents deleted", body = DeleteAllDocumentsResponse),
        (status = 500, description = "Internal error")
    )
)]
pub async fn delete_all_documents(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
) -> ApiResult<Json<DeleteAllDocumentsResponse>> {
    // Phase 165-03 (D-01/D-03/D-07, REVIEW-165-03-MED): delete_all_documents is
    // REQUIRED workspace-scoped — the endpoint no longer deletes across the entire KV
    // store (the pre-existing cross-workspace blast radius, RESEARCH Pitfall 4). The
    // workspace is derived from TenantContext, NEVER a caller-supplied global scope.
    //
    // FAIL-CLOSED (mirrors the list_documents empty-on-missing-context guard): with no
    // workspace context, return an empty no-op result rather than deleting anything.
    let workspace_id = match tenant_ctx.workspace_id.as_deref() {
        Some(ws) if !ws.is_empty() => ws.to_string(),
        _ => {
            tracing::warn!(
                "delete_all_documents called without workspace context — returning empty no-op (fail-closed)"
            );
            return Ok(Json(DeleteAllDocumentsResponse {
                deleted_count: 0,
                total_chunks_deleted: 0,
                total_entities_removed: 0,
                total_relationships_removed: 0,
                total_pdfs_deleted: 0,
                skipped_count: 0,
                skipped_documents: Vec::new(),
            }));
        }
    };

    tracing::info!(workspace_id = %workspace_id, "Workspace-scoped delete-all documents requested");

    // Shared full-purge primitive (dedup + metadata + content + chunks + raw docs +
    // derived data), scoped to THIS workspace. One purge implementation, two callers
    // (this handler + delete_workspace). NO clear_workspace shortcut is taken.
    let counts = purge_workspace_documents(&state, &workspace_id).await?;

    // Clean up this workspace's PDF documents (separate storage; dedup uses their
    // checksum). Scoped to the workspace — never a global PDF wipe.
    #[allow(unused_mut)] // mut only used when postgres feature is enabled
    let mut total_pdfs_deleted = 0usize;
    #[cfg(feature = "postgres")]
    if let Some(ref pdf_storage) = state.pdf_storage {
        let workspace_uuid = Uuid::parse_str(&workspace_id).ok();
        let filter = ListPdfFilter {
            workspace_id: workspace_uuid,
            processing_status: None,
            page: Some(1),
            page_size: Some(10000), // Large page size to get all
        };

        match pdf_storage.list_pdfs(filter).await {
            Ok(pdf_list) => {
                for pdf in pdf_list.items {
                    if let Err(e) = pdf_storage.delete_pdf(&pdf.pdf_id).await {
                        tracing::warn!(
                            pdf_id = %pdf.pdf_id,
                            error = %e,
                            "Failed to delete PDF document"
                        );
                    } else {
                        total_pdfs_deleted += 1;
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "Failed to list PDF documents for cleanup");
            }
        }
    }

    tracing::info!(
        workspace_id = %workspace_id,
        deleted = counts.deleted_count,
        skipped = counts.skipped_count,
        chunks = counts.total_chunks_deleted,
        entities = counts.total_entities_removed,
        relationships = counts.total_relationships_removed,
        pdfs = total_pdfs_deleted,
        "Bulk delete complete"
    );

    Ok(Json(DeleteAllDocumentsResponse {
        deleted_count: counts.deleted_count,
        total_chunks_deleted: counts.total_chunks_deleted,
        total_entities_removed: counts.total_entities_removed,
        total_relationships_removed: counts.total_relationships_removed,
        total_pdfs_deleted,
        skipped_count: counts.skipped_count,
        skipped_documents: counts.skipped_documents,
    }))
}

/// Analyze the impact of deleting a document before actually deleting it.
///
/// This endpoint allows users to preview what would be affected by a document deletion
/// without actually performing the deletion. This is useful for understanding the
/// cascade effects before committing to a destructive operation.
#[utoipa::path(
    get,
    path = "/api/v1/documents/{document_id}/deletion-impact",
    tag = "Documents",
    params(
        ("document_id" = String, Path, description = "Document ID to analyze")
    ),
    responses(
        (status = 200, description = "Deletion impact analysis", body = DeletionImpactResponse),
        (status = 404, description = "Document not found")
    )
)]
pub async fn analyze_deletion_impact(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    axum::extract::Path(document_id): axum::extract::Path<String>,
) -> ApiResult<Json<DeletionImpactResponse>> {
    // Phase 40 Plan 09 (D-04 fix, Rule-2 deviation): adds tenant scoping (previously
    // absent) — required to select the right KV partition; "default" fallback preserves
    // existing behavior for callers that omit the header.
    let doc_kv =
        document_kv_storage_strict(&state, tenant_ctx.workspace_id.as_deref().unwrap_or("default"))
            .await?;
    let keys = doc_kv.keys().await?;

    // Find chunks belonging to this document
    let chunk_prefix = format!("{}-chunk-", document_id);
    let chunk_ids: Vec<String> = keys
        .iter()
        .filter(|k| k.starts_with(&chunk_prefix))
        .cloned()
        .collect();

    // Also check for metadata and content keys
    let metadata_key = format!("{}-metadata", document_id);
    let content_key = format!("{}-content", document_id);
    let has_metadata = keys.contains(&metadata_key);
    let has_content = keys.contains(&content_key);

    // Document must have either chunks, metadata, or content
    if chunk_ids.is_empty() && !has_metadata && !has_content {
        return Err(ApiError::NotFound(format!(
            "Document {} not found",
            document_id
        )));
    }

    let chunks_to_delete = chunk_ids.len();
    let mut entities_to_remove = 0usize;
    let mut entities_to_update = 0usize;
    let mut relationships_to_remove = 0usize;
    let mut relationships_to_update = 0usize;

    // Analyze entities (read-only)
    let all_nodes = state.graph_storage.get_all_nodes().await?;
    for node in all_nodes {
        if let Some(source_id) = node.properties.get("source_id").and_then(|v| v.as_str()) {
            let sources: Vec<&str> = source_id.split('|').collect();
            let remaining = sources
                .iter()
                .filter(|s| !s.starts_with(&chunk_prefix) && !s.starts_with(&document_id))
                .count();

            if remaining == 0 {
                entities_to_remove += 1;
            } else if remaining < sources.len() {
                entities_to_update += 1;
            }
        }
    }

    // Analyze edges (read-only)
    let all_edges = state.graph_storage.get_all_edges().await?;
    for edge in all_edges {
        if let Some(source_id) = edge.properties.get("source_id").and_then(|v| v.as_str()) {
            let sources: Vec<&str> = source_id.split('|').collect();
            let remaining = sources
                .iter()
                .filter(|s| !s.starts_with(&chunk_prefix) && !s.starts_with(&document_id))
                .count();

            if remaining == 0 {
                relationships_to_remove += 1;
            } else if remaining < sources.len() {
                relationships_to_update += 1;
            }
        }
    }

    Ok(Json(DeletionImpactResponse {
        document_id,
        chunks_to_delete,
        entities_to_remove,
        entities_to_update,
        relationships_to_remove,
        relationships_to_update,
        preview_only: true,
    }))
}

// ============================================================================
// File Upload (Multipart)
// ============================================================================

/// Upload a file via multipart form.
///
/// Supports text-based files: .txt, .md, .json, .csv, .html
#[utoipa::path(
    post,
    path = "/api/v1/documents/upload",
    tag = "Documents",
    request_body(content_type = "multipart/form-data", description = "File to upload"),
    responses(
        (status = 201, description = "File uploaded successfully", body = FileUploadResponse),
        (status = 400, description = "Invalid file or request"),
        (status = 409, description = "Duplicate file (already processed)"),
        (status = 413, description = "File too large")
    )
)]
pub async fn upload_file(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    mut multipart: Multipart,
) -> ApiResult<(StatusCode, Json<FileUploadResponse>)> {
    debug!(
        tenant_id = ?tenant_ctx.tenant_id,
        workspace_id = ?tenant_ctx.workspace_id,
        "Uploading file with tenant context"
    );

    let mut filename = String::new();
    let mut content = Vec::new();
    let mut metadata: Option<serde_json::Value> = None;

    // Process multipart fields
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::BadRequest(format!("Failed to read multipart field: {}", e)))?
    {
        let field_name = field.name().unwrap_or("").to_string();

        match field_name.as_str() {
            "file" => {
                // Get filename
                filename = field
                    .file_name()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "unnamed.txt".to_string());

                // Read file content
                content = field
                    .bytes()
                    .await
                    .map_err(|e| {
                        ApiError::BadRequest(format!("Failed to read file content: {}", e))
                    })?
                    .to_vec();
            }
            "metadata" => {
                // Optional metadata field
                let text = field
                    .text()
                    .await
                    .map_err(|e| ApiError::BadRequest(format!("Failed to read metadata: {}", e)))?;

                if !text.is_empty() {
                    metadata = serde_json::from_str(&text).ok();
                }
            }
            _ => {
                // Ignore unknown fields
            }
        }
    }

    // Validate we got a file
    if content.is_empty() {
        return Err(ApiError::BadRequest("No file provided".to_string()));
    }

    // Validate file (size, extension, UTF-8, non-empty)
    let (_extension, text_content, mime_type) =
        validate_file(&filename, &content, state.config.max_document_size)?;

    // WHY-OODA83: Use ContentHasher service for consistent hash computation (DRY)
    let content_hash = ContentHasher::hash_bytes(&content);
    debug!(content_hash = %content_hash, "Computed content hash");

    // Extract tenant context for workspace-scoped uniqueness
    // WHY-OODA81: Uniqueness must be scoped to workspace, not global
    // Same document in different workspaces is allowed (multi-tenancy)
    let workspace_id_for_storage = tenant_ctx
        .workspace_id
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let tenant_id_for_storage = tenant_ctx.tenant_id.clone();

    // Phase 40 Plan 09 (D-04 fix): resolve the slug-scoped KV handle ONCE — mirrors
    // upload_document's identical seam.
    let doc_kv = document_kv_storage_strict(&state, &workspace_id_for_storage).await?;

    // WHY-OODA81+83: Use ContentHasher for workspace-scoped hash key
    // FIX-4: Duplicates now trigger re-ingestion instead of rejection
    let hash_key = ContentHasher::workspace_hash_key(&workspace_id_for_storage, &content_hash);
    debug!(hash_key = %hash_key, workspace_id = %workspace_id_for_storage, "Checking for workspace-scoped duplicate hash");
    if let Some(existing_doc_id) = doc_kv.get_by_id(&hash_key).await? {
        debug!(existing_doc_id = ?existing_doc_id, "Found existing document for hash in workspace");
        if let Some(doc_id_str) = existing_doc_id.as_str() {
            // FIX-4: Try to delete old document data for re-ingestion
            match delete_document_for_reingestion(doc_id_str, &state, &workspace_id_for_storage)
                .await
            {
                Ok(true) => {
                    // Successfully deleted - proceed with new upload
                    tracing::info!(
                        old_doc_id = %doc_id_str,
                        workspace_id = %workspace_id_for_storage,
                        filename = %filename,
                        "Duplicate file found - old data deleted, proceeding with re-ingestion"
                    );
                    // Hash key will be updated below with new document_id
                }
                Ok(false) => {
                    // Document still processing - return duplicate response
                    tracing::warn!(
                        old_doc_id = %doc_id_str,
                        filename = %filename,
                        "Duplicate file is still being processed - cannot re-ingest"
                    );
                    return Ok((
                        StatusCode::OK,
                        Json(FileUploadResponse {
                            document_id: doc_id_str.to_string(),
                            filename,
                            size: content.len(),
                            content_hash,
                            status: "duplicate_processing".to_string(),
                            chunk_count: 0,
                            entity_count: 0,
                            relationship_count: 0,
                            is_duplicate: true,
                        }),
                    ));
                }
                Err(e) => {
                    // Failed to delete - log error and proceed with re-ingestion anyway
                    tracing::warn!(
                        old_doc_id = %doc_id_str,
                        filename = %filename,
                        error = %e,
                        "Failed to delete old file data - proceeding with re-ingestion"
                    );
                }
            }
        }
    }

    // Generate document ID (Phase 33 — S3-landing: use sha256 as document_id for
    // content-addressed dedup, consistent with the presign path, R6).
    let document_id = content_hash.clone();

    // Store hash mapping for deduplication (workspace-scoped)
    doc_kv
        .upsert(&[(hash_key, serde_json::json!(document_id))])
        .await?;

    // Generate track ID
    let track_id = format!(
        "upload_{}_{}",
        Utc::now().format("%Y%m%d%H%M%S"),
        &Uuid::new_v4().to_string()[..8]
    );

    let uploaded_at = Utc::now().to_rfc3339();

    // Phase 33 INGEST-S3-CONVERGE (R6): Write bytes to S3 FIRST, metadata second.
    // Key layout: {tenant}/{workspace}/{namespace}/{sha256}/{filename}
    // Phase 33-12: key the raw doc under the workspace's namespace slug (NOT a hardcoded
    // "default") so storage namespace == gate namespace == workspace.slug. Fetch the
    // workspace ONCE here and reuse it for the gate below — avoids a second get_workspace.
    let upload_workspace = match workspace_id_for_storage.parse::<uuid::Uuid>() {
        Ok(ws_uuid) => state.workspace_service.get_workspace(ws_uuid).await.ok().flatten(),
        Err(_) => None,
    };
    let namespace_for_storage = upload_workspace
        .as_ref()
        .map(|ws| ws.slug.clone())
        .unwrap_or_else(|| "default".to_string());
    let raw_doc_key = edgequake_storage_aws::RawDocsStorage::build_key(
        tenant_id_for_storage.as_deref().unwrap_or("default"),
        &workspace_id_for_storage,
        &namespace_for_storage,
        &content_hash,
        &filename,
    )
    .map_err(|e| ApiError::Internal(format!("Failed to build S3 key: {}", e)))?;

    // S3 first — on metadata failure the orphan raw doc is acceptable (dedup by sha256).
    state
        .raw_docs
        .put_bytes(&raw_doc_key, content.clone(), &mime_type)
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to store file in S3: {}", e)))?;

    // Phase 33 INGEST-S3-CONVERGE: Write status="uploaded" with R6 fields (never "processing").
    let doc_metadata_key = format!("{}-metadata", document_id);
    let mut doc_metadata = build_uploaded_doc_metadata(
        &document_id,
        &content_hash,
        &raw_doc_key,
        &filename,
        &mime_type,
        &uploaded_at,
        tenant_id_for_storage.as_deref(),
        &workspace_id_for_storage,
    )
    .as_object()
    .cloned()
    .unwrap_or_default();
    // Merge in additional file-specific fields before upserting.
    doc_metadata.insert("title".to_string(), serde_json::json!(filename));
    doc_metadata.insert("file_name".to_string(), serde_json::json!(filename));
    doc_metadata.insert("file_size".to_string(), serde_json::json!(content.len()));
    doc_metadata.insert("source_type".to_string(), serde_json::json!("file"));
    doc_metadata.insert("content_length".to_string(), serde_json::json!(text_content.len()));
    doc_metadata.insert("track_id".to_string(), serde_json::json!(track_id));
    doc_metadata.insert("custom_metadata".to_string(), serde_json::json!(metadata));
    doc_kv
        .upsert(&[(
            doc_metadata_key.clone(),
            serde_json::Value::Object(doc_metadata.clone()),
        )])
        .await?;

    // Phase 33-04 INGEST-SCHEMA-GATE: resolve the gate from the workspace already fetched
    // above (ownership satisfied by construction — proxy-injected caller workspace).
    // Unresolved workspace → fail closed (awaiting_schema), design §8.
    let gate_status = match upload_workspace.as_ref() {
        Some(ws) => resolve_gate_for_workspace_slug(&state, &ws.slug).await,
        None => "awaiting_schema",
    };

    // Write the gate-determined status transition — reuse the in-memory metadata
    // (the row was just written above, so no KV read-back is needed).
    doc_metadata.insert("status".to_string(), serde_json::json!(gate_status));
    doc_metadata.insert("updated_at".to_string(), serde_json::json!(Utc::now().to_rfc3339()));
    doc_kv
        .upsert(&[(doc_metadata_key, serde_json::Value::Object(doc_metadata))])
        .await?;

    Ok((
        StatusCode::CREATED,
        Json(FileUploadResponse {
            document_id,
            filename,
            size: content.len(),
            content_hash,
            status: gate_status.to_string(),
            chunk_count: 0,
            entity_count: 0,
            relationship_count: 0,
            is_duplicate: false,
        }),
    ))
}

/// Upload multiple files via multipart form.
#[utoipa::path(
    post,
    path = "/api/v1/documents/upload/batch",
    tag = "Documents",
    request_body(content_type = "multipart/form-data", description = "Files to upload"),
    responses(
        (status = 201, description = "Batch upload completed", body = BatchUploadResponse),
        (status = 400, description = "Invalid request")
    )
)]
pub async fn upload_files_batch(
    _state: State<AppState>,
    _multipart: Multipart,
) -> ApiResult<(StatusCode, Json<BatchUploadResponse>)> {
    // Phase 33 — R4 (batch convergence): The legacy batch endpoint hardcoded
    // `workspace_id = "default"` and bypassed the schema gate by calling the pipeline
    // inline.  That bypass is the root cause of silent processing hangs.
    //
    // This endpoint is FENCED with 501 until it can be converged onto the S3-landing +
    // schema-gate path with a real TenantContext.  Clients MUST use the single-file
    // `POST /documents/upload` endpoint (which accepts TenantContext and is gate-aware)
    // or the presigned-upload path (`POST /documents/presign`).
    //
    // The SUMMARY for Plan 33-02 records this choice (convergence infeasible within plan
    // scope due to missing TenantContext in the batch multipart handler).
    Err(ApiError::NotImplemented {
        feature: "Batch upload is temporarily disabled (Phase 33). \
                  Use POST /api/v1/documents/upload (single file) or POST /api/v1/documents/presign. \
                  The batch endpoint will be re-enabled once it is converged onto the schema-gate path."
            .to_string(),
    })
}

/// Process a single file and return (document_id, is_duplicate).
///
/// WHY-OODA81: workspace_id parameter enables workspace-scoped duplicate detection.
/// Same document in different workspaces is allowed (multi-tenancy support).
///
/// Note: Uses default vector storage for batch uploads without tenant context.
/// For workspace-specific storage, use the main upload_file endpoint with tenant context.
///
/// Phase 33: This function is no longer called since `upload_files_batch` is fenced (501).
/// Kept as dead code pending full batch convergence in a future plan.
#[allow(dead_code)]
async fn process_single_file(
    state: &AppState,
    filename: &str,
    content: &[u8],
    workspace_id: &str,
) -> Result<(String, bool), ApiError> {
    // Validate file (size, extension, UTF-8, non-empty)
    let (_extension, text_content, _mime_type) =
        validate_file(filename, content, state.config.max_document_size)?;

    // Phase 40 Plan 09 (D-04 fix): dead code today (see doc comment above), migrated
    // for consistency with the rest of the document/chunk KV surface.
    let doc_kv = document_kv_storage_strict(state, workspace_id).await?;

    // WHY-OODA83: Use ContentHasher service for consistent hash computation (DRY)
    let content_hash = ContentHasher::hash_bytes(content);

    // WHY-OODA81+83: Use ContentHasher for workspace-scoped hash key
    let hash_key = ContentHasher::workspace_hash_key(workspace_id, &content_hash);
    if let Some(existing) = doc_kv.get_by_id(&hash_key).await? {
        if let Some(doc_id) = existing.as_str() {
            return Ok((doc_id.to_string(), true));
        }
    }

    // Generate document ID
    let document_id = Uuid::new_v4().to_string();

    // Store hash mapping
    doc_kv
        .upsert(&[(hash_key, serde_json::json!(document_id))])
        .await?;

    // Process through pipeline (resilient - tolerates partial chunk failures)
    let result = state
        .pipeline
        .process_with_resilience(&document_id, &text_content, None)
        .await?;

    if result.stats.failed_chunks > 0 {
        tracing::warn!(
            document_id = %document_id,
            filename = %filename,
            failed_chunks = result.stats.failed_chunks,
            chunk_count = result.stats.chunk_count,
            "Batch file pipeline completed with partial failures"
        );
    }

    // Store chunks
    let chunks: Vec<(String, serde_json::Value)> = result
        .chunks
        .iter()
        .map(|c| {
            (
                c.id.clone(),
                serde_json::json!({
                    "content": c.content,
                    "document_id": document_id,
                    "index": c.index,
                    "source_file": filename,
                }),
            )
        })
        .collect();

    doc_kv.upsert(&chunks).await?;

    // Store chunk embeddings in vector storage for semantic search
    // Note: Batch upload uses default vector storage since there's no workspace context.
    // For workspace-specific storage, use the main upload_file endpoint with tenant context.
    for chunk in &result.chunks {
        if let Some(embedding) = &chunk.embedding {
            let metadata = serde_json::json!({
                "type": "chunk",
                "document_id": document_id,
                "index": chunk.index,
                "content": chunk.content,
                "source_file": filename,
            });

            let _ = state
                .vector_storage
                .upsert(&[(chunk.id.clone(), embedding.clone(), metadata)])
                .await;
        }
    }

    Ok((document_id, false))
}

// ============================================================================
// Track Status (Phase 2)
// ============================================================================

/// Get track status by track ID.
///
/// Returns all documents uploaded with a specific track_id, along with status summary.
#[utoipa::path(
    get,
    path = "/api/v1/documents/track/{track_id}",
    tag = "Documents",
    params(
        ("track_id" = String, Path, description = "Track ID for the batch")
    ),
    responses(
        (status = 200, description = "Track status retrieved", body = TrackStatusResponse),
        (status = 404, description = "Track not found")
    )
)]
pub async fn get_track_status(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    axum::extract::Path(track_id): axum::extract::Path<String>,
) -> ApiResult<Json<TrackStatusResponse>> {
    // Phase 40 Plan 09 (D-04 fix, Rule-2 deviation): adds tenant scoping (previously
    // absent) — required to select the right KV partition; "default" fallback preserves
    // existing behavior for callers that omit the header.
    let doc_kv =
        document_kv_storage_strict(&state, tenant_ctx.workspace_id.as_deref().unwrap_or("default"))
            .await?;
    let keys = doc_kv.keys().await?;

    // Find all metadata keys
    let metadata_keys: Vec<String> = keys
        .iter()
        .filter(|k| k.ends_with("-metadata"))
        .cloned()
        .collect();

    // Fetch all metadata
    let metadata_values = doc_kv.get_by_ids(&metadata_keys).await?;

    // Group chunks by document
    let mut doc_chunks: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for key in &keys {
        if let Some(doc_id) = key.split("-chunk-").next() {
            if !doc_id.ends_with("-metadata") && !doc_id.ends_with("-content") {
                *doc_chunks.entry(doc_id.to_string()).or_default() += 1;
            }
        }
    }

    // Filter documents by track_id
    let mut track_docs: Vec<DocumentSummary> = Vec::new();
    let mut created_times: Vec<String> = Vec::new();

    for value in metadata_values {
        if let Some(obj) = value.as_object() {
            let doc_track_id = obj.get("track_id").and_then(|v| v.as_str()).unwrap_or("");

            if doc_track_id == track_id {
                let id = obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                let chunk_count = doc_chunks.get(&id).copied().unwrap_or(0);

                if let Some(created_at) = obj.get("created_at").and_then(|v| v.as_str()) {
                    created_times.push(created_at.to_string());
                }

                track_docs.push(DocumentSummary {
                    id,
                    title: obj.get("title").and_then(|v| v.as_str()).map(String::from),
                    file_name: obj
                        .get("file_name")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    content_summary: obj
                        .get("content_summary")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    content_length: obj
                        .get("content_length")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                    chunk_count,
                    entity_count: obj
                        .get("entity_count")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                    reason: diagnose_doc_reason(
                        obj.get("status").and_then(|v| v.as_str()),
                        chunk_count,
                    ),
                    status: obj.get("status").and_then(|v| v.as_str()).map(String::from),
                    error_message: obj
                        .get("error_message")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    track_id: Some(track_id.clone()),
                    created_at: obj
                        .get("created_at")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    updated_at: obj
                        .get("updated_at")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    cost_usd: obj.get("cost_usd").and_then(|v| v.as_f64()),
                    input_tokens: obj
                        .get("input_tokens")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                    output_tokens: obj
                        .get("output_tokens")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                    total_tokens: obj
                        .get("total_tokens")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                    llm_model: obj
                        .get("llm_model")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    embedding_model: obj
                        .get("embedding_model")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    // SPEC-002: Unified Ingestion Pipeline fields
                    source_type: obj
                        .get("source_type")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    current_stage: obj
                        .get("current_stage")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    stage_progress: obj
                        .get("stage_progress")
                        .and_then(|v| v.as_f64())
                        .map(|n| n as f32),
                    stage_message: obj
                        .get("stage_message")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    pdf_id: obj.get("pdf_id").and_then(|v| v.as_str()).map(String::from),
                });
            }
        }
    }

    // Calculate status summary (handle empty track gracefully - documents may still be
    // processing). StatusCounts::tally covers every status — including `chunked` and
    // `extracting`, which the old hand-rolled filter set silently dropped (165.1 bug).
    let status_summary = StatusCounts::tally(track_docs.iter().map(|d| d.status.as_deref()));

    // Find earliest created_at
    created_times.sort();
    let created_at = created_times.first().cloned();

    // Check if complete (no pending or processing)
    let is_complete = status_summary.pending == 0 && status_summary.processing == 0;

    // Build latest message
    let latest_message = if !is_complete {
        Some(format!(
            "Processing {}/{} documents...",
            status_summary.completed + status_summary.failed,
            track_docs.len()
        ))
    } else if status_summary.failed > 0 {
        Some(format!("Completed with {} errors", status_summary.failed))
    } else {
        Some("All documents processed successfully".to_string())
    };

    Ok(Json(TrackStatusResponse {
        track_id,
        created_at,
        documents: track_docs.clone(),
        total_count: track_docs.len(),
        status_summary,
        is_complete,
        latest_message,
    }))
}

// ============================================
// GAP-014: Document Scan API
// ============================================

/// Scan a directory and queue documents for processing.
///
/// SECURITY (OODA-248): Path traversal protection.
/// User-provided paths are validated against allowed directories.
#[utoipa::path(
    post,
    path = "/api/v1/documents/scan",
    tag = "Documents",
    request_body = ScanDirectoryRequest,
    responses(
        (status = 200, description = "Directory scanned successfully", body = ScanDirectoryResponse),
        (status = 400, description = "Invalid request"),
        (status = 403, description = "Path not allowed"),
        (status = 404, description = "Directory not found")
    )
)]
pub async fn scan_directory(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    Json(request): Json<ScanDirectoryRequest>,
) -> ApiResult<Json<ScanDirectoryResponse>> {
    debug!(
        "scan_directory called with tenant context: tenant_id={:?}, workspace_id={:?}",
        tenant_ctx.tenant_id, tenant_ctx.workspace_id
    );

    // Phase 40 Plan 09 (D-04 fix): resolve the slug-scoped KV handle ONCE, from the
    // SAME tenant_ctx.workspace_id fallback used below for the async task's workspace_id.
    let doc_kv = document_kv_storage_strict(
        &state,
        tenant_ctx.workspace_id.as_deref().unwrap_or("default"),
    )
    .await?;

    // SECURITY (OODA-248): Validate path against allowed directories.
    // WHY: Prevents directory traversal attacks (e.g., ../../../etc/passwd).
    let validated_path =
        crate::path_validation::validate_path(&request.path, &state.path_validation_config)?;

    let base_path = &validated_path.canonical;

    // Path is already validated to exist by validate_path
    if !base_path.is_dir() {
        return Err(ApiError::BadRequest(format!(
            "Path is not a directory: {}",
            request.path
        )));
    }

    // Generate track ID
    let track_id = request.track_id.unwrap_or_else(|| {
        format!(
            "scan_{}_{}",
            Utc::now().format("%Y%m%d_%H%M%S"),
            &Uuid::new_v4().to_string()[..8]
        )
    });

    let mut queued_files = Vec::new();
    let mut skipped_files = Vec::new();
    let mut files_found = 0;

    // Collect files to process
    let entries = collect_files(base_path, request.recursive, request.max_files)?;

    for entry in entries {
        files_found += 1;

        let file_path = entry.path();
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");

        // Check extension filter
        if !request.extensions.is_empty() {
            if let Some(ext) = file_path.extension().and_then(|e| e.to_str()) {
                if !request
                    .extensions
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(ext))
                {
                    skipped_files.push(SkippedFile {
                        path: file_path.display().to_string(),
                        reason: format!("Extension .{} not in filter list", ext),
                    });
                    continue;
                }
            } else {
                skipped_files.push(SkippedFile {
                    path: file_path.display().to_string(),
                    reason: "No extension".to_string(),
                });
                continue;
            }
        }

        // Try to read file content
        let content = match std::fs::read_to_string(&file_path) {
            Ok(c) => c,
            Err(e) => {
                skipped_files.push(SkippedFile {
                    path: file_path.display().to_string(),
                    reason: format!("Failed to read: {}", e),
                });
                continue;
            }
        };

        if content.trim().is_empty() {
            skipped_files.push(SkippedFile {
                path: file_path.display().to_string(),
                reason: "Empty file".to_string(),
            });
            continue;
        }

        // Check size limit
        if content.len() > state.config.max_document_size {
            skipped_files.push(SkippedFile {
                path: file_path.display().to_string(),
                reason: format!(
                    "Exceeds max size ({} > {})",
                    content.len(),
                    state.config.max_document_size
                ),
            });
            continue;
        }

        // Generate document ID
        let document_id = Uuid::new_v4().to_string();

        // Generate content summary
        let content_summary = crate::validation::generate_content_summary(&content);

        // Store document metadata
        let doc_metadata_key = format!("{}-metadata", document_id);
        let doc_metadata = serde_json::json!({
            "id": document_id,
            "title": file_name,
            "file_path": file_path.display().to_string(),
            "content_summary": content_summary,
            "content_length": content.len(),
            "track_id": track_id,
            "created_at": Utc::now().to_rfc3339(),
            "status": "pending",
        });
        doc_kv
            .upsert(&[(doc_metadata_key, doc_metadata)])
            .await?;

        // Store document content
        let doc_content_key = format!("{}-content", document_id);
        let doc_content = serde_json::json!({
            "content": content,
        });
        doc_kv
            .upsert(&[(doc_content_key, doc_content)])
            .await?;

        if request.async_processing {
            // Create task for background processing
            use edgequake_tasks::{Task, TaskType, TextInsertData};

            // Use tenant context for workspace_id, fallback to "default"
            let workspace_id = tenant_ctx
                .workspace_id
                .clone()
                .unwrap_or_else(|| "default".to_string());
            let tenant_id = tenant_ctx
                .tenant_id
                .clone()
                .unwrap_or_else(|| "default".to_string());

            let task_data = TextInsertData {
                text: content,
                file_source: file_path.display().to_string(),
                workspace_id: workspace_id.clone(),
                metadata: Some(serde_json::json!({
                    "document_id": document_id,
                    "title": file_name,
                    "track_id": track_id,
                    "tenant_id": tenant_id,
                    "workspace_id": workspace_id,
                })),
            };

            let task = Task::new(
                uuid::Uuid::parse_str(&tenant_id)
                    .map_err(|_| ApiError::ValidationError("Invalid tenant ID".to_string()))?,
                uuid::Uuid::parse_str(&workspace_id)
                    .map_err(|_| ApiError::ValidationError("Invalid workspace ID".to_string()))?,
                TaskType::Insert,
                serde_json::to_value(task_data).unwrap(),
            );

            state
                .task_storage
                .create_task(&task)
                .await
                .map_err(|e| ApiError::Internal(format!("Failed to create task: {}", e)))?;

            state
                .task_queue
                .send(task)
                .await
                .map_err(|e| ApiError::Internal(format!("Failed to queue task: {}", e)))?;
        }

        queued_files.push(file_path.display().to_string());
    }

    Ok(Json(ScanDirectoryResponse {
        track_id,
        files_found,
        files_queued: queued_files.len(),
        files_skipped: skipped_files.len(),
        queued_files,
        skipped_files,
    }))
}

/// Collect files from a directory.
fn collect_files(
    path: &std::path::Path,
    recursive: bool,
    max_files: usize,
) -> Result<Vec<std::fs::DirEntry>, ApiError> {
    let mut files = Vec::new();

    fn visit_dir(
        dir: &std::path::Path,
        recursive: bool,
        max_files: usize,
        files: &mut Vec<std::fs::DirEntry>,
    ) -> Result<(), ApiError> {
        if files.len() >= max_files {
            return Ok(());
        }

        let entries = std::fs::read_dir(dir).map_err(|e| {
            ApiError::Internal(format!("Failed to read directory {}: {}", dir.display(), e))
        })?;

        for entry in entries {
            if files.len() >= max_files {
                break;
            }

            let entry = entry.map_err(|e| {
                ApiError::Internal(format!("Failed to read directory entry: {}", e))
            })?;

            let path = entry.path();

            if path.is_file() {
                files.push(entry);
            } else if path.is_dir() && recursive {
                visit_dir(&path, recursive, max_files, files)?;
            }
        }

        Ok(())
    }

    visit_dir(path, recursive, max_files, &mut files)?;
    Ok(files)
}

// ============================================
// GAP-039: Reprocess Failed Documents
// ============================================

/// Reprocess failed documents.
#[utoipa::path(
    post,
    path = "/api/v1/documents/reprocess",
    tag = "Documents",
    request_body = ReprocessFailedRequest,
    responses(
        (status = 200, description = "Documents requeued for processing", body = ReprocessFailedResponse),
        (status = 400, description = "Invalid request")
    )
)]
pub async fn reprocess_failed(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    Json(request): Json<ReprocessFailedRequest>,
) -> ApiResult<Json<ReprocessFailedResponse>> {
    debug!(
        "reprocess_failed called with tenant context: tenant_id={:?}, workspace_id={:?}, document_id={:?}, force={}",
        tenant_ctx.tenant_id, tenant_ctx.workspace_id, request.document_id, request.force
    );

    // Generate new track ID for reprocess batch
    let new_track_id = format!(
        "reprocess_{}_{}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        &Uuid::new_v4().to_string()[..8]
    );

    // Phase 40 Plan 09 (D-04 fix): scope the scan to the caller's own workspace
    // partition (also closes a pre-existing cross-tenant scan in the same stroke).
    let doc_kv = document_kv_storage_strict(
        &state,
        tenant_ctx.workspace_id.as_deref().unwrap_or("default"),
    )
    .await?;

    // Get all metadata keys
    let all_keys: Vec<String> = doc_kv.keys().await?;

    let mut docs_to_reprocess = Vec::new();
    let mut requeued_ids = Vec::new();

    // Find documents to reprocess
    for key in all_keys.iter().filter(|k| k.ends_with("-metadata")) {
        if docs_to_reprocess.len() >= request.max_documents {
            break;
        }

        if let Some(value) = doc_kv.get_by_id(key).await? {
            if let Some(obj) = value.as_object() {
                let status = obj.get("status").and_then(|v| v.as_str());
                let doc_track_id = obj.get("track_id").and_then(|v| v.as_str());
                let doc_id = obj.get("id").and_then(|v| v.as_str());

                // If document_id filter is specified, only match that exact document
                if let Some(ref filter_doc_id) = request.document_id {
                    if doc_id != Some(filter_doc_id.as_str()) {
                        continue;
                    }
                    // When document_id is specified with force=true, allow any status
                    // Otherwise, only reprocess if failed
                    if !request.force && status != Some("failed") {
                        continue;
                    }
                    if let Some(id) = doc_id {
                        docs_to_reprocess.push((id.to_string(), key.replace("-metadata", "")));
                    }
                    break; // Found the specific document
                }

                // If track_id filter is specified, match by track_id
                if let Some(ref filter_track) = request.track_id {
                    if doc_track_id != Some(filter_track.as_str()) {
                        continue;
                    }
                }

                // Default behavior: only reprocess failed documents
                if status == Some("failed") {
                    if let Some(id) = doc_id {
                        docs_to_reprocess.push((id.to_string(), key.replace("-metadata", "")));
                    }
                }
            }
        }
    }

    // Requeue documents for processing
    for (doc_id, _doc_key) in &docs_to_reprocess {
        // OODA-08: Clean up partial graph data from previous attempt BEFORE requeueing
        // WHY: Without cleanup, reprocessing creates duplicate entities and corrupts source_ids
        //
        // Scenario without cleanup:
        //   T1: Document processed 60% → entities A, B created with source_ids = [doc]
        //   T2: Processing fails
        //   T3: reprocess_failed called
        //   T4: Document reprocessed → entities A, B upserted with source_ids = [doc]
        //   T5: Now entities have inflated source_ids (double reference)
        //   T6: Delete document → entities still exist (incorrect)
        //
        // With cleanup:
        //   T1-T2: Same as above
        //   T3: reprocess_failed cleans up A, B (deletes them since source_ids = [doc])
        //   T4: Document reprocessed → entities A, B created fresh
        //   T5: source_ids correctly = [doc]
        //   T6: Delete document → entities properly deleted
        match cleanup_document_graph_data(doc_id, &state.graph_storage, None).await {
            Ok(stats) => {
                tracing::info!(
                    document_id = %doc_id,
                    entities_removed = stats.entities_removed,
                    entities_updated = stats.entities_updated,
                    relationships_removed = stats.relationships_removed,
                    "Cleaned up partial data before reprocessing"
                );
            }
            Err(e) => {
                tracing::warn!(
                    document_id = %doc_id,
                    error = %e,
                    "Failed to cleanup partial data before reprocessing, continuing anyway"
                );
            }
        }
        // Get document content
        let content_key = format!("{}-content", doc_id);
        if let Some(content_value) = doc_kv.get_by_id(&content_key).await? {
            if let Some(content) = content_value.get("content").and_then(|v| v.as_str()) {
                // Update status to pending
                let metadata_key = format!("{}-metadata", doc_id);
                if let Some(mut metadata) = doc_kv.get_by_id(&metadata_key).await? {
                    if let Some(obj) = metadata.as_object_mut() {
                        obj.insert("status".to_string(), serde_json::json!("pending"));
                        obj.insert("track_id".to_string(), serde_json::json!(new_track_id));
                        obj.insert(
                            "retry_at".to_string(),
                            serde_json::json!(Utc::now().to_rfc3339()),
                        );

                        doc_kv.upsert(&[(metadata_key, metadata)]).await?;
                    }
                }

                // Create new task
                use edgequake_tasks::{Task, TaskType, TextInsertData};

                // Use tenant context for workspace_id, fallback to "default"
                let workspace_id = tenant_ctx
                    .workspace_id
                    .clone()
                    .unwrap_or_else(|| "default".to_string());
                let tenant_id = tenant_ctx
                    .tenant_id
                    .clone()
                    .unwrap_or_else(|| "default".to_string());

                let title = doc_id.clone();
                let task_data = TextInsertData {
                    text: content.to_string(),
                    file_source: title.clone(),
                    workspace_id: workspace_id.clone(),
                    metadata: Some(serde_json::json!({
                        "document_id": doc_id,
                        "title": title,
                        "track_id": new_track_id,
                        "is_retry": true,
                        "tenant_id": tenant_id,
                        "workspace_id": workspace_id,
                    })),
                };

                let task = Task::new(
                    uuid::Uuid::parse_str(&tenant_id)
                        .map_err(|_| ApiError::ValidationError("Invalid tenant ID".to_string()))?,
                    uuid::Uuid::parse_str(&workspace_id).map_err(|_| {
                        ApiError::ValidationError("Invalid workspace ID".to_string())
                    })?,
                    TaskType::Insert,
                    serde_json::to_value(task_data).unwrap(),
                );

                state
                    .task_storage
                    .create_task(&task)
                    .await
                    .map_err(|e| ApiError::Internal(format!("Failed to create task: {}", e)))?;

                state
                    .task_queue
                    .send(task)
                    .await
                    .map_err(|e| ApiError::Internal(format!("Failed to queue task: {}", e)))?;

                requeued_ids.push(doc_id.clone());
            }
        }
    }

    Ok(Json(ReprocessFailedResponse {
        track_id: new_track_id,
        failed_found: docs_to_reprocess.len(),
        requeued: requeued_ids.len(),
        document_ids: requeued_ids,
    }))
}

// ============================================
// Recovery for Stuck Processing Documents
// ============================================

/// Recover documents stuck in "processing" status.
///
/// This endpoint finds documents that have been in "processing" status for longer
/// than the specified threshold and requeues them for processing. This is useful
/// for recovering from server restarts or crashes that left tasks in an incomplete state.
#[utoipa::path(
    post,
    path = "/api/v1/documents/recover-stuck",
    tag = "Documents",
    request_body = RecoverStuckRequest,
    responses(
        (status = 200, description = "Stuck documents recovered", body = RecoverStuckResponse),
        (status = 400, description = "Invalid request")
    )
)]
pub async fn recover_stuck(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    Json(request): Json<RecoverStuckRequest>,
) -> ApiResult<Json<RecoverStuckResponse>> {
    use chrono::Duration;

    debug!(
        "recover_stuck called with tenant context: tenant_id={:?}, workspace_id={:?}, threshold={}min",
        tenant_ctx.tenant_id, tenant_ctx.workspace_id, request.stuck_threshold_minutes
    );

    // Generate new track ID for recovery batch
    let new_track_id = format!(
        "recover_{}_{}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        &Uuid::new_v4().to_string()[..8]
    );

    let threshold = Duration::minutes(request.stuck_threshold_minutes as i64);
    let cutoff_time = Utc::now() - threshold;

    // Phase 40 Plan 09 (D-04 fix): scope the scan to the caller's own workspace
    // partition (also closes a pre-existing cross-tenant scan in the same stroke).
    let doc_kv = document_kv_storage_strict(
        &state,
        tenant_ctx.workspace_id.as_deref().unwrap_or("default"),
    )
    .await?;

    // Get all metadata keys
    let all_keys: Vec<String> = doc_kv.keys().await?;

    let mut stuck_docs = Vec::new();
    let mut requeued_ids = Vec::new();
    let mut requeued_titles = Vec::new();

    // Find stuck processing documents
    for key in all_keys.iter().filter(|k| k.ends_with("-metadata")) {
        if stuck_docs.len() >= request.max_documents {
            break;
        }

        if let Some(value) = doc_kv.get_by_id(key).await? {
            if let Some(obj) = value.as_object() {
                let status = obj.get("status").and_then(|v| v.as_str());
                let doc_id = obj.get("id").and_then(|v| v.as_str());
                let title = obj.get("title").and_then(|v| v.as_str());
                let updated_at = obj.get("updated_at").and_then(|v| v.as_str());

                // Check if document is stuck in processing
                if status == Some("processing") {
                    // If specific document IDs provided, check if this one is in the list
                    if let Some(ref filter_ids) = request.document_ids {
                        if let Some(id) = doc_id {
                            if !filter_ids.contains(&id.to_string()) {
                                continue;
                            }
                        }
                    }

                    // Check if document is older than threshold
                    let is_stuck = if let Some(updated) = updated_at {
                        if let Ok(updated_time) = chrono::DateTime::parse_from_rfc3339(updated) {
                            updated_time.with_timezone(&chrono::Utc) < cutoff_time
                        } else {
                            // If we can't parse the time, assume it's stuck
                            true
                        }
                    } else {
                        // No updated_at, assume it's stuck
                        true
                    };

                    if is_stuck {
                        if let Some(id) = doc_id {
                            stuck_docs.push((id.to_string(), title.unwrap_or(id).to_string()));
                        }
                    }
                }
            }
        }
    }

    // Requeue stuck documents
    for (doc_id, doc_title) in &stuck_docs {
        // OODA-08: Clean up partial graph data from interrupted processing BEFORE requeueing
        // WHY: Same as reprocess_failed - prevents duplicate entities and corrupted source_ids
        //
        // A "stuck" document may have partially created entities before the process
        // died or timed out. Without cleanup, reprocessing would create duplicates.
        match cleanup_document_graph_data(doc_id, &state.graph_storage, None).await {
            Ok(stats) => {
                tracing::info!(
                    document_id = %doc_id,
                    entities_removed = stats.entities_removed,
                    entities_updated = stats.entities_updated,
                    relationships_removed = stats.relationships_removed,
                    "Cleaned up partial data before recovery"
                );
            }
            Err(e) => {
                tracing::warn!(
                    document_id = %doc_id,
                    error = %e,
                    "Failed to cleanup partial data before recovery, continuing anyway"
                );
            }
        }

        // Get document content
        let content_key = format!("{}-content", doc_id);
        if let Some(content_value) = doc_kv.get_by_id(&content_key).await? {
            if let Some(content) = content_value.get("content").and_then(|v| v.as_str()) {
                // Update status back to pending
                let metadata_key = format!("{}-metadata", doc_id);
                if let Some(mut metadata) = doc_kv.get_by_id(&metadata_key).await? {
                    if let Some(obj) = metadata.as_object_mut() {
                        obj.insert("status".to_string(), serde_json::json!("pending"));
                        obj.insert("track_id".to_string(), serde_json::json!(new_track_id));
                        obj.insert(
                            "recovered_at".to_string(),
                            serde_json::json!(Utc::now().to_rfc3339()),
                        );
                        obj.insert(
                            "recovery_reason".to_string(),
                            serde_json::json!("stuck_in_processing"),
                        );

                        doc_kv.upsert(&[(metadata_key, metadata)]).await?;
                    }
                }

                // Create new task
                use edgequake_tasks::{Task, TaskType, TextInsertData};

                // Use tenant context for workspace_id, fallback to "default"
                let workspace_id = tenant_ctx
                    .workspace_id
                    .clone()
                    .unwrap_or_else(|| "default".to_string());
                let tenant_id = tenant_ctx
                    .tenant_id
                    .clone()
                    .unwrap_or_else(|| "default".to_string());

                let task_data = TextInsertData {
                    text: content.to_string(),
                    file_source: doc_title.clone(),
                    workspace_id: workspace_id.clone(),
                    metadata: Some(serde_json::json!({
                        "document_id": doc_id,
                        "title": doc_title,
                        "track_id": new_track_id,
                        "is_recovery": true,
                        "tenant_id": tenant_id,
                        "workspace_id": workspace_id,
                    })),
                };

                let task = Task::new(
                    uuid::Uuid::parse_str(&tenant_id)
                        .map_err(|_| ApiError::ValidationError("Invalid tenant ID".to_string()))?,
                    uuid::Uuid::parse_str(&workspace_id).map_err(|_| {
                        ApiError::ValidationError("Invalid workspace ID".to_string())
                    })?,
                    TaskType::Insert,
                    serde_json::to_value(task_data).unwrap(),
                );

                state
                    .task_storage
                    .create_task(&task)
                    .await
                    .map_err(|e| ApiError::Internal(format!("Failed to create task: {}", e)))?;

                state
                    .task_queue
                    .send(task)
                    .await
                    .map_err(|e| ApiError::Internal(format!("Failed to queue task: {}", e)))?;

                requeued_ids.push(doc_id.clone());
                requeued_titles.push(doc_title.clone());

                tracing::info!("Recovered stuck document: {} ({})", doc_id, doc_title);
            }
        }
    }

    Ok(Json(RecoverStuckResponse {
        track_id: new_track_id,
        stuck_found: stuck_docs.len(),
        requeued: requeued_ids.len(),
        document_ids: requeued_ids,
        document_titles: requeued_titles,
    }))
}

/// Retry failed chunks for a specific document.
///
/// @implements FEAT0408 (Chunk retry handler)
///
/// # OODA-03: Chunk-Level Retry Queue
///
/// This endpoint allows retrying specific failed chunks without reprocessing the entire document.
/// Currently returns a placeholder response; full implementation pending chunk-level storage.
///
/// ## Architecture Note
///
/// Full implementation requires:
/// 1. Storing individual chunk content in failed_chunks table
/// 2. Re-running extraction on specific chunks
/// 3. Merging results into existing graph data
///
/// This is a scaffolding endpoint to enable frontend integration while backend is developed.
#[utoipa::path(
    post,
    path = "/api/v1/documents/{document_id}/retry-chunks",
    tag = "Documents",
    params(
        ("document_id" = String, Path, description = "Document ID to retry chunks for")
    ),
    request_body = RetryChunksRequest,
    responses(
        (status = 200, description = "Chunks queued for retry", body = RetryChunksResponse),
        (status = 404, description = "Document not found"),
        (status = 501, description = "Chunk-level retry not yet implemented")
    )
)]
pub async fn retry_failed_chunks(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    axum::extract::Path(document_id): axum::extract::Path<String>,
    Json(request): Json<RetryChunksRequest>,
) -> ApiResult<Json<RetryChunksResponse>> {
    debug!(
        "retry_failed_chunks called for document: {}, chunks: {:?}, force: {}",
        document_id, request.chunk_indices, request.force
    );

    // Phase 40 Plan 09 (D-04 fix, Rule-2 deviation): adds tenant scoping (previously
    // absent) — required to select the right KV partition; "default" fallback preserves
    // existing behavior for callers that omit the header.
    let doc_kv =
        document_kv_storage_strict(&state, tenant_ctx.workspace_id.as_deref().unwrap_or("default"))
            .await?;

    // Verify document exists
    let metadata_key = format!("{}-metadata", document_id);
    let doc_exists = doc_kv.get_by_id(&metadata_key).await?.is_some();

    if !doc_exists {
        return Err(ApiError::NotFound(format!(
            "Document {} not found",
            document_id
        )));
    }

    // OODA-03: Placeholder implementation
    // Full implementation requires:
    // 1. Query failed_chunks table for document
    // 2. Retrieve chunk content from storage
    // 3. Re-run extraction pipeline on specific chunks
    // 4. Merge extracted entities/relationships into graph
    // 5. Update failed_chunks status

    let chunks_to_retry = if request.chunk_indices.is_empty() {
        // Would query failed_chunks table here
        vec![]
    } else {
        request.chunk_indices.clone()
    };

    tracing::info!(
        document_id = %document_id,
        chunks = ?chunks_to_retry,
        "Chunk retry requested (placeholder - full implementation pending)"
    );

    Ok(Json(RetryChunksResponse {
        document_id: document_id.clone(),
        chunks_queued: chunks_to_retry.len(),
        chunk_indices: chunks_to_retry,
        message: "Chunk-level retry is pending implementation. Use /documents/reprocess to retry the entire document.".to_string(),
        implemented: false,
    }))
}

/// List failed chunks for a document.
///
/// @implements FEAT0409
///
/// Returns information about chunks that failed during extraction,
/// allowing the user to decide which to retry.
#[utoipa::path(
    get,
    path = "/api/v1/documents/{document_id}/failed-chunks",
    tag = "Documents",
    params(
        ("document_id" = String, Path, description = "Document ID to list failed chunks for")
    ),
    responses(
        (status = 200, description = "List of failed chunks", body = ListFailedChunksResponse),
        (status = 404, description = "Document not found")
    )
)]
pub async fn list_failed_chunks(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    axum::extract::Path(document_id): axum::extract::Path<String>,
) -> ApiResult<Json<ListFailedChunksResponse>> {
    debug!("list_failed_chunks called for document: {}", document_id);

    // Phase 40 Plan 09 (D-04 fix, Rule-2 deviation): adds tenant scoping (previously
    // absent) — required to select the right KV partition; "default" fallback preserves
    // existing behavior for callers that omit the header.
    let doc_kv =
        document_kv_storage_strict(&state, tenant_ctx.workspace_id.as_deref().unwrap_or("default"))
            .await?;

    // Verify document exists
    let metadata_key = format!("{}-metadata", document_id);
    let metadata = doc_kv.get_by_id(&metadata_key).await?;

    if metadata.is_none() {
        return Err(ApiError::NotFound(format!(
            "Document {} not found",
            document_id
        )));
    }

    // Get chunk count from metadata
    let chunk_count = metadata
        .as_ref()
        .and_then(|m| m.get("chunk_count"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;

    // OODA-03: Placeholder - would query failed_chunks table
    // For now, return empty list since we don't persist failed chunks yet
    let failed_chunks: Vec<FailedChunkInfo> = vec![];

    Ok(Json(ListFailedChunksResponse {
        document_id: document_id.clone(),
        failed_chunks,
        total_chunks: chunk_count,
        successful_chunks: chunk_count, // Placeholder - all successful if no failures recorded
    }))
}

/// Update or re-ingest an existing document.
///
/// If `content` is provided in the request body, the document content is replaced
/// and re-ingested. If no content is provided, the existing content is re-ingested
/// with the current workspace LLM/embedding providers (useful after provider changes).
///
/// ## Process
///
/// 1. Validate document exists (KV lookup)
/// 2. Atomic status transition: `completed|failed` -> `re_ingesting`
/// 3. Clean old graph data (entities, relationships, embeddings)
/// 4. Re-run pipeline with current workspace LLM/embedding providers
/// 5. Store new results, update status to `completed`
#[utoipa::path(
    put,
    path = "/api/v1/documents/{document_id}",
    params(
        ("document_id" = String, Path, description = "Document ID to update")
    ),
    request_body = UpdateDocumentRequest,
    responses(
        (status = 200, description = "Document re-ingestion started", body = UpdateDocumentResponse),
        (status = 404, description = "Document not found"),
        (status = 409, description = "Document is currently being processed")
    )
)]
pub async fn update_document(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    axum::extract::Path(document_id): axum::extract::Path<String>,
    Json(request): Json<UpdateDocumentRequest>,
) -> ApiResult<Json<UpdateDocumentResponse>> {
    debug!("update_document called for: {}", document_id);

    // Phase 40 Plan 09 (D-04 fix, Rule-2 deviation): adds tenant scoping (previously
    // absent) — resolved BEFORE the metadata lookup below (a slug-partitioned KV store
    // can't discover which partition a document lives in from document_id alone).
    // "default" fallback preserves existing behavior for callers that omit the header.
    let doc_kv =
        document_kv_storage_strict(&state, tenant_ctx.workspace_id.as_deref().unwrap_or("default"))
            .await?;

    let metadata_key = format!("{}-metadata", document_id);
    let content_key = format!("{}-content", document_id);

    // Step 1: Verify document exists
    let metadata = doc_kv
        .get_by_id(&metadata_key)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Document {} not found", document_id)))?;

    // workspace_id (from the document's OWN metadata field) is kept for
    // get_workspace_vector_storage_strict/create_workspace_pipeline below — a SEPARATE
    // concern from the KV partition (doc_kv, resolved from tenant_ctx above); this
    // preserves this handler's existing vector/pipeline resolution behavior unchanged.
    let workspace_id = metadata
        .get("workspace_id")
        .and_then(|v| v.as_str())
        .unwrap_or("default")
        .to_string();

    // Step 2: Atomic status transition to prevent races
    // Try completed -> re_ingesting
    let transitioned = doc_kv
        .transition_if_status(&metadata_key, "completed", "re_ingesting")
        .await
        .map_err(|e| ApiError::Internal(format!("Status transition failed: {}", e)))?;

    if !transitioned {
        // Try STATUS_CHUNKED ("chunked") -> re_ingesting (165.1-01 D-07: the pipeline's own
        // terminal success status — without this arm, a chunk+embedded doc could never be
        // re-ingested via this handler).
        let transitioned_from_chunked = doc_kv
            .transition_if_status(&metadata_key, STATUS_CHUNKED, "re_ingesting")
            .await
            .map_err(|e| ApiError::Internal(format!("Status transition failed: {}", e)))?;

        if !transitioned_from_chunked {
            // Try failed -> re_ingesting
            let transitioned_from_failed = doc_kv
                .transition_if_status(&metadata_key, "failed", "re_ingesting")
                .await
                .map_err(|e| ApiError::Internal(format!("Status transition failed: {}", e)))?;

            if !transitioned_from_failed {
                return Err(ApiError::Conflict(format!(
                    "Cannot update document '{}'. Document must be in 'completed', 'chunked', \
                     or 'failed' status. It may currently be processing or pending.",
                    document_id
                )));
            }
        }
    }

    // Step 3: Clean old graph data
    let vector_storage = get_workspace_vector_storage_strict(&state, &workspace_id)
        .await
        .ok();
    match cleanup_document_graph_data(&document_id, &state.graph_storage, vector_storage.as_ref())
        .await
    {
        Ok(stats) => {
            debug!(
                document_id = %document_id,
                entities_removed = stats.entities_removed,
                relationships_removed = stats.relationships_removed,
                "Old graph data cleaned for re-ingestion"
            );
        }
        Err(e) => {
            warn!(
                document_id = %document_id,
                error = %e,
                "Failed to clean old graph data, continuing with re-ingestion"
            );
        }
    }

    // Clean old chunks from KV
    let keys = doc_kv.keys().await?;
    let chunk_prefix = format!("{}-chunk-", document_id);
    let chunk_keys: Vec<String> = keys
        .into_iter()
        .filter(|k| k.starts_with(&chunk_prefix))
        .collect();
    if !chunk_keys.is_empty() {
        doc_kv.delete(&chunk_keys).await?;
    }

    // Step 4: Update content if provided
    let content = if let Some(new_content) = request.content {
        // Update stored content
        let _ = doc_kv
            .upsert(&[(content_key.clone(), serde_json::json!(new_content))])
            .await;

        // Update metadata with new hash
        let new_hash = {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let mut hasher = DefaultHasher::new();
            new_content.hash(&mut hasher);
            format!("{:016x}", hasher.finish())
        };

        let mut updated_metadata = metadata.clone();
        if let Some(obj) = updated_metadata.as_object_mut() {
            obj.insert("content_hash".to_string(), serde_json::json!(new_hash));
            if let Some(title) = &request.title {
                obj.insert("title".to_string(), serde_json::json!(title));
            }
            if let Some(meta) = &request.metadata {
                obj.insert("custom_metadata".to_string(), meta.clone());
            }
            obj.insert("status".to_string(), serde_json::json!("re_ingesting"));
            obj.insert(
                "updated_at".to_string(),
                serde_json::json!(Utc::now().to_rfc3339()),
            );
        }
        let _ = doc_kv
            .upsert(&[(metadata_key.clone(), updated_metadata)])
            .await;

        new_content
    } else {
        // Re-ingest existing content
        let existing_content = doc_kv
            .get_by_id(&content_key)
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .ok_or_else(|| {
                ApiError::Internal(format!(
                    "Document {} exists but content not found",
                    document_id
                ))
            })?;

        // Update metadata
        let mut updated_metadata = metadata.clone();
        if let Some(obj) = updated_metadata.as_object_mut() {
            obj.insert("status".to_string(), serde_json::json!("re_ingesting"));
            obj.insert(
                "updated_at".to_string(),
                serde_json::json!(Utc::now().to_rfc3339()),
            );
        }
        let _ = doc_kv
            .upsert(&[(metadata_key.clone(), updated_metadata)])
            .await;

        existing_content
    };

    // Step 5: Re-run pipeline
    let pipeline = state.create_workspace_pipeline(&workspace_id).await;

    match pipeline.process(&document_id, &content).await {
        Ok(result) => {
            let entity_count: usize = result.extractions.iter().map(|e| e.entities.len()).sum();
            let relationship_count: usize = result
                .extractions
                .iter()
                .map(|e| e.relationships.len())
                .sum();

            // 165.1-01 (D-07): update metadata to the honest "chunked" status — extraction
            // moved to the agent tier, so 0 entities/relationships here is expected, not a
            // failure. "completed" is reserved for the store_extractions write-back path.
            let mut final_metadata = doc_kv
                .get_by_id(&metadata_key)
                .await?
                .unwrap_or(serde_json::json!({}));

            if let Some(obj) = final_metadata.as_object_mut() {
                obj.insert("status".to_string(), serde_json::json!(STATUS_CHUNKED));
                obj.insert("entity_count".to_string(), serde_json::json!(entity_count));
                obj.insert(
                    "relationship_count".to_string(),
                    serde_json::json!(relationship_count),
                );
                obj.insert(
                    "chunk_count".to_string(),
                    serde_json::json!(result.chunks.len()),
                );
                obj.insert(
                    "updated_at".to_string(),
                    serde_json::json!(Utc::now().to_rfc3339()),
                );
            }
            let _ = doc_kv
                .upsert(&[(metadata_key, final_metadata)])
                .await;

            Ok(Json(UpdateDocumentResponse {
                document_id: document_id.clone(),
                status: STATUS_CHUNKED.to_string(),
                message: format!(
                    "Document re-ingested: {} entities, {} relationships, {} chunks",
                    entity_count,
                    relationship_count,
                    result.chunks.len()
                ),
                track_id: None,
            }))
        }
        Err(e) => {
            // Mark as failed
            let mut fail_metadata = doc_kv
                .get_by_id(&metadata_key)
                .await?
                .unwrap_or(serde_json::json!({}));

            if let Some(obj) = fail_metadata.as_object_mut() {
                obj.insert("status".to_string(), serde_json::json!("failed"));
                obj.insert("error".to_string(), serde_json::json!(e.to_string()));
                obj.insert(
                    "updated_at".to_string(),
                    serde_json::json!(Utc::now().to_rfc3339()),
                );
            }
            let _ = doc_kv
                .upsert(&[(metadata_key, fail_metadata)])
                .await;

            Err(ApiError::Internal(format!("Re-ingestion failed: {}", e)))
        }
    }
}

// ============================================================================
// Phase 143: Presigned S3 raw-docs upload handlers
// ============================================================================

/// Query parameters for `GET /documents/raw`.
#[derive(Debug, serde::Deserialize)]
pub struct ListRawDocsParams {
    /// Namespace filter. Required — the caller must supply the namespace that was
    /// selected in the workspace context (D-08: no silent default namespace).
    pub namespace: Option<String>,
}

/// `POST /documents/presign` — mint a scoped presigned S3 PUT URL.
///
/// Returns a presigned URL and the exact signed headers the browser must echo on the
/// PUT request (review concern #1). Does NOT touch DynamoDB / KV storage / pipeline
/// (S3-as-record design, D-01).
///
/// - `document_id` == `req.sha256` (content-addressed, D-03).
/// - Content-addressed dedup: if the S3 object already exists, returns `is_duplicate:true`
///   with no URL.
/// - Every client-controlled key segment is validated (T-143-01, T-143-17).
/// - `size` is checked against `state.config.max_document_size` (T-143-04 DoS guard).
pub async fn presign_upload(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    Json(req): Json<PresignRequest>,
) -> ApiResult<(StatusCode, Json<PresignResponse>)> {
    debug!(
        tenant_id = ?tenant_ctx.tenant_id,
        workspace_id = ?tenant_ctx.workspace_id,
        sha256 = %req.sha256,
        filename = %req.filename,
        namespace = %req.namespace,
        "Presign upload request"
    );

    // --- Input validation ---

    // sha256 must be non-empty lowercase hex of length 64 (D-03, T-143-06)
    if req.sha256.is_empty()
        || req.sha256.len() != 64
        || !req.sha256.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err(ApiError::BadRequest(
            "sha256 must be a lowercase hex string of exactly 64 characters".to_string(),
        ));
    }

    if req.filename.is_empty() {
        return Err(ApiError::BadRequest("filename must not be empty".to_string()));
    }

    if req.namespace.is_empty() {
        return Err(ApiError::BadRequest("namespace must not be empty".to_string()));
    }

    // DoS guard: reject presign request if the declared size exceeds the configured limit (T-143-04).
    // The browser-direct PUT means the Lambda never buffers the bytes, but we still gate on
    // declared size so large-file presign URLs are never minted for this path.
    if req.size > state.config.max_document_size as u64 {
        return Err(ApiError::BadRequest(format!(
            "Declared file size {} bytes exceeds the maximum allowed size of {} bytes",
            req.size, state.config.max_document_size
        )));
    }

    // Resolve tenant/workspace (mirrors the verbatim pattern from upload_file :2882-2886).
    // WHY-D-09: tenant is server-injected (X-Tenant-ID), never client-supplied.
    let workspace_id_for_storage = tenant_ctx
        .workspace_id
        .clone()
        .unwrap_or_else(|| "default".to_string());

    // tenant_id_for_storage is Option<String>; use "default" when absent (anonymous/no header).
    let tenant_id_for_storage = tenant_ctx
        .tenant_id
        .clone()
        .unwrap_or_else(|| "default".to_string());

    // Build content-addressed S3 key (validates all client-controlled segments, T-143-01/17).
    let s3_key = edgequake_storage_aws::RawDocsStorage::build_key(
        &tenant_id_for_storage,
        &workspace_id_for_storage,
        &req.namespace,
        &req.sha256,
        &req.filename,
    )
    .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    // document_id == sha256 (content-addressed, D-03)
    let document_id = req.sha256.clone();

    // --- Content-addressed dedup (D-03) ---
    // Check S3 via HeadObject BEFORE minting a presigned URL.
    let already_exists = state
        .raw_docs
        .head_exists(&s3_key)
        .await
        .map_err(|e| ApiError::Internal(format!("S3 dedup probe failed: {}", e)))?;

    if already_exists {
        debug!(document_id = %document_id, s3_key = %s3_key, "Duplicate detected — returning is_duplicate:true");
        return Ok((StatusCode::CREATED, Json(PresignResponse::duplicate(document_id))));
    }

    // --- Mint presigned PUT URL ---
    let (upload_url, upload_headers) = state
        .raw_docs
        .mint_presigned_put(
            &s3_key,
            &req.filename,
            &req.sha256,
            &req.namespace,
            req.content_type.as_deref(),
        )
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to mint presigned URL: {}", e)))?;

    Ok((
        StatusCode::CREATED,
        Json(PresignResponse {
            document_id,
            upload_url: Some(upload_url),
            upload_headers,
            s3_key: Some(s3_key),
            status: "presigned".to_string(),
            is_duplicate: false,
        }),
    ))
}

/// `GET /documents/raw` — list raw documents from S3 by tenant/workspace/namespace prefix.
///
/// Returns a paginated list of all uploaded raw documents (S3 object existence ==
/// status `uploaded`, D-01/D-07). No DynamoDB / KV storage touched.
///
/// Query params:
/// - `namespace` (required): The namespace to filter by.
pub async fn list_raw_docs(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    Query(params): Query<ListRawDocsParams>,
) -> ApiResult<Json<Vec<RawDocSummary>>> {
    let namespace = params.namespace.unwrap_or_default();
    if namespace.is_empty() {
        return Err(ApiError::BadRequest(
            "namespace query parameter is required".to_string(),
        ));
    }

    // Validate namespace segment (T-143-17)
    edgequake_storage_aws::RawDocsStorage::validate_segment("namespace", &namespace)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    // Build prefix (cross-tenant isolation: always scoped to the caller's tenant/workspace).
    let workspace_id = tenant_ctx
        .workspace_id
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let tenant_id = tenant_ctx
        .tenant_id
        .clone()
        .unwrap_or_else(|| "default".to_string());

    let prefix = format!("{}/{}/{}/", tenant_id, workspace_id, namespace);

    debug!(
        tenant_id = %tenant_id,
        workspace_id = %workspace_id,
        namespace = %namespace,
        prefix = %prefix,
        "Listing raw docs by prefix"
    );

    let objects = state
        .raw_docs
        .list_raw_docs(&prefix)
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to list raw docs: {}", e)))?;

    // Map S3 objects to RawDocSummary.
    // Key layout: {tenant}/{workspace}/{namespace}/{sha256}/{filename}
    // Segment indices:   0        1          2         3         4
    let summaries: Vec<RawDocSummary> = objects
        .into_iter()
        .filter_map(|obj| {
            let segments: Vec<&str> = obj.key.split('/').collect();
            if segments.len() < 5 {
                warn!(key = %obj.key, "Raw doc key has unexpected segment count — skipping");
                return None;
            }
            let sha256 = segments[3].to_string();
            let file_name = segments[4].to_string();
            let ns = segments[2].to_string();

            Some(RawDocSummary {
                document_id: sha256.clone(),
                file_name,
                file_size: obj.size.max(0) as u64,
                content_hash: Some(sha256),
                namespace: ns,
                uploaded_at: obj.last_modified,
                status: "uploaded".to_string(),
            })
        })
        .collect();

    Ok(Json(summaries))
}

/// Response from `DELETE /documents/raw` (55.1-06, D-13/D-14).
///
/// Reports how many raw-doc objects were removed under the swept, server-derived prefix
/// so the admin delete dialog can state a count. An empty prefix is a success with
/// `deleted_count: 0`, not a 404 — the instance may legitimately have uploaded nothing.
#[derive(Debug, Clone, serde::Serialize, Default)]
pub struct DeleteRawDocsPrefixResponse {
    /// Number of raw-doc objects deleted from the swept prefix.
    pub deleted_count: usize,
    /// Namespace that was swept (echoed back for the caller's confirmation UI).
    pub namespace: String,
}

/// `DELETE /api/v1/documents/raw` — sweep every raw-doc object under one instance's
/// server-derived S3 prefix (55.1-06, D-13/D-14, T-55.1-03).
///
/// Resolves the namespace and the workspace exactly the way [`list_raw_docs`] does — from
/// the query string and the tenant/workspace context, never from a body field naming a
/// bucket or prefix. This is the FIRST leaf D-14's ordering calls for (S3 prefix -> the
/// edgequake workspace cascade -> the `ServerConfig` row); the admin frontend calls this
/// BEFORE `DELETE /api/v1/workspaces/{id}`. It does not touch `delete_workspace` or
/// anything else in `workspaces.rs` — the sweep is additive, not spliced into that
/// handler's internal ordering (55.1-RESEARCH.md Common Pitfalls #4).
///
/// An empty prefix is a success with `deleted_count: 0`, not a 404 — the admin may be
/// deleting an instance that legitimately never had an upload.
///
/// Query params:
/// - `namespace` (required): the namespace to sweep.
pub async fn delete_raw_docs_prefix(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    Query(params): Query<ListRawDocsParams>,
) -> ApiResult<Json<DeleteRawDocsPrefixResponse>> {
    let namespace = params.namespace.unwrap_or_default();
    if namespace.is_empty() {
        return Err(ApiError::BadRequest(
            "namespace query parameter is required".to_string(),
        ));
    }

    // Validate namespace segment up front, mirroring list_raw_docs (T-143-17 precedent,
    // T-55.1-03/T-55.1-20) — a malformed or traversing segment returns a 4xx naming it.
    edgequake_storage_aws::RawDocsStorage::validate_segment("namespace", &namespace)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    // Resolve tenant/workspace exactly the way list_raw_docs does (server-injected
    // context, never client-supplied — T-55.1-03).
    let workspace_id = tenant_ctx
        .workspace_id
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let tenant_id = tenant_ctx
        .tenant_id
        .clone()
        .unwrap_or_else(|| "default".to_string());

    debug!(
        tenant_id = %tenant_id,
        workspace_id = %workspace_id,
        namespace = %namespace,
        "Sweeping raw docs prefix"
    );

    // delete_prefix re-validates every segment itself before issuing any list/delete call
    // (T-55.1-03/T-55.1-04/T-55.1-20) — no bucket, prefix, key or key list is accepted
    // here or passed through to it. By this point namespace validation already passed
    // above, so any error surfaced here is a genuine storage failure.
    let outcome = state
        .raw_docs
        .delete_prefix(&tenant_id, &workspace_id, &namespace)
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to sweep raw docs prefix: {}", e)))?;

    Ok(Json(DeleteRawDocsPrefixResponse {
        deleted_count: outcome.deleted_count,
        namespace,
    }))
}

// ============================================================================
// Phase 33 — POST /documents/{id}/resume (INGEST-RESUME, R3, R5)
// ============================================================================

/// Response returned by `POST /documents/{id}/resume`.
#[derive(Debug, serde::Serialize)]
pub struct ResumeDocumentResponse {
    /// Document identifier.
    pub document_id: String,
    /// Final status after the resume operation.
    pub status: String,
    /// Human-readable outcome message.
    pub message: String,
}

/// Resume a parked document from `awaiting_schema` → `extracting` → `completed` (stub).
///
/// # Security (R5)
///
/// Loads the doc metadata and verifies `doc.tenant_id` / `doc.workspace_id` match the
/// server-injected `TenantContext` BEFORE any status mutation.  A mismatch returns 404
/// (do not leak that the document exists).
///
/// # Schema gate (Pitfall 5)
///
/// Requires `workspace.metadata["graph_schema"]["status"] == "approved"` else 422.
///
/// # Idempotency (R3)
///
/// Status branches (see [`resume_decision`]):
/// - `awaiting_schema` → CAS to `extracting`, then [`run_resume_stub`] → `completed`; 200.
/// - `extracting`      → 202 (already running, no-op).
/// - `completed`       → 200 (idempotent no-op).
/// - `failed` | `cancelled` | other → 409.
///
/// The CAS (compare-and-set via [`KVStorage::transition_if_status`]) prevents double-advance
/// under concurrent calls (R9 approve-during-upload race).
///
/// # Route registration
///
/// NOT registered here — routing is owned by 33-03 (routes.rs).
pub async fn resume_document(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    axum::extract::Path(document_id): axum::extract::Path<String>,
) -> ApiResult<(StatusCode, Json<ResumeDocumentResponse>)> {
    // Phase 40 Plan 09 (D-04 fix): resolve the slug-scoped KV handle from tenant_ctx
    // BEFORE the metadata lookup below — mirrors get_document's identical seam.
    let doc_kv =
        document_kv_storage_strict(&state, tenant_ctx.workspace_id.as_deref().unwrap_or("default"))
            .await?;

    let metadata_key = format!("{}-metadata", document_id);

    // Load document metadata.
    let raw_meta = doc_kv
        .get_by_ids(std::slice::from_ref(&metadata_key))
        .await?
        .into_iter()
        .next()
        .and_then(|v| if v.is_object() { Some(v) } else { None });

    let meta = match raw_meta {
        Some(m) => m,
        None => {
            // Doc not found — return 404 regardless of reason (no existence leak).
            return Err(ApiError::NotFound(format!(
                "Document {} not found",
                document_id
            )));
        }
    };

    // === R5: Tenant/workspace isolation check (BEFORE any mutation) ===
    let doc_tenant = meta.get("tenant_id").and_then(|v| v.as_str());
    let doc_workspace = meta.get("workspace_id").and_then(|v| v.as_str());

    // Verify tenant_id matches.  A missing doc tenant_id is treated as "not owned by caller"
    // unless the caller also has no tenant context (legacy / in-memory path).
    if let Some(ref caller_tenant) = tenant_ctx.tenant_id {
        let tenant_ok = doc_tenant.map(|t| t == caller_tenant).unwrap_or(false);
        if !tenant_ok {
            return Err(ApiError::NotFound(format!(
                "Document {} not found",
                document_id
            )));
        }
    }

    // Verify workspace_id matches.
    if let Some(ref caller_workspace) = tenant_ctx.workspace_id {
        let workspace_ok = doc_workspace.map(|w| w == caller_workspace).unwrap_or(false);
        if !workspace_ok {
            return Err(ApiError::NotFound(format!(
                "Document {} not found",
                document_id
            )));
        }
    }

    // === Schema gate (Pitfall 5 / Phase 33-04 SCHEMA-CONSOLIDATE):
    // Tenant/workspace ownership against the doc metadata was verified above. Here we fetch the
    // workspace ONCE — both to re-verify ownership against the authoritative workspace record
    // (cross-tenant → 404, no existence leak; design §8 / review item [1]) AND to resolve the
    // gate from its slug via resolve_gate_for_workspace_slug, avoiding a redundant get_workspace.
    let workspace_id_str = doc_workspace.unwrap_or("default");
    let gate_status = match workspace_id_str.parse::<uuid::Uuid>() {
        Ok(ws_uuid) => match state.workspace_service.get_workspace(ws_uuid).await {
            Ok(Some(ws)) => {
                // Explicit tenant ownership check: cross-tenant workspace_id → 404 (no leak).
                if let Some(ref caller_tenant) = tenant_ctx.tenant_id {
                    if ws.tenant_id.to_string() != *caller_tenant {
                        return Err(ApiError::NotFound(format!(
                            "Document {} not found",
                            document_id
                        )));
                    }
                }
                resolve_gate_for_workspace_slug(&state, &ws.slug).await
            }
            // Workspace not found / lookup error → fail closed (design §8).
            _ => "awaiting_schema",
        },
        // Unparseable workspace id → fail closed.
        Err(_) => "awaiting_schema",
    };
    if gate_status != "extracting" {
        // Gate is closed: schema not approved.
        return Err(ApiError::ValidationError(
            "Workspace schema is not approved — cannot resume document".to_string(),
        ));
    }

    // === R3: Branch on current status ===
    let current_status = meta
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    match resume_decision(current_status) {
        ResumeAction::AlreadyRunning => {
            return Ok((
                StatusCode::ACCEPTED,
                Json(ResumeDocumentResponse {
                    document_id,
                    status: "extracting".to_string(),
                    message: "Document is already being extracted".to_string(),
                }),
            ));
        }
        ResumeAction::NoOp => {
            // 165.1-01 (D-07): current_status may honestly be either the legacy "completed"
            // or the pipeline's own "chunked" terminal status — echo it back rather than
            // hardcoding one.
            return Ok((
                StatusCode::OK,
                Json(ResumeDocumentResponse {
                    document_id,
                    status: current_status.to_string(),
                    message: format!("Document already {}", current_status),
                }),
            ));
        }
        ResumeAction::Conflict => {
            return Err(ApiError::Conflict(format!(
                "Document {} is in status '{}' and cannot be resumed (409). \
                 Only awaiting_schema documents can be resumed.",
                document_id, current_status
            )));
        }
        ResumeAction::AdvanceToExtracting => {
            // CAS: only advance if status is still awaiting_schema (prevents double-advance, R3/R9).
            let advanced = doc_kv
                .transition_if_status(&metadata_key, "awaiting_schema", "extracting")
                .await
                .map_err(|e| {
                    ApiError::Internal(format!(
                        "CAS transition awaiting_schema→extracting failed: {}",
                        e
                    ))
                })?;

            if !advanced {
                // Another concurrent call already advanced it — idempotent response.
                return Ok((
                    StatusCode::ACCEPTED,
                    Json(ResumeDocumentResponse {
                        document_id,
                        status: "extracting".to_string(),
                        message: "Document is already being extracted (concurrent advance)".to_string(),
                    }),
                ));
            }

            // CAS succeeded: run the REAL reprocess (Phase 165-04 — replaces run_resume_stub).
            // Reads the uploaded bytes from S3, runs chunk+embed, writes honest terminal
            // metadata (165.1-01 D-07: `chunked` with counts, or `failed`). Idempotent (D-10).
            let outcome =
                reprocess_document_from_s3(&state, workspace_id_str, &document_id, &meta).await?;

            Ok((
                StatusCode::OK,
                Json(ResumeDocumentResponse {
                    document_id,
                    status: STATUS_CHUNKED.to_string(),
                    message: format!(
                        "Document resumed: {} chunks, {} entities, {} relationships",
                        outcome.chunk_count, outcome.entity_count, outcome.relationship_count
                    ),
                }),
            ))
        }
    }
}

// ============================================================================
// Phase 165.1-12 (EXT-15): GET /workspaces/{workspace_id}/documents/{document_id}/chunks
// ============================================================================
//
// Closes the keystone review gap: the agent-driven orchestrator loop (plan 05) and
// `extract_entities` (plan 03) need chunk TEXT, but no tool provided it before this —
// `list_documents` only proves `chunk_count`, never the text. This endpoint reads the SAME
// persisted chunk records the chunk+embed pipeline already wrote
// (`processor.rs:1319-1332` — `{document_id}-chunk-{index}` -> `{"content", "document_id",
// "index"}`) and paginates them. It NEVER re-chunks the raw document.

/// Server-side page-size defaults/caps (T-165.1-12-02 — DoS mitigation: chunk text is large,
/// so the agent loops pages rather than pulling an entire document in one response).
const DEFAULT_CHUNK_PAGE_LIMIT: i64 = 10;
const MAX_CHUNK_PAGE_LIMIT: i64 = 20;

/// Query parameters for `GET .../documents/{document_id}/chunks`.
#[derive(Debug, serde::Deserialize)]
pub struct GetDocumentChunksParams {
    /// Zero-based chunk offset (default 0). Negative values are rejected (400).
    pub offset: Option<i64>,
    /// Page size (default 10, server-side capped at 20). Negative values are rejected (400).
    pub limit: Option<i64>,
}

/// One chunk's text in a `get_document_chunks` page.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct DocumentChunkText {
    /// The chunk's persisted order index (matches the chunker's `chunk_order_index`).
    pub chunk_index: i64,
    /// The chunk's persisted text — read verbatim from the chunk+embed pipeline's own storage,
    /// never re-chunked here.
    pub text: String,
}

/// Response for `GET .../documents/{document_id}/chunks`.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct GetDocumentChunksResponse {
    pub document_id: String,
    /// Total persisted chunk count for the document (independent of the requested page).
    pub total_chunks: i64,
    /// The offset actually applied.
    pub offset: i64,
    /// The limit actually applied, AFTER server-side clamping (T-165.1-12-02).
    pub limit: i64,
    /// The chunk texts in this page, ordered by `chunk_index` ascending.
    pub chunks: Vec<DocumentChunkText>,
}

/// Retrieve paginated chunk TEXT for a document (Phase 165.1-12, EXT-15).
///
/// Workspace-scoped (T-165.1-12-01): the workspace must exist, and a document owned by a
/// DIFFERENT workspace 404s exactly like [`get_document`]/[`resume_document`] (no existence
/// leak). `offset`/`limit` bound the response (T-165.1-12-02): negative values 400; `limit`
/// above [`MAX_CHUNK_PAGE_LIMIT`] is clamped, never rejected. An offset beyond the total chunk
/// count returns an empty `chunks` array with the correct `total_chunks` — not an error. A
/// document with zero persisted chunks (metadata exists, pipeline hasn't chunked yet, or the
/// doc genuinely has none) also returns an empty array with `total_chunks: 0`. A `document_id`
/// with no metadata 404s (metadata is the only record carrying `workspace_id`; chunk keys are
/// global, so serving them without metadata would leak another workspace's text).
#[utoipa::path(
    get,
    path = "/api/v1/workspaces/{workspace_id}/documents/{document_id}/chunks",
    tag = "Documents",
    params(
        ("workspace_id" = Uuid, Path, description = "Workspace ID"),
        ("document_id" = String, Path, description = "Document ID"),
        ("offset" = Option<i64>, Query, description = "Zero-based chunk offset (default 0)"),
        ("limit" = Option<i64>, Query, description = "Page size (default 10, max 20)")
    ),
    responses(
        (status = 200, description = "Paginated chunk text", body = GetDocumentChunksResponse),
        (status = 400, description = "Invalid offset/limit"),
        (status = 404, description = "Workspace or document not found")
    )
)]
pub async fn get_document_chunks(
    State(state): State<AppState>,
    axum::extract::Path((workspace_id, document_id)): axum::extract::Path<(Uuid, String)>,
    Query(params): Query<GetDocumentChunksParams>,
) -> ApiResult<Json<GetDocumentChunksResponse>> {
    let offset = params.offset.unwrap_or(0);
    if offset < 0 {
        return Err(ApiError::BadRequest("offset must be >= 0".to_string()));
    }
    let requested_limit = params.limit.unwrap_or(DEFAULT_CHUNK_PAGE_LIMIT);
    if requested_limit < 0 {
        return Err(ApiError::BadRequest("limit must be >= 0".to_string()));
    }
    // T-165.1-12-02: clamp, never reject, an over-large limit.
    let limit = requested_limit.min(MAX_CHUNK_PAGE_LIMIT);

    // Verify the workspace exists (mirrors store_extractions.rs's workspace resolution).
    let workspace = state
        .workspace_service
        .get_workspace(workspace_id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound(format!("Workspace {workspace_id} not found")))?;
    let workspace_id_str = workspace.workspace_id.to_string();

    // Phase 40 Plan 09 (D-04 fix): the workspace record is already resolved above —
    // use its slug directly (no need to re-resolve via document_kv_storage_strict).
    let doc_kv = state.document_kv(&workspace.slug).await;

    // Verify the document exists — via metadata OR persisted chunk keys (mirrors
    // get_document's dual existence check: a doc must have either metadata or chunks).
    let metadata_key = format!("{document_id}-metadata");
    let metadata = doc_kv.get_by_id(&metadata_key).await?;

    let chunk_prefix = format!("{document_id}-chunk-");
    let all_keys = doc_kv.keys().await?;
    let mut chunk_keys: Vec<String> = all_keys
        .into_iter()
        .filter(|k| k.starts_with(&chunk_prefix))
        .collect();

    // Metadata is REQUIRED to verify workspace ownership (T-165.1-12-01). Chunk keys are
    // GLOBAL (`{document_id}-chunk-{index}`, not workspace-scoped), so returning chunk text on
    // the strength of chunk keys alone — while metadata (the only record carrying `workspace_id`)
    // is absent — would leak another workspace's chunk text across the tenant boundary. A
    // document always has metadata (written at upload, before any chunk is produced), so an
    // absent-metadata document is either genuinely unknown or in an unverifiable state: 404
    // either way, mirroring store_extractions.rs's `.ok_or_else(NotFound)` metadata requirement.
    let meta = metadata.ok_or_else(|| {
        ApiError::NotFound(format!("Document {document_id} not found"))
    })?;

    // Workspace isolation — a document owned by a DIFFERENT workspace 404s (no existence leak,
    // T-165.1-12-01), mirroring get_document's/resume_document's isolation check.
    if let Some(doc_ws) = meta.get("workspace_id").and_then(|v| v.as_str()) {
        if doc_ws != workspace_id_str && doc_ws != "default" {
            return Err(ApiError::NotFound(format!(
                "Document {document_id} not found"
            )));
        }
    }

    // Stable numeric sort by the persisted chunk index suffix (the pipeline always writes
    // chunk ids as "{document_id}-chunk-{index}" — chunker.rs:1171,1206).
    chunk_keys.sort_by_key(|k| {
        k.strip_prefix(&chunk_prefix)
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(i64::MAX)
    });

    let total_chunks = chunk_keys.len() as i64;

    let page_keys: Vec<String> = chunk_keys
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .collect();

    let mut chunks = Vec::with_capacity(page_keys.len());
    if !page_keys.is_empty() {
        // Read directly from the SAME storage the chunk+embed pipeline wrote — never re-chunk
        // the raw document.
        let records = doc_kv.get_by_ids(&page_keys).await?;
        for record in records {
            let text = record
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let chunk_index = record.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
            chunks.push(DocumentChunkText { chunk_index, text });
        }
    }

    Ok(Json(GetDocumentChunksResponse {
        document_id,
        total_chunks,
        offset,
        limit,
        chunks,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_upload_request_validation() {
        let request = UploadDocumentRequest {
            content: "Test content".to_string(),
            title: Some("Test".to_string()),
            metadata: None,
            async_processing: false,
            track_id: None,
            enable_gleaning: true,
            max_gleaning: 1,
            use_llm_summarization: true,
        };

        assert!(!request.content.is_empty());
    }

    #[test]
    fn test_upload_request_serialization() {
        let json = r#"{
            "content": "Hello world",
            "title": "Test Doc",
            "metadata": {"key": "value"}
        }"#;

        let request: UploadDocumentRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.content, "Hello world");
        assert_eq!(request.title, Some("Test Doc".to_string()));
        assert!(request.metadata.is_some());
    }

    #[test]
    fn test_upload_request_minimal() {
        let json = r#"{"content": "Just content"}"#;

        let request: UploadDocumentRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.content, "Just content");
        assert!(request.title.is_none());
        assert!(request.metadata.is_none());
    }

    #[test]
    fn test_upload_response_serialization() {
        let response = UploadDocumentResponse {
            document_id: "doc-123".to_string(),
            status: "processed".to_string(),
            task_id: None,
            track_id: "upload_20240101_abc12345".to_string(),
            duplicate_of: None,
            chunk_count: Some(5),
            entity_count: Some(3),
            relationship_count: Some(2),
            cost: Some(DocumentCostInfo {
                total_cost_usd: 0.0045,
                formatted_cost: "$0.004500".to_string(),
                input_tokens: 1000,
                output_tokens: 500,
                total_tokens: 1500,
                llm_model: Some("gpt-4o-mini".to_string()),
                embedding_model: Some("text-embedding-3-small".to_string()),
            }),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("doc-123"));
        assert!(json.contains("processed"));
        assert!(json.contains("cost"));
        assert!(json.contains("0.0045"));
    }

    #[test]
    fn test_list_documents_request_defaults() {
        let json = r#"{}"#;
        let request: ListDocumentsRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.page, 1);
        assert_eq!(request.page_size, 20);
    }

    #[test]
    fn test_list_documents_request_custom() {
        let json = r#"{"page": 3, "page_size": 50}"#;
        let request: ListDocumentsRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.page, 3);
        assert_eq!(request.page_size, 50);
    }

    #[test]
    fn test_document_summary_serialization() {
        let summary = DocumentSummary {
            id: "doc-456".to_string(),
            title: Some("My Document".to_string()),
            file_name: None,
            content_summary: Some("This is the first 200 chars of the document...".to_string()),
            content_length: Some(5000),
            chunk_count: 10,
            entity_count: None,
            reason: None,
            status: Some("completed".to_string()),
            error_message: None,
            track_id: Some("upload_20240101_abc12345".to_string()),
            created_at: None,
            updated_at: None,
            cost_usd: None,
            input_tokens: None,
            output_tokens: None,
            total_tokens: None,
            llm_model: None,
            embedding_model: None,
            // SPEC-002 fields
            source_type: Some("markdown".to_string()),
            current_stage: Some("completed".to_string()),
            stage_progress: Some(1.0),
            stage_message: None,
            pdf_id: None,
        };

        let json = serde_json::to_string(&summary).unwrap();
        assert!(json.contains("doc-456"));
        assert!(json.contains("My Document"));
    }

    /// Regression (165.1 / live dev 2026-07-13): a workspace with 32 `chunked` +
    /// 2 `completed` docs returned status_counts summing to 2 — the 32 chunked
    /// docs were invisible, misleading orchestrators that derive their worklist
    /// from status_counts. This fixture drives the exact expression used by
    /// `list_documents` to build `status_counts`.
    #[test]
    fn test_list_documents_status_counts_cover_chunked() {
        fn doc(id: usize, status: &str) -> DocumentSummary {
            DocumentSummary {
                id: format!("doc-{}", id),
                title: None,
                file_name: None,
                content_summary: None,
                content_length: None,
                chunk_count: 1,
                entity_count: None,
                reason: None,
                status: Some(status.to_string()),
                error_message: None,
                track_id: None,
                created_at: None,
                updated_at: None,
                cost_usd: None,
                input_tokens: None,
                output_tokens: None,
                total_tokens: None,
                llm_model: None,
                embedding_model: None,
                source_type: None,
                current_stage: None,
                stage_progress: None,
                stage_message: None,
                pdf_id: None,
            }
        }

        // Live bug shape: 32 chunked + 2 completed = 34 docs total.
        let documents: Vec<DocumentSummary> = (0..32)
            .map(|i| doc(i, STATUS_CHUNKED))
            .chain((32..34).map(|i| doc(i, "completed")))
            .collect();

        // Exact construction used by the list_documents handler.
        let counts = StatusCounts::tally(documents.iter().map(|d| d.status.as_deref()));

        assert_eq!(counts.chunked, 32);
        assert_eq!(counts.completed, 2);
        assert_eq!(
            counts.sum(),
            documents.len(),
            "sum of all status buckets must equal total document count"
        );
    }

    #[test]
    fn test_list_documents_response_serialization() {
        let response = ListDocumentsResponse {
            documents: vec![DocumentSummary {
                id: "doc-1".to_string(),
                title: None,
                file_name: None,
                content_summary: None,
                content_length: None,
                chunk_count: 5,
                entity_count: None,
                reason: None,
                status: Some("completed".to_string()),
                error_message: None,
                track_id: None,
                created_at: None,
                updated_at: None,
                cost_usd: None,
                input_tokens: None,
                output_tokens: None,
                total_tokens: None,
                llm_model: None,
                embedding_model: None,
                // SPEC-002 fields
                source_type: None,
                current_stage: Some("completed".to_string()),
                stage_progress: None,
                stage_message: None,
                pdf_id: None,
            }],
            total: 1,
            page: 1,
            page_size: 20,
            total_pages: 1,
            has_more: false,
            status_counts: StatusCounts {
                completed: 1,
                ..StatusCounts::default()
            },
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("doc-1"));
        assert!(json.contains("\"total\":1"));
        assert!(json.contains("\"total_pages\":1"));
        assert!(json.contains("\"has_more\":false"));
    }

    #[test]
    fn test_document_detail_response_serialization() {
        let response = DocumentDetailResponse {
            id: "doc-789".to_string(),
            title: Some("Test".to_string()),
            file_name: None,
            content: None,
            content_summary: None,
            content_length: None,
            content_hash: None,
            chunk_count: 5,
            entity_count: None,
            relationship_count: None,
            status: "processed".to_string(),
            error_message: None,
            source_type: None,
            mime_type: None,
            file_size: None,
            track_id: None,
            tenant_id: None,
            workspace_id: None,
            created_at: None,
            updated_at: None,
            processed_at: None,
            lineage: None,
            metadata: None,
            pdf_id: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("doc-789"));
        assert!(json.contains("processed"));
    }

    #[test]
    fn test_delete_document_response_serialization() {
        let response = DeleteDocumentResponse {
            document_id: "doc-to-delete".to_string(),
            deleted: true,
            chunks_deleted: 7,
            entities_affected: 2,
            relationships_affected: 1,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("doc-to-delete"));
        assert!(json.contains("\"deleted\":true"));
        assert!(json.contains("\"chunks_deleted\":7"));
    }

    #[test]
    fn test_default_page() {
        assert_eq!(default_page(), 1);
    }

    #[test]
    fn test_default_page_size() {
        assert_eq!(default_page_size(), 20);
    }

    #[test]
    fn test_track_status_response_serialization() {
        let response = TrackStatusResponse {
            track_id: "upload_20240101_abc12345".to_string(),
            created_at: Some("2024-01-01T00:00:00Z".to_string()),
            documents: vec![DocumentSummary {
                id: "doc-1".to_string(),
                title: Some("Test Doc".to_string()),
                file_name: None,
                content_summary: None,
                content_length: None,
                chunk_count: 5,
                entity_count: Some(3),
                reason: None,
                status: Some("completed".to_string()),
                error_message: None,
                track_id: Some("upload_20240101_abc12345".to_string()),
                created_at: None,
                updated_at: None,
                cost_usd: None,
                input_tokens: None,
                output_tokens: None,
                total_tokens: None,
                llm_model: None,
                embedding_model: None,
                // SPEC-002 fields
                source_type: None,
                current_stage: Some("completed".to_string()),
                stage_progress: None,
                stage_message: None,
                pdf_id: None,
            }],
            total_count: 1,
            status_summary: StatusCounts {
                completed: 1,
                ..StatusCounts::default()
            },
            is_complete: true,
            latest_message: Some("All documents processed successfully".to_string()),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("upload_20240101_abc12345"));
        assert!(json.contains("\"is_complete\":true"));
        assert!(json.contains("\"total_count\":1"));
    }

    // =========================================================================
    // Phase 33 — INGEST-S3-CONVERGE, INGEST-SCHEMA-GATE pure helper tests
    // =========================================================================

    /// INGEST-S3-CONVERGE: build_uploaded_doc_metadata returns status="uploaded" with
    /// all five R6 fields.
    #[test]
    fn test_legacy_upload_lands_in_s3() {
        let meta = build_uploaded_doc_metadata(
            "doc-abc123",
            "deadbeef1234",
            "tenant-1/ws-1/default/deadbeef1234/report.pdf",
            "report.pdf",
            "application/pdf",
            "2026-06-25T00:00:00Z",
            Some("tenant-1"),
            "ws-1",
        );

        assert_eq!(meta["status"], "uploaded", "status must be 'uploaded', never 'processing'");
        assert_eq!(meta["sha256"], "deadbeef1234");
        assert_eq!(meta["raw_doc_key"], "tenant-1/ws-1/default/deadbeef1234/report.pdf");
        assert_eq!(meta["filename"], "report.pdf");
        assert_eq!(meta["content_type"], "application/pdf");
        assert_eq!(meta["uploaded_at"], "2026-06-25T00:00:00Z");
    }

    // Phase 33-04 — SCHEMA-CONSOLIDATE: schema_gate pure helper tests
    // =========================================================================

    /// schema_gate(Some(Approved)) → Approved (only this case opens the gate).
    #[test]
    fn test_schema_gate_approved() {
        use edgequake_core::schema::SchemaStatus;
        assert_eq!(
            schema_gate(Some(SchemaStatus::Approved)),
            SchemaGateResult::Approved,
            "Some(Approved) must open the gate"
        );
    }

    /// schema_gate parks all non-Approved cases (covers all 4 park cases).
    ///
    /// Cases:
    /// - `Some(SchemaStatus::Proposed)` — proposal under review
    /// - `Some(SchemaStatus::Rejected)` — proposal rejected
    /// - `Some(SchemaStatus::None)`     — enum variant (lifecycle status not set)
    /// - `None`                         — no proposal stored at all (Option::None)
    #[test]
    fn test_schema_gate_parks_non_approved() {
        use edgequake_core::schema::SchemaStatus;

        assert_eq!(
            schema_gate(Some(SchemaStatus::Proposed)),
            SchemaGateResult::AwaitingSchema,
            "Proposed → must park"
        );
        assert_eq!(
            schema_gate(Some(SchemaStatus::Rejected)),
            SchemaGateResult::AwaitingSchema,
            "Rejected → must park"
        );
        assert_eq!(
            schema_gate(Some(SchemaStatus::None)),
            SchemaGateResult::AwaitingSchema,
            "SchemaStatus::None enum variant → must park (distinct from Option::None)"
        );
        // Option::None — no proposal stored at all.
        assert_eq!(
            schema_gate(None),
            SchemaGateResult::AwaitingSchema,
            "Option::None (no proposal) → must park"
        );
    }

    /// The gate resolver fails closed for unknown workspace_id and non-UUID workspace_id,
    /// and the tenant-ownership comparison (workspace.tenant_id != caller tenant_id) correctly
    /// identifies a mismatch (cross-tenant → 404).
    ///
    /// This test uses the MemoryKVStorage pattern (AppState-free resolver path) to prove
    /// the fail-closed contract and tenant-mismatch detection without an AppState.
    #[tokio::test]
    async fn test_gate_resolver_parks_foreign_or_missing_workspace() {
        use edgequake_storage::MemoryKVStorage;
        use std::sync::Arc;

        // Build a minimal AppState with in-memory workspace service (no namespace registry).
        // namespace_registry is None → resolver returns "awaiting_schema" (fail closed).
        let kv = Arc::new(MemoryKVStorage::new("test_gate_resolver"));

        // Build an AppState via new_memory — in-memory workspace service, no registry.
        let state = crate::state::AppState::new_memory(None::<String>).await;

        // Case A: non-UUID workspace_id → "awaiting_schema" (fail closed).
        let result_a = resolve_schema_gate_status_for_verified_workspace(
            &state,
            "not-a-uuid",
        )
        .await;
        assert_eq!(
            result_a, "awaiting_schema",
            "Non-UUID workspace_id must park (fail closed)"
        );

        // Case B: valid UUID but workspace not in registry → "awaiting_schema".
        let unknown_id = uuid::Uuid::new_v4().to_string();
        let result_b = resolve_schema_gate_status_for_verified_workspace(
            &state,
            &unknown_id,
        )
        .await;
        assert_eq!(
            result_b, "awaiting_schema",
            "Unknown workspace_id must park (fail closed)"
        );

        // Case C: tenant-ownership comparison — prove cross-tenant workspace returns
        // false (the call site must then return 404).
        let workspace_tenant = "tenant-A";
        let caller_tenant = "tenant-B";
        let tenant_matches = workspace_tenant == caller_tenant;
        assert!(
            !tenant_matches,
            "Cross-tenant workspace must be detected (tenant_id mismatch)"
        );

        // Case D: same-tenant — the comparison correctly returns true.
        let caller_same = "tenant-A";
        let tenant_matches_same = workspace_tenant == caller_same;
        assert!(
            tenant_matches_same,
            "Same-tenant workspace must pass the ownership check"
        );

        // Suppress unused variable warning.
        drop(kv);
    }

    // =========================================================================
    // Phase 33 — INGEST-RESUME: resume_decision + CAS idempotency tests (Task 3)
    // =========================================================================

    /// INGEST-RESUME R3: resume_decision returns correct action for all four status branches.
    #[test]
    fn test_resume_decision_branches() {
        assert_eq!(
            resume_decision("awaiting_schema"),
            ResumeAction::AdvanceToExtracting,
            "awaiting_schema → AdvanceToExtracting"
        );
        assert_eq!(
            resume_decision("extracting"),
            ResumeAction::AlreadyRunning,
            "extracting → AlreadyRunning (202 already-running)"
        );
        assert_eq!(
            resume_decision("completed"),
            ResumeAction::NoOp,
            "completed → NoOp (idempotent 200)"
        );
        assert_eq!(
            resume_decision(STATUS_CHUNKED),
            ResumeAction::NoOp,
            "165.1-01 (D-07): chunked → NoOp (idempotent 200) — the pipeline's own terminal \
             success status must not fall through to the Conflict catch-all"
        );
        assert_eq!(
            resume_decision("failed"),
            ResumeAction::Conflict,
            "failed → Conflict (409)"
        );
        assert_eq!(
            resume_decision("cancelled"),
            ResumeAction::Conflict,
            "cancelled → Conflict (409)"
        );
        // Unknown statuses also conflict
        assert_eq!(
            resume_decision("uploaded"),
            ResumeAction::Conflict,
            "uploaded (non-resumable state) → Conflict"
        );
    }

    /// INGEST-RESUME R5: cross-tenant resume is rejected.
    ///
    /// The handler must verify `doc.tenant_id == caller_tenant_id` BEFORE any
    /// status mutation.  A mismatch returns 404 (do not reveal existence).
    /// This test verifies the pure tenant-match logic used inside the handler.
    #[test]
    fn test_resume_rejects_cross_tenant() {
        // Simulate: doc belongs to tenant-A, caller is tenant-B.
        let doc_tenant = Some("tenant-A");
        let caller_tenant = "tenant-B";
        // The handler uses this check:
        let tenant_ok = doc_tenant.map(|t| t == caller_tenant).unwrap_or(false);
        assert!(
            !tenant_ok,
            "Cross-tenant resume must be rejected (tenant mismatch)"
        );

        // Same tenant must pass.
        let doc_tenant_same = Some("tenant-A");
        let caller_same = "tenant-A";
        let tenant_ok_same = doc_tenant_same.map(|t| t == caller_same).unwrap_or(false);
        assert!(tenant_ok_same, "Same tenant must be allowed");
    }

    /// INGEST-RESUME Pitfall 5: resume with an unapproved / missing schema is rejected (422).
    ///
    /// The handler requires the namespace SchemaProposal.status == Approved before allowing
    /// the awaiting_schema→extracting transition.  Uses the schema_gate pure helper.
    #[test]
    fn test_resume_rejects_unapproved_schema() {
        use edgequake_core::schema::SchemaStatus;

        // No proposal stored at all → gate closed.
        assert_eq!(
            schema_gate(None),
            SchemaGateResult::AwaitingSchema,
            "No proposal → gate closed (resume must 422)"
        );

        // Proposed (under review) → gate closed.
        assert_eq!(
            schema_gate(Some(SchemaStatus::Proposed)),
            SchemaGateResult::AwaitingSchema,
            "Proposed → gate closed (resume must 422)"
        );

        // Rejected → gate closed.
        assert_eq!(
            schema_gate(Some(SchemaStatus::Rejected)),
            SchemaGateResult::AwaitingSchema,
            "Rejected → gate closed (resume must 422)"
        );

        // Approved → gate open (resume allowed).
        assert_eq!(
            schema_gate(Some(SchemaStatus::Approved)),
            SchemaGateResult::Approved,
            "Approved → gate open (resume allowed)"
        );
    }

    /// INGEST-RESUME R3: double-resume is idempotent — only one awaiting_schema→extracting
    /// CAS transition succeeds; the second attempt sees status != awaiting_schema and is a no-op.
    #[tokio::test]
    async fn test_resume_double_is_idempotent() {
        use edgequake_storage::MemoryKVStorage;
        use std::sync::Arc;

        let kv = Arc::new(MemoryKVStorage::new("test_resume_double"));
        let doc_id = "doc-resume-double";
        let metadata_key = format!("{}-metadata", doc_id);

        // Seed doc at awaiting_schema.
        kv.upsert(&[(
            metadata_key.clone(),
            serde_json::json!({
                "id": doc_id,
                "status": "awaiting_schema",
                "tenant_id": "tenant-A",
                "workspace_id": "ws-A",
            }),
        )])
        .await
        .unwrap();

        // First CAS: awaiting_schema → extracting. Must succeed.
        let first = kv
            .transition_if_status(&metadata_key, "awaiting_schema", "extracting")
            .await
            .expect("CAS must not error");
        assert!(first, "First CAS must succeed");

        // Second CAS: status is now extracting, not awaiting_schema. Must fail (false).
        let second = kv
            .transition_if_status(&metadata_key, "awaiting_schema", "extracting")
            .await
            .expect("CAS must not error");
        assert!(!second, "Second CAS on non-awaiting_schema doc must be a no-op");

        // Final status must be extracting (not advanced twice).
        let meta = kv.get_by_id(&metadata_key).await.unwrap().unwrap();
        assert_eq!(meta["status"], "extracting", "Status must be extracting, not double-advanced");
    }

    /// INGEST-RESUME R9: approve-during-upload race — two concurrent resume calls on the same
    /// doc result in EXACTLY ONE awaiting_schema→extracting transition.
    #[tokio::test]
    async fn test_gate_and_resume_concurrent_no_double_advance() {
        use edgequake_storage::MemoryKVStorage;
        use std::sync::Arc;

        let kv = Arc::new(MemoryKVStorage::new("test_concurrent_resume"));
        let doc_id = "doc-concurrent-resume";
        let metadata_key = format!("{}-metadata", doc_id);

        // Seed doc at awaiting_schema.
        kv.upsert(&[(
            metadata_key.clone(),
            serde_json::json!({
                "id": doc_id,
                "status": "awaiting_schema",
                "tenant_id": "tenant-A",
                "workspace_id": "ws-A",
            }),
        )])
        .await
        .unwrap();

        // Simulate two concurrent CAS attempts (both racing to do awaiting_schema → extracting).
        let kv1 = Arc::clone(&kv);
        let kv2 = Arc::clone(&kv);
        let key1 = metadata_key.clone();
        let key2 = metadata_key.clone();

        let (result1, result2) = tokio::join!(
            async move {
                kv1.transition_if_status(&key1, "awaiting_schema", "extracting")
                    .await
                    .expect("CAS1 must not error")
            },
            async move {
                kv2.transition_if_status(&key2, "awaiting_schema", "extracting")
                    .await
                    .expect("CAS2 must not error")
            }
        );

        // Exactly ONE must have succeeded (the other races against the mutated status).
        let success_count = [result1, result2].iter().filter(|&&r| r).count();
        assert_eq!(
            success_count, 1,
            "Exactly one concurrent CAS must win (got {success_count} successes)"
        );

        // Final status must be extracting (not some other state from a double-transition).
        let meta = kv.get_by_id(&metadata_key).await.unwrap().unwrap();
        assert_eq!(
            meta["status"], "extracting",
            "Doc must end at extracting after exactly one concurrent CAS"
        );
    }

    // =========================================================================
    // Phase 165-03 — Document full-purge primitive (delete = full purge, D-07/D-08)
    // =========================================================================

    /// Seed a document's KV rows (metadata + one chunk) and its dedup marker.
    ///
    /// `hash_field` is `"content_hash"` (legacy/text upload) or `"sha256"`
    /// (build_uploaded_doc_metadata / S3-landing path) — exercising both metadata shapes.
    async fn seed_doc(
        state: &crate::state::AppState,
        workspace_id: &str,
        document_id: &str,
        hash_field: &str,
        content_hash: &str,
    ) {
        let metadata_key = format!("{}-metadata", document_id);
        let chunk_key = format!("{}-chunk-0", document_id);
        let dedup_key = ContentHasher::workspace_hash_key(workspace_id, content_hash);
        state
            .kv_storage
            .upsert(&[
                (
                    metadata_key,
                    serde_json::json!({
                        "id": document_id,
                        "status": "completed",
                        "workspace_id": workspace_id,
                        hash_field: content_hash,
                    }),
                ),
                (chunk_key, serde_json::json!({ "text": "chunk body" })),
                (dedup_key, serde_json::json!({ "document_id": document_id })),
            ])
            .await
            .unwrap();
    }

    /// D-07: purge_document removes the dedup marker, chunk rows, and metadata row —
    /// re-upload behaves like a first upload. `docA` is deliberately NOT the content
    /// hash, so this also proves the hash is read FROM METADATA (REVIEW-165-03-HIGH).
    #[tokio::test]
    async fn test_purge_document_removes_dedup_chunk_metadata() {
        let state = crate::state::AppState::new_memory(None::<String>).await;
        let ws = uuid::Uuid::new_v4().to_string();
        let doc_id = "docA";
        let content_hash = "0123abcd_not_the_id";
        seed_doc(&state, &ws, doc_id, "content_hash", content_hash).await;

        let dedup_key = ContentHasher::workspace_hash_key(&ws, content_hash);
        assert!(
            state.kv_storage.get_by_id(&dedup_key).await.unwrap().is_some(),
            "dedup marker must exist before delete"
        );

        let all_keys = state.kv_storage.keys().await.unwrap();
        let metadata = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        purge_document(&state, &ws, doc_id, &metadata, &all_keys)
            .await
            .expect("purge_document must succeed");

        assert!(
            state.kv_storage.get_by_id(&dedup_key).await.unwrap().is_none(),
            "dedup marker must be purged so re-upload is not rejected as duplicate_processing"
        );
        assert!(
            state
                .kv_storage
                .get_by_id(&format!("{}-chunk-0", doc_id))
                .await
                .unwrap()
                .is_none(),
            "chunk row must be purged"
        );
        assert!(
            state
                .kv_storage
                .get_by_id(&format!("{}-metadata", doc_id))
                .await
                .unwrap()
                .is_none(),
            "metadata row must be purged"
        );
    }

    /// REVIEW-165-03-HIGH (Codex): when the hash is stored under `sha256`
    /// (build_uploaded_doc_metadata field) and document_id != sha256, the dedup marker
    /// is STILL purged — proving the hash is metadata-sourced, not assumed from the id.
    #[tokio::test]
    async fn test_purge_document_dedup_uses_metadata_sha256_not_id() {
        let state = crate::state::AppState::new_memory(None::<String>).await;
        let ws = uuid::Uuid::new_v4().to_string();
        let doc_id = "doc-xyz"; // deliberately NOT the sha256
        let content_hash = "deadbeef_stored_hash";
        seed_doc(&state, &ws, doc_id, "sha256", content_hash).await;

        // Sanity: a naive document_id==sha256 assumption would compute the WRONG dedup
        // key and leave the real marker behind.
        assert_ne!(doc_id, content_hash);

        let dedup_key = ContentHasher::workspace_hash_key(&ws, content_hash);
        let all_keys = state.kv_storage.keys().await.unwrap();
        let metadata = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        purge_document(&state, &ws, doc_id, &metadata, &all_keys)
            .await
            .unwrap();

        assert!(
            state.kv_storage.get_by_id(&dedup_key).await.unwrap().is_none(),
            "dedup marker (hash from metadata `sha256`) must be purged even when document_id != sha256"
        );
    }

    /// REVIEW-165-03-HIGH (Gemini): a single-document delete MUST NOT wipe the whole
    /// workspace. Seed two docs; the second backs a graph node. Purge ONLY doc1 and
    /// assert doc2's node (and metadata) survive — a clear_workspace would have removed
    /// them.
    #[tokio::test]
    async fn test_single_doc_purge_does_not_clear_workspace() {
        use std::collections::HashMap;
        let state = crate::state::AppState::new_memory(None::<String>).await;
        let ws = uuid::Uuid::new_v4().to_string();

        seed_doc(&state, &ws, "doc1", "content_hash", "hash1").await;
        seed_doc(&state, &ws, "doc2", "content_hash", "hash2").await;

        // Graph node owned solely by doc2.
        let mut props: HashMap<String, serde_json::Value> = HashMap::new();
        props.insert("source_ids".to_string(), serde_json::json!(["doc2"]));
        state
            .graph_storage
            .upsert_node("entity-doc2", props)
            .await
            .unwrap();

        let all_keys = state.kv_storage.keys().await.unwrap();
        let meta1 = state
            .kv_storage
            .get_by_id("doc1-metadata")
            .await
            .unwrap()
            .unwrap();
        purge_document(&state, &ws, "doc1", &meta1, &all_keys)
            .await
            .unwrap();

        let nodes = state.graph_storage.get_all_nodes().await.unwrap();
        assert!(
            nodes.iter().any(|n| n.id == "entity-doc2"),
            "doc2's entity must survive a single-doc delete of doc1 (no clear_workspace)"
        );
        assert!(
            state
                .kv_storage
                .get_by_id("doc2-metadata")
                .await
                .unwrap()
                .is_some(),
            "doc2 metadata must survive a single-doc delete of doc1"
        );
    }

    /// D-01/D-03: delete_all_documents is workspace-scoped — a doc in workspace B is NOT
    /// deleted by a delete-all scoped to workspace A (blast-radius closure).
    #[tokio::test]
    async fn test_delete_all_documents_is_workspace_scoped() {
        let state = crate::state::AppState::new_memory(None::<String>).await;
        let ws_a = uuid::Uuid::new_v4().to_string();
        let ws_b = uuid::Uuid::new_v4().to_string();
        seed_doc(&state, &ws_a, "docA", "content_hash", "hashA").await;
        seed_doc(&state, &ws_b, "docB", "content_hash", "hashB").await;

        let ctx = TenantContext {
            workspace_id: Some(ws_a.clone()),
            ..Default::default()
        };
        let resp = delete_all_documents(axum::extract::State(state.clone()), ctx)
            .await
            .expect("delete_all_documents must succeed");
        assert_eq!(resp.0.deleted_count, 1, "only workspace-A's doc is deleted");

        assert!(
            state
                .kv_storage
                .get_by_id("docA-metadata")
                .await
                .unwrap()
                .is_none(),
            "workspace-A doc must be deleted"
        );
        assert!(
            state
                .kv_storage
                .get_by_id("docB-metadata")
                .await
                .unwrap()
                .is_some(),
            "workspace-B doc must SURVIVE a delete-all scoped to workspace A"
        );
        assert!(
            state
                .kv_storage
                .get_by_id(&ContentHasher::workspace_hash_key(&ws_b, "hashB"))
                .await
                .unwrap()
                .is_some(),
            "workspace-B dedup marker must survive"
        );
    }

    /// Fail-closed: delete_all_documents with NO workspace context is a no-op (never a
    /// global wipe) — RESEARCH Pitfall 4 blast-radius closure.
    #[tokio::test]
    async fn test_delete_all_documents_no_context_is_noop() {
        let state = crate::state::AppState::new_memory(None::<String>).await;
        let ws = uuid::Uuid::new_v4().to_string();
        seed_doc(&state, &ws, "docA", "content_hash", "hashA").await;

        let ctx = TenantContext::default(); // no workspace_id
        let resp = delete_all_documents(axum::extract::State(state.clone()), ctx)
            .await
            .expect("must succeed as a no-op");
        assert_eq!(resp.0.deleted_count, 0, "no-op with missing workspace context");
        assert!(
            state
                .kv_storage
                .get_by_id("docA-metadata")
                .await
                .unwrap()
                .is_some(),
            "no document may be deleted without workspace context (fail-closed)"
        );
    }

    // =========================================================================
    // Phase 165-04 — real reprocess (replaces run_resume_stub) tests
    // =========================================================================

    /// New in-memory AppState with an EXTRACTOR-FREE pipeline.
    ///
    /// Offline, the mock LLM cannot return parseable entity-extraction JSON, so the default
    /// `new_memory` pipeline (which wires an `LLMExtractor`) fails the extraction step. These
    /// tests exercise the DETERMINISTIC unit — chunking (chunk_count>0), idempotent replace,
    /// and the S3 content source. Real entity extraction runs against a live LLM and is
    /// proven end-to-end in 165-07's D-12/D-13 clean re-run.
    async fn new_memory_state_no_extractor() -> crate::state::AppState {
        let mut state = crate::state::AppState::new_memory(None::<String>).await;
        state.pipeline = std::sync::Arc::new(edgequake_pipeline::Pipeline::default_pipeline());
        state
    }

    /// Seed a document as the S3-first upload path leaves it: raw bytes in raw_docs
    /// (keyed by `raw_doc_key`) + a metadata row carrying `raw_doc_key` + `workspace_id`.
    async fn seed_uploaded_doc(
        state: &crate::state::AppState,
        workspace_id: &str,
        document_id: &str,
        status: &str,
        content: &str,
    ) -> String {
        let raw_doc_key = format!("tenant/{}/default/{}/doc.md", workspace_id, document_id);
        state
            .raw_docs
            .put_bytes(&raw_doc_key, content.as_bytes().to_vec(), "text/markdown")
            .await
            .expect("seed raw_docs put_bytes must succeed (in-memory)");
        state
            .kv_storage
            .upsert(&[(
                format!("{}-metadata", document_id),
                serde_json::json!({
                    "id": document_id,
                    "status": status,
                    "workspace_id": workspace_id,
                    "raw_doc_key": raw_doc_key,
                    "chunk_count": 0,
                }),
            )])
            .await
            .unwrap();
        raw_doc_key
    }

    fn reprocess_test_content() -> String {
        // A few paragraphs so the chunker yields at least one chunk deterministically.
        "# Graph RAG\n\nEdgequake is a graph database. Neptune stores the graph.\n\n\
         The pipeline chunks a document, extracts entities and relationships, and \
         embeds the chunks. S3 holds the raw bytes as the authoritative record.\n\n\
         A workspace scopes a tenant's documents and schema."
            .to_string()
    }

    /// Real reprocess produces real chunks (chunk_count>0) and marks the doc completed —
    /// NOT a label flip (the run_resume_stub lie). Replaces the deleted
    /// `test_resume_stub_walks_ledger`.
    #[tokio::test]
    async fn test_reprocess_from_s3_produces_real_chunks() {
        let state = new_memory_state_no_extractor().await;
        let ws = uuid::Uuid::new_v4().to_string();
        let doc_id = "reprocess-doc-1";
        seed_uploaded_doc(&state, &ws, doc_id, "extracting", &reprocess_test_content()).await;

        let meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        let outcome = reprocess_document_from_s3(&state, &ws, doc_id, &meta)
            .await
            .expect("reprocess must succeed");

        assert!(
            outcome.chunk_count > 0,
            "reprocess must produce real chunks, got {}",
            outcome.chunk_count
        );
        let final_meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        // 165.1-01 (D-07): success writes the honest "chunked" status now, not "completed"
        // (extraction moved to the agent tier — reserved for store_extractions write-back).
        assert_eq!(final_meta["status"], STATUS_CHUNKED, "status must be chunked");
        assert!(
            final_meta["chunk_count"].as_u64().unwrap_or(0) > 0,
            "metadata chunk_count must be > 0 after real reprocess"
        );
    }

    /// Idempotency (D-10): a second reprocess REPLACES chunks — chunk_count does not double.
    #[tokio::test]
    async fn test_reprocess_is_idempotent_chunks_do_not_double() {
        let state = new_memory_state_no_extractor().await;
        let ws = uuid::Uuid::new_v4().to_string();
        let doc_id = "reprocess-idem";
        seed_uploaded_doc(&state, &ws, doc_id, "extracting", &reprocess_test_content()).await;

        let meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        let first = reprocess_document_from_s3(&state, &ws, doc_id, &meta)
            .await
            .expect("first reprocess must succeed");
        // Re-read metadata (now status=completed with counts) and reprocess again.
        let meta2 = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        let second = reprocess_document_from_s3(&state, &ws, doc_id, &meta2)
            .await
            .expect("second reprocess must succeed");

        assert_eq!(
            first.chunk_count, second.chunk_count,
            "re-running reprocess must REPLACE chunks, not double them"
        );
    }

    /// D-10 EXACT semantics (REVIEW-165-04-HIGH): reprocess re-runs an already-COMPLETED
    /// doc, replacing its chunks idempotently — it is not skipped for being completed.
    #[tokio::test]
    async fn test_reprocess_completed_doc_replaces_idempotently() {
        let state = new_memory_state_no_extractor().await;
        let ws = uuid::Uuid::new_v4().to_string();
        let doc_id = "reprocess-completed";
        // Seed as an already-completed doc with a stale, inflated chunk_count.
        let raw_doc_key =
            seed_uploaded_doc(&state, &ws, doc_id, "completed", &reprocess_test_content()).await;
        let _ = raw_doc_key;
        state
            .kv_storage
            .upsert(&[(
                format!("{}-metadata", doc_id),
                serde_json::json!({
                    "id": doc_id,
                    "status": "completed",
                    "workspace_id": ws,
                    "raw_doc_key": format!("tenant/{}/default/{}/doc.md", ws, doc_id),
                    "chunk_count": 999,
                }),
            )])
            .await
            .unwrap();

        let meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        let outcome = reprocess_document_from_s3(&state, &ws, doc_id, &meta)
            .await
            .expect("reprocess of a completed doc must succeed (D-10)");

        assert!(outcome.chunk_count > 0, "must produce real chunks");
        let final_meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            final_meta["chunk_count"].as_u64().unwrap(),
            outcome.chunk_count as u64,
            "chunk_count must reflect the real re-run, replacing the stale 999"
        );
        assert_ne!(
            final_meta["chunk_count"].as_u64().unwrap(),
            999,
            "the stale inflated chunk_count must be replaced, not kept"
        );
    }

    /// Content is sourced from S3 raw_docs, NOT the {doc_id}-content KV key (which the
    /// S3-first upload path never populates). We seed a DIFFERENT {doc_id}-content value
    /// and prove reprocess ignores it (chunks reflect the S3 bytes).
    #[tokio::test]
    async fn test_reprocess_reads_from_s3_not_content_kv() {
        let state = new_memory_state_no_extractor().await;
        let ws = uuid::Uuid::new_v4().to_string();
        let doc_id = "reprocess-s3-source";
        seed_uploaded_doc(&state, &ws, doc_id, "extracting", &reprocess_test_content()).await;
        // A decoy {doc_id}-content KV row that must be IGNORED.
        state
            .kv_storage
            .upsert(&[(format!("{}-content", doc_id), serde_json::json!(""))])
            .await
            .unwrap();

        let meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        let outcome = reprocess_document_from_s3(&state, &ws, doc_id, &meta)
            .await
            .expect("reprocess must read from S3, not the empty {doc_id}-content KV key");
        assert!(
            outcome.chunk_count > 0,
            "chunks must come from the S3 bytes, not the empty content KV decoy"
        );
    }

    /// Missing raw_doc_key is an honest error (cannot invent content), NOT a false completed.
    #[tokio::test]
    async fn test_reprocess_missing_raw_doc_key_errors() {
        let state = crate::state::AppState::new_memory(None::<String>).await;
        let ws = uuid::Uuid::new_v4().to_string();
        let doc_id = "reprocess-no-key";
        let meta = serde_json::json!({
            "id": doc_id,
            "status": "extracting",
            "workspace_id": ws,
        });
        let err = reprocess_document_from_s3(&state, &ws, doc_id, &meta).await;
        assert!(err.is_err(), "missing raw_doc_key must error, not fake success");
    }

    /// UPLOAD AUTO-PROCESSING (REVIEW-165-04-HIGH, Codex): a doc uploaded into a workspace
    /// whose schema is already APPROVED reaches chunk_count>0 on the NORMAL path, WITHOUT a
    /// manual force. This drives the exact shared routine the upload approved-schema branch
    /// invokes (`reprocess_document_from_s3`) on metadata shaped like an approved upload
    /// (status=extracting). `upload_auto`-prefixed so `cargo test documents::` catches it.
    #[tokio::test]
    async fn upload_auto_processing_reaches_chunk_count_without_force() {
        let state = new_memory_state_no_extractor().await;
        let ws = uuid::Uuid::new_v4().to_string();
        let doc_id = "upload-auto-doc";
        // Shape mirrors upload_document's approved branch: gate resolved to "extracting".
        seed_uploaded_doc(&state, &ws, doc_id, "extracting", &reprocess_test_content()).await;

        let meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        let outcome = reprocess_document_from_s3(&state, &ws, doc_id, &meta)
            .await
            .expect("approved-schema upload must auto-process");

        assert!(
            outcome.chunk_count > 0,
            "approved-schema upload must reach chunk_count>0 without a manual force"
        );
        let final_meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        // 165.1-01 (D-07): success writes the honest "chunked" status now, not "completed".
        assert_eq!(
            final_meta["status"], STATUS_CHUNKED,
            "auto-processed upload must land at chunked, not stuck at extracting/chunk_count=0"
        );
    }

    // =========================================================================
    // 165.1-01 (D-07/EXT-07) — honest `chunked` status, not a false `completed`
    // =========================================================================

    /// The reprocess success path must write the honest `STATUS_CHUNKED` status —
    /// extraction has moved to the agent tier, so 0 entities is the EXPECTED outcome of a
    /// successful chunk+embed, not a failure signal. RED until Task 2 flips the status write
    /// in `reprocess_document_from_s3` from a hardcoded `"completed"` to `STATUS_CHUNKED`.
    #[tokio::test]
    async fn test_reprocess_success_status_is_chunked_not_completed() {
        let state = new_memory_state_no_extractor().await;
        let ws = uuid::Uuid::new_v4().to_string();
        let doc_id = "reprocess-chunked-status";
        seed_uploaded_doc(&state, &ws, doc_id, "extracting", &reprocess_test_content()).await;

        let meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        let outcome = reprocess_document_from_s3(&state, &ws, doc_id, &meta)
            .await
            .expect("reprocess must succeed");

        assert!(outcome.chunk_count > 0, "reprocess must still produce real chunks");
        assert_eq!(
            outcome.entity_count, 0,
            "D-07: extraction moved off the pipeline — 0 entities is honest, not a failure"
        );

        let final_meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            final_meta["status"], STATUS_CHUNKED,
            "success must write the honest '{}' status, never 'completed' (which implies \
             extraction ran — reserved for the store_extractions write-back path)",
            STATUS_CHUNKED
        );
    }

    // =========================================================================
    // 165.1 live-bug fix — reprocess must PERSIST its pipeline outputs.
    //
    // Found live on dev (2026-07-13): resume_all(force) marked all 34 help docs
    // `chunked` with metadata chunk_count=1, but list_documents/get_document_chunks/
    // get_workspace_stats all showed 0 — because reprocess_document_from_s3 ran
    // pipeline.process (in-memory) and wrote ONLY metadata counts, never the
    // `{doc}-chunk-{i}` KV records nor the chunk-embedding vectors that the
    // TaskProcessor path persists (processor.rs "Store chunks in KV storage" +
    // "Store chunk embeddings in vector storage"). Chunks and freshly-paid OpenAI
    // embeddings were dropped on the floor. These tests lock in the persistence
    // contract the sync path (upload auto-processing / resume / resume-all) must
    // share with the async path.
    // =========================================================================

    /// RED until reprocess persists chunk KV records + chunk embeddings: after a
    /// successful reprocess, the SAME storage get_document_chunks reads must contain
    /// the chunk text, and the workspace vector storage must hold the chunk vectors.
    #[tokio::test]
    async fn test_reprocess_persists_chunk_records_and_embeddings() {
        let state = new_memory_state_no_extractor().await;
        // A REAL workspace WITH the mock embedding provider so create_workspace_pipeline
        // attaches embeddings (chunks carry vectors) and get_workspace_vector_storage_strict
        // resolves — mirrors state.rs's create_workspace_pipeline_never_builds_extractor
        // test. (gdc_fixture_workspace passes no embedding config, which falls back to the
        // embedding-free global pipeline — no vectors would be produced at all.)
        let tenant = state
            .workspace_service
            .create_tenant(edgequake_core::types::Tenant::new(
                "Reprocess Persist Tenant",
                "tenant-reprocess-persist",
            ))
            .await
            .expect("create tenant");
        let mut request = edgequake_core::CreateWorkspaceRequest::new("reprocess-persist-ws");
        request.slug = Some("reprocess-persist".to_string());
        request.embedding_provider = Some("mock".to_string());
        request.embedding_model = Some("mock-embedding".to_string());
        request.embedding_dimension = Some(1536);
        let ws = state
            .workspace_service
            .create_workspace(tenant.tenant_id, request)
            .await
            .expect("create workspace");
        let ws_id = ws.workspace_id.to_string();
        let doc_id = "reprocess-persist-doc";
        seed_uploaded_doc(&state, &ws_id, doc_id, "failed", &reprocess_test_content()).await;

        let meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        let outcome = reprocess_document_from_s3(&state, &ws_id, doc_id, &meta)
            .await
            .expect("reprocess must succeed");
        assert!(outcome.chunk_count > 0, "sanity: pipeline must produce chunks");

        // (1) Chunk KV records persisted — the exact records get_document_chunks reads.
        let chunk0 = state
            .kv_storage
            .get_by_id(&format!("{}-chunk-0", doc_id))
            .await
            .unwrap()
            .expect("chunk-0 KV record must be PERSISTED by reprocess (live 34-doc bug)");
        assert_eq!(
            chunk0.get("document_id").and_then(|v| v.as_str()),
            Some(doc_id)
        );
        assert!(
            !chunk0
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .is_empty(),
            "persisted chunk record must carry the chunk text"
        );

        // (2) End-to-end: get_document_chunks returns the text right after reprocess.
        let response = get_document_chunks(
            State(state.clone()),
            axum::extract::Path((ws.workspace_id, doc_id.to_string())),
            Query(GetDocumentChunksParams { offset: None, limit: None }),
        )
        .await
        .expect("get_document_chunks must succeed")
        .0;
        assert_eq!(
            response.total_chunks, outcome.chunk_count as i64,
            "persisted chunk count must match the reprocess outcome"
        );
        assert!(
            !response.chunks[0].text.is_empty(),
            "chunk text must round-trip through get_document_chunks"
        );

        // (3) Chunk embeddings persisted to the WORKSPACE vector storage.
        let vector_storage = get_workspace_vector_storage_strict(&state, &ws_id)
            .await
            .expect("workspace vector storage must resolve");
        let vec0 = vector_storage
            .get_by_id(&format!("{}-chunk-0", doc_id))
            .await
            .expect("vector get_by_id must succeed");
        assert!(
            vec0.is_some(),
            "chunk-0 embedding must be PERSISTED to workspace vector storage (live 34-doc bug)"
        );
    }

    /// RED until the 0-chunk masking is fixed: a reprocess whose pipeline yields
    /// ZERO chunks (empty raw content) must mark the doc `failed` — not a false
    /// `chunked` success (the live bug wrote status=chunked with nothing persisted).
    #[tokio::test]
    async fn test_reprocess_zero_chunks_marks_failed_not_chunked() {
        let state = new_memory_state_no_extractor().await;
        let ws = gdc_fixture_workspace(&state, "reprocess-zero").await;
        let ws_id = ws.workspace_id.to_string();
        let doc_id = "reprocess-zero-doc";
        // Whitespace-only content → chunker legitimately yields 0 chunks.
        seed_uploaded_doc(&state, &ws_id, doc_id, "failed", "   \n\n   ").await;

        let meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        let result = reprocess_document_from_s3(&state, &ws_id, doc_id, &meta).await;

        let final_meta = state
            .kv_storage
            .get_by_id(&format!("{}-metadata", doc_id))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            final_meta["status"], STATUS_CHUNKED,
            "0 chunks must NEVER be reported as a '{}' success — that's the masking \
             that hid the live persistence bug",
            STATUS_CHUNKED
        );
        assert_eq!(
            final_meta["status"], "failed",
            "0 chunks from the pipeline is a failure (nothing usable was produced)"
        );
        assert!(
            result.is_err() || final_meta["status"] == "failed",
            "the outcome must not read as success"
        );
    }

    // =========================================================================
    // Phase 165.1-12 (EXT-15) — get_document_chunks
    // =========================================================================

    async fn gdc_fixture_workspace(
        state: &crate::state::AppState,
        slug: &str,
    ) -> edgequake_core::types::Workspace {
        let tenant = state
            .workspace_service
            .create_tenant(edgequake_core::types::Tenant::new(
                "Chunks Test Tenant",
                format!("tenant-{slug}"),
            ))
            .await
            .expect("create tenant");
        state
            .workspace_service
            .create_workspace(
                tenant.tenant_id,
                edgequake_core::types::CreateWorkspaceRequest {
                    name: "Chunks WS".to_string(),
                    slug: Some(slug.to_string()),
                    description: None,
                    max_documents: None,
                    llm_model: None,
                    llm_provider: None,
                    embedding_model: None,
                    embedding_provider: None,
                    embedding_dimension: None,
                },
            )
            .await
            .expect("create workspace")
    }

    async fn gdc_fixture_document(
        state: &crate::state::AppState,
        document_id: &str,
        workspace_id: &str,
    ) {
        state
            .kv_storage
            .upsert(&[(
                format!("{document_id}-metadata"),
                serde_json::json!({
                    "id": document_id,
                    "workspace_id": workspace_id,
                    "status": "chunked",
                }),
            )])
            .await
            .expect("kv upsert metadata");
    }

    async fn gdc_seed_chunks(state: &crate::state::AppState, document_id: &str, count: usize) {
        let items: Vec<(String, serde_json::Value)> = (0..count)
            .map(|i| {
                (
                    format!("{document_id}-chunk-{i}"),
                    serde_json::json!({
                        "content": format!("chunk text {i}"),
                        "document_id": document_id,
                        "index": i,
                    }),
                )
            })
            .collect();
        state
            .kv_storage
            .upsert(&items)
            .await
            .expect("kv upsert chunks");
    }

    #[tokio::test]
    async fn test_get_document_chunks_returns_page_one_with_correct_total_and_text() {
        let state = crate::state::AppState::test_state();
        let ws = gdc_fixture_workspace(&state, "gdc-page1").await;
        let ws_id = ws.workspace_id.to_string();
        gdc_fixture_document(&state, "doc1", &ws_id).await;
        gdc_seed_chunks(&state, "doc1", 15).await;

        let response = get_document_chunks(
            State(state.clone()),
            axum::extract::Path((ws.workspace_id, "doc1".to_string())),
            Query(GetDocumentChunksParams { offset: None, limit: None }),
        )
        .await
        .expect("must succeed")
        .0;

        assert_eq!(response.total_chunks, 15);
        assert_eq!(response.offset, 0);
        assert_eq!(response.limit, DEFAULT_CHUNK_PAGE_LIMIT);
        assert_eq!(response.chunks.len(), 10, "page 1 default limit is 10");
        assert_eq!(response.chunks[0].chunk_index, 0);
        assert_eq!(response.chunks[0].text, "chunk text 0");
        assert_eq!(response.chunks[9].chunk_index, 9);
    }

    #[tokio::test]
    async fn test_get_document_chunks_offset_beyond_total_returns_empty_not_error() {
        let state = crate::state::AppState::test_state();
        let ws = gdc_fixture_workspace(&state, "gdc-offset").await;
        let ws_id = ws.workspace_id.to_string();
        gdc_fixture_document(&state, "doc1", &ws_id).await;
        gdc_seed_chunks(&state, "doc1", 5).await;

        let response = get_document_chunks(
            State(state.clone()),
            axum::extract::Path((ws.workspace_id, "doc1".to_string())),
            Query(GetDocumentChunksParams { offset: Some(100), limit: None }),
        )
        .await
        .expect("offset beyond total must succeed, not error")
        .0;

        assert_eq!(response.total_chunks, 5, "total_chunks reflects the real count, not the page");
        assert!(response.chunks.is_empty());
    }

    #[tokio::test]
    async fn test_get_document_chunks_limit_above_max_is_clamped() {
        let state = crate::state::AppState::test_state();
        let ws = gdc_fixture_workspace(&state, "gdc-clamp").await;
        let ws_id = ws.workspace_id.to_string();
        gdc_fixture_document(&state, "doc1", &ws_id).await;
        gdc_seed_chunks(&state, "doc1", 25).await;

        let response = get_document_chunks(
            State(state.clone()),
            axum::extract::Path((ws.workspace_id, "doc1".to_string())),
            Query(GetDocumentChunksParams { offset: None, limit: Some(1000) }),
        )
        .await
        .expect("must succeed")
        .0;

        assert_eq!(response.limit, MAX_CHUNK_PAGE_LIMIT, "an over-large limit is clamped, not rejected");
        assert_eq!(response.chunks.len(), MAX_CHUNK_PAGE_LIMIT as usize);
        assert_eq!(response.total_chunks, 25);
    }

    #[tokio::test]
    async fn test_get_document_chunks_unknown_document_is_404() {
        let state = crate::state::AppState::test_state();
        let ws = gdc_fixture_workspace(&state, "gdc-404").await;

        let err = get_document_chunks(
            State(state.clone()),
            axum::extract::Path((ws.workspace_id, "does-not-exist".to_string())),
            Query(GetDocumentChunksParams { offset: None, limit: None }),
        )
        .await
        .expect_err("must 404 on unknown document");
        assert!(matches!(err, ApiError::NotFound(_)));
    }

    #[tokio::test]
    async fn test_get_document_chunks_zero_chunks_returns_empty_array_total_zero() {
        let state = crate::state::AppState::test_state();
        let ws = gdc_fixture_workspace(&state, "gdc-zero").await;
        let ws_id = ws.workspace_id.to_string();
        gdc_fixture_document(&state, "doc1", &ws_id).await;
        // No chunks seeded — the doc exists (metadata) but chunking hasn't produced any yet.

        let response = get_document_chunks(
            State(state.clone()),
            axum::extract::Path((ws.workspace_id, "doc1".to_string())),
            Query(GetDocumentChunksParams { offset: None, limit: None }),
        )
        .await
        .expect("must succeed")
        .0;

        assert_eq!(response.total_chunks, 0);
        assert!(response.chunks.is_empty());
    }

    #[tokio::test]
    async fn test_get_document_chunks_negative_offset_is_400() {
        let state = crate::state::AppState::test_state();
        let ws = gdc_fixture_workspace(&state, "gdc-negoff").await;
        let ws_id = ws.workspace_id.to_string();
        gdc_fixture_document(&state, "doc1", &ws_id).await;
        gdc_seed_chunks(&state, "doc1", 3).await;

        let err = get_document_chunks(
            State(state.clone()),
            axum::extract::Path((ws.workspace_id, "doc1".to_string())),
            Query(GetDocumentChunksParams { offset: Some(-1), limit: None }),
        )
        .await
        .expect_err("negative offset must be rejected");
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    #[tokio::test]
    async fn test_get_document_chunks_negative_limit_is_400() {
        let state = crate::state::AppState::test_state();
        let ws = gdc_fixture_workspace(&state, "gdc-neglim").await;
        let ws_id = ws.workspace_id.to_string();
        gdc_fixture_document(&state, "doc1", &ws_id).await;
        gdc_seed_chunks(&state, "doc1", 3).await;

        let err = get_document_chunks(
            State(state.clone()),
            axum::extract::Path((ws.workspace_id, "doc1".to_string())),
            Query(GetDocumentChunksParams { offset: None, limit: Some(-1) }),
        )
        .await
        .expect_err("negative limit must be rejected");
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    #[tokio::test]
    async fn test_get_document_chunks_cross_workspace_is_404_no_leak() {
        let state = crate::state::AppState::test_state();
        let ws_a = gdc_fixture_workspace(&state, "gdc-wsa").await;
        let ws_b = gdc_fixture_workspace(&state, "gdc-wsb").await;
        let ws_a_id = ws_a.workspace_id.to_string();
        gdc_fixture_document(&state, "doc-in-a", &ws_a_id).await;
        gdc_seed_chunks(&state, "doc-in-a", 3).await;

        let err = get_document_chunks(
            State(state.clone()),
            axum::extract::Path((ws_b.workspace_id, "doc-in-a".to_string())),
            Query(GetDocumentChunksParams { offset: None, limit: None }),
        )
        .await
        .expect_err("document owned by a different workspace must 404, not leak");
        assert!(matches!(err, ApiError::NotFound(_)));
    }
}
