//! Store-extractions write-back endpoint (Phase 165.1-04, D-06).
//!
//! Accepts the FULL-DOCUMENT aggregated entities/relationships for a doc+namespace in ONE
//! call and persists them to graph + vectors idempotently — a replayed identical call is a
//! safe overwrite, never an accumulation. On success (and ONLY on success) the document's
//! status transitions to `"completed"` — the terminal status reserved by 165.1-01's
//! `STATUS_CHUNKED` split for exactly this write-back (a partial per-chunk call cannot mark a
//! document complete, because the contract is per-DOCUMENT, not per-chunk).
//!
//! # ID scoping (REVIEWS.md Codex HIGH #8)
//!
//! `AppState.graph_storage`/`AppState.vector_storage` are constructed ONCE at cold start as a
//! single shared handle with a namespace fixed to `"default"` (confirmed this session —
//! `state.rs::new_memory`/`new_postgres`: `MemoryGraphStorage::new("default")`,
//! `PostgresAGEGraphStorage::new(pg_config)` with no per-request namespace switch). Storage is
//! therefore SHARED, not namespace-scoped, so stable ids are scoped explicitly here:
//!
//! - `node_id`   = `"{workspace_id}:{namespace}:{NORMALIZED_NAME}"`
//! - `vector_id` = `"entity:{workspace_id}:{namespace}:{NORMALIZED_NAME}"`
//!
//! This prevents a same-named entity in two different namespaces from colliding onto one
//! node (see `test_store_extractions_scopes_ids_by_namespace_no_cross_namespace_collision`).
//!
//! # Relation identity (latest-write-wins per pair)
//!
//! `GraphStorage::upsert_edge(source, target, properties)` keys ONLY on `(source, target)` —
//! confirmed no `type` parameter (`edgequake-storage/src/traits/graph.rs:324`). Two different
//! relation types extracted between the SAME entity pair therefore collapse to ONE edge, and
//! the LATEST `store_extractions` call wins. This is acceptable v1 extraction behavior (not a
//! bug) and is explicitly tested (`test_relation_latest_wins_per_pair`).
//!
//! # Embedder source (REVIEWS.md Codex HIGH #9)
//!
//! The embedding provider is built from the WORKSPACE's validated embedding config
//! (`ProviderFactory::create_safe_embedding_provider(&ws.embedding_provider,
//! &ws.embedding_model, ws.embedding_dimension)`) — NEVER `state.embedding_provider` (a single
//! global `Arc` on `AppState`, `state.rs:243`, not workspace-aligned).
//!
//! # Batch embedding (REVIEWS.md Gemini HIGH)
//!
//! All entity texts (`"{name}: {description}"`) are embedded in ONE
//! `embedding_provider.embed(&texts)` call — never one call per entity (50-100 sequential
//! calls would risk rate limits + Lambda timeout).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::Json;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::info;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::error::{ApiError, ApiResult};
use crate::handlers::documents::get_workspace_vector_storage_strict;
use crate::state::AppState;
use edgequake_core::types::Workspace;
use edgequake_llm::traits::EmbeddingProvider;
use edgequake_llm::ProviderFactory;

// ============================================================================
// Bounds (T-165.1-04-01 — bound accepted entity/relation counts + string lengths)
// ============================================================================

const MAX_ENTITIES: usize = 500;
const MAX_RELATIONS: usize = 1000;
const MAX_NAME_LEN: usize = 256;
const MAX_TYPE_LEN: usize = 128;
const MAX_DESCRIPTION_LEN: usize = 4000;
const MAX_NAMESPACE_LEN: usize = 128;

// ============================================================================
// DTOs
// ============================================================================

/// Request body for `POST /api/v1/workspaces/{workspace_id}/documents/{document_id}/extractions`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct StoreExtractionsRequest {
    /// Namespace this extraction batch belongs to.
    pub namespace: String,
    /// Extracted entities for the FULL document (caller merges/dedupes across chunks by
    /// (name, type) before calling — see the call-granularity note in the plan interface).
    #[serde(default)]
    pub entities: Vec<ExtractedEntity>,
    /// Extracted relationships for the FULL document.
    #[serde(default)]
    pub relations: Vec<ExtractedRelation>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ExtractedEntity {
    pub name: String,
    pub r#type: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ExtractedRelation {
    pub source: String,
    pub target: String,
    pub r#type: String,
    #[serde(default)]
    pub description: String,
}

/// Durable per-document extraction event-log record (Phase 165.1).
///
/// Written as ONE S3 object per document at
/// `extractions/{tenant_id}/{workspace_id}/{namespace}/{document_id}.json` via
/// `state.raw_docs` (S3-as-record, Phase 143 precedent). The graph backend is a rebuildable
/// MATERIALIZED VIEW of these records — `rehydrate_extractions` replays them after a
/// graph-store loss (e.g. in-memory backend + Lambda container recycle; live incident
/// 2026-07-13: entity_count 38 → 0).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ExtractionLogRecord {
    pub namespace: String,
    #[serde(default)]
    pub entities: Vec<ExtractedEntity>,
    #[serde(default)]
    pub relations: Vec<ExtractedRelation>,
    /// RFC3339 timestamp of the store_extractions call that wrote this record.
    pub stored_at: String,
    pub workspace_id: String,
    pub tenant_id: String,
    pub document_id: String,
}

/// Build the event-log S3 key for one document's extraction payload.
fn extraction_log_key(
    tenant_id: &str,
    workspace_id: &str,
    namespace: &str,
    document_id: &str,
) -> String {
    format!("extractions/{tenant_id}/{workspace_id}/{namespace}/{document_id}.json")
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct StoreExtractionsResponse {
    pub document_id: String,
    pub namespace: String,
    /// Always `"completed"` on success.
    pub status: String,
    pub entities_stored: usize,
    pub relationships_stored: usize,
}

// ============================================================================
// Pure helpers (validation, id scoping) — tested standalone, no I/O
// ============================================================================

/// Mirrors `entities.rs::normalize_entity_name`. Kept as a local copy (a 2-line pure fn) so
/// this module has no cross-module coupling; the normalization rule itself (uppercase, spaces
/// to underscores) must stay identical to whatever the query/read side expects.
fn normalize_entity_name(name: &str) -> String {
    name.to_uppercase().replace(' ', "_")
}

fn scoped_node_id(workspace_id: &str, namespace: &str, normalized_name: &str) -> String {
    format!("{workspace_id}:{namespace}:{normalized_name}")
}

fn scoped_vector_id(workspace_id: &str, namespace: &str, normalized_name: &str) -> String {
    format!("entity:{workspace_id}:{namespace}:{normalized_name}")
}

/// Validate the request BEFORE any I/O (embed call, graph/vector write) — pure-fn-first
/// discipline matching `workspace_tools.rs::validate_slug`'s house style.
fn validate_store_extractions_request(req: &StoreExtractionsRequest) -> Result<(), ApiError> {
    if req.namespace.trim().is_empty() {
        return Err(ApiError::BadRequest("namespace is required".to_string()));
    }
    if req.namespace.chars().count() > MAX_NAMESPACE_LEN {
        return Err(ApiError::BadRequest(format!(
            "namespace exceeds max length {MAX_NAMESPACE_LEN}"
        )));
    }
    if req.entities.len() > MAX_ENTITIES {
        return Err(ApiError::BadRequest(format!(
            "entities count {} exceeds max {MAX_ENTITIES}",
            req.entities.len()
        )));
    }
    if req.relations.len() > MAX_RELATIONS {
        return Err(ApiError::BadRequest(format!(
            "relations count {} exceeds max {MAX_RELATIONS}",
            req.relations.len()
        )));
    }

    for entity in &req.entities {
        if entity.name.trim().is_empty() {
            return Err(ApiError::BadRequest(
                "entities[].name is required".to_string(),
            ));
        }
        if entity.name.chars().count() > MAX_NAME_LEN {
            return Err(ApiError::BadRequest(format!(
                "entities[].name exceeds max length {MAX_NAME_LEN}: {}",
                entity.name
            )));
        }
        // Reserved-sentinel guard — mirrors schema.rs's `__`-prefix rejection
        // (schema.rs:997,1005) for entity_types/relation_types.
        if entity.r#type.starts_with("__") {
            return Err(ApiError::BadRequest(format!(
                "entities[].type must not start with '__' (reserved for internal sentinels): {}",
                entity.r#type
            )));
        }
        if entity.r#type.chars().count() > MAX_TYPE_LEN {
            return Err(ApiError::BadRequest(format!(
                "entities[].type exceeds max length {MAX_TYPE_LEN}: {}",
                entity.r#type
            )));
        }
        if entity.description.chars().count() > MAX_DESCRIPTION_LEN {
            return Err(ApiError::BadRequest(format!(
                "entities[].description exceeds max length {MAX_DESCRIPTION_LEN}"
            )));
        }
    }

    for relation in &req.relations {
        if relation.source.trim().is_empty() || relation.target.trim().is_empty() {
            return Err(ApiError::BadRequest(
                "relations[].source and relations[].target are required".to_string(),
            ));
        }
        if relation.r#type.starts_with("__") {
            return Err(ApiError::BadRequest(format!(
                "relations[].type must not start with '__' (reserved for internal sentinels): {}",
                relation.r#type
            )));
        }
        if relation.r#type.chars().count() > MAX_TYPE_LEN {
            return Err(ApiError::BadRequest(format!(
                "relations[].type exceeds max length {MAX_TYPE_LEN}: {}",
                relation.r#type
            )));
        }
        if relation.description.chars().count() > MAX_DESCRIPTION_LEN {
            return Err(ApiError::BadRequest(format!(
                "relations[].description exceeds max length {MAX_DESCRIPTION_LEN}"
            )));
        }
    }

    Ok(())
}

// ============================================================================
// Core write-back (testable — embedding provider is injected, not resolved internally)
// ============================================================================

/// The write-back body. Separated from the axum handler so tests can inject a
/// call-counting/deterministic embedding provider without a real OpenAI key or network call.
pub(crate) async fn store_extractions_core(
    state: &AppState,
    workspace: &Workspace,
    embedding_provider: Arc<dyn EmbeddingProvider>,
    document_id: &str,
    req: StoreExtractionsRequest,
) -> ApiResult<StoreExtractionsResponse> {
    validate_store_extractions_request(&req)?;

    let workspace_id_str = workspace.workspace_id.to_string();
    let tenant_id_str = workspace.tenant_id.to_string();

    // Phase 40 Plan 09 (D-04 fix — closes the 40-01 "Known Gap"): resolve the KV handle
    // from the AUTHORITATIVE `workspace.slug` (never the caller-supplied `req.namespace`,
    // which is NOT guaranteed to equal the workspace's slug) — this is the SAME slug
    // `upload_document`/`reprocess_document_from_s3` (documents.rs) resolved when they
    // created/updated this document's `{document_id}-metadata` row, so the read below
    // and the status-transition write further down land in the SAME partition.
    let doc_kv = state.document_kv(&workspace.slug).await;

    // 1. Verify the document exists BEFORE any embed/graph work (fail fast, no wasted spend).
    let metadata_key = format!("{document_id}-metadata");
    let mut metadata = doc_kv
        .get_by_id(&metadata_key)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Document {document_id} not found")))?;

    // Isolation guard — mirrors the R5 tenant/workspace check used elsewhere in documents.rs
    // (e.g. resume_document): reject writes into a document owned by a DIFFERENT workspace.
    if let Some(doc_ws) = metadata.get("workspace_id").and_then(|v| v.as_str()) {
        if doc_ws != workspace_id_str && doc_ws != "default" {
            return Err(ApiError::Conflict(format!(
                "Document {document_id} belongs to workspace '{doc_ws}', not '{workspace_id_str}'"
            )));
        }
    }

    let now = Utc::now().to_rfc3339();

    // 1.5 EVENT LOG (Phase 165.1): persist the FULL payload as ONE S3 object per document
    //     BEFORE any embed/graph work. This object is the durable record of the extraction —
    //     graph backends are rebuildable materialized views of it (`rehydrate_extractions`).
    //     Idempotent overwrite per document (matches this endpoint's replay semantics).
    //     FAIL-LOUD: persistence failure aborts the call — the document must NOT be marked
    //     `completed` when its extraction payload is not durably recorded.
    edgequake_storage_aws::RawDocsStorage::validate_segment("namespace", &req.namespace)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    edgequake_storage_aws::RawDocsStorage::validate_segment("document_id", document_id)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let log_key = extraction_log_key(&tenant_id_str, &workspace_id_str, &req.namespace, document_id);
    let log_record = ExtractionLogRecord {
        namespace: req.namespace.clone(),
        entities: req.entities.clone(),
        relations: req.relations.clone(),
        stored_at: now.clone(),
        workspace_id: workspace_id_str.clone(),
        tenant_id: tenant_id_str.clone(),
        document_id: document_id.to_string(),
    };
    let log_bytes = serde_json::to_vec(&log_record).map_err(|e| {
        ApiError::Internal(format!("failed to serialize extraction event-log record: {e}"))
    })?;
    state
        .raw_docs
        .put_bytes(&log_key, log_bytes, "application/json")
        .await
        .map_err(|e| {
            ApiError::Internal(format!(
                "failed to persist extraction event log '{log_key}': {e}"
            ))
        })?;

    // 2. Resolve the per-workspace vector storage (same table/dimension chunk embeddings
    //    already use) — never the global `state.vector_storage`.
    let vector_storage = get_workspace_vector_storage_strict(state, &workspace_id_str).await?;

    // 3. BATCH embed all entity texts in ONE provider call.
    let embedding_texts: Vec<String> = req
        .entities
        .iter()
        .map(|e| format!("{}: {}", e.name, e.description))
        .collect();
    let embeddings: Vec<Vec<f32>> = if embedding_texts.is_empty() {
        Vec::new()
    } else {
        embedding_provider.embed(&embedding_texts).await?
    };
    if embeddings.len() != req.entities.len() {
        return Err(ApiError::Internal(format!(
            "embedding provider returned {} vectors for {} entities",
            embeddings.len(),
            req.entities.len()
        )));
    }

    // 4. Per-entity vector upsert (scoped ids — see module doc). Embedding behavior is
    //    UNCHANGED by the Phase 165.1 refactor: ONE batch embed above, one vector upsert per
    //    entity here. Vector writes happen ONLY on this live path — never during rehydration.
    for (entity, embedding) in req.entities.iter().zip(embeddings.into_iter()) {
        let normalized_name = normalize_entity_name(&entity.name);
        let vector_id = scoped_vector_id(&workspace_id_str, &req.namespace, &normalized_name);
        let vector_metadata = json!({
            "type": "entity",
            "entity_name": normalized_name,
            "entity_type": entity.r#type,
            "tenant_id": tenant_id_str,
            "workspace_id": workspace_id_str,
        });
        vector_storage
            .upsert(&[(vector_id, embedding, vector_metadata)])
            .await?;
    }

    // 5. Materialize graph nodes + edges — SHARED with the rehydration/replay path.
    //    Resolve the doc title from the ALREADY-LOADED metadata (title -> file_name ->
    //    document_id fallback, copied from snapshot_export.rs::collect_workspace_documents)
    //    — zero extra KV I/O on the live path (Phase 37 LINK-02).
    let doc_title = metadata
        .get("title")
        .and_then(|v| v.as_str())
        .or_else(|| metadata.get("file_name").and_then(|v| v.as_str()))
        .unwrap_or(document_id)
        .to_string();
    materialize_extractions_to_graph(
        state,
        &workspace_id_str,
        &tenant_id_str,
        &req.namespace,
        &req.entities,
        &req.relations,
        &now,
        document_id,
        &doc_title,
    )
    .await?;

    // 6. On success ONLY: mark the document `completed` — the ONLY writer of this status
    //    (165.1-01 reserved `STATUS_CHUNKED` == ready-for-extraction; `completed` == this
    //    write-back actually ran).
    if let Some(obj) = metadata.as_object_mut() {
        obj.insert("status".to_string(), json!("completed"));
        obj.insert("entity_count".to_string(), json!(req.entities.len()));
        obj.insert("relationship_count".to_string(), json!(req.relations.len()));
        obj.insert("extraction_namespace".to_string(), json!(req.namespace));
        obj.remove("error");
        obj.remove("error_message");
        obj.insert("updated_at".to_string(), json!(now));
    }
    doc_kv.upsert(&[(metadata_key, metadata)]).await?;

    info!(
        document_id = %document_id,
        workspace_id = %workspace_id_str,
        namespace = %req.namespace,
        entities_stored = req.entities.len(),
        relationships_stored = req.relations.len(),
        "store_extractions: persisted extractions to graph + vectors"
    );

    Ok(StoreExtractionsResponse {
        document_id: document_id.to_string(),
        namespace: req.namespace,
        status: "completed".to_string(),
        entities_stored: req.entities.len(),
        relationships_stored: req.relations.len(),
    })
}

// ============================================================================
// Graph materialization (shared: live write path + rehydration/replay path)
// ============================================================================

/// Upsert graph nodes + edges for one extraction payload with the EXACT id scoping the
/// live endpoint uses (`{workspace_id}:{namespace}:{NORMALIZED_NAME}`) and the dual
/// `type`/`entity_type` (`type`/`relation_type`) property writes (see module doc).
///
/// Graph writes ONLY — no embedding, no vector upserts, no document-status transition.
/// Called from `store_extractions_core` (live) and `rehydrate_extractions` (replay).
///
/// # Entity -> source-document linkage (Phase 37 LINK-01/02/03)
///
/// `document_id` + `doc_title` are stamped onto EVERY node and edge this call touches as
/// two array properties: `source_document_ids` and `source_document_titles`. Because
/// `GraphStorage::upsert_node`/`upsert_edge` are full property-map REPLACE, not merge
/// (`edgequake-storage/src/adapters/memory/graph.rs` — `nodes.insert(...)`), a naive
/// scalar stamp would keep only the LAST-replayed document for an entity/relationship
/// contributed by multiple documents. Instead this fn does a READ-UNION-WRITE: read the
/// existing node/edge's arrays via `get_node`/`get_edge`, union in the incoming
/// `document_id`/`doc_title` with `BTreeSet` (deterministic ordering — replay of the SAME
/// record twice stays idempotent, and exports stay diff-stable), then write the unioned
/// array back alongside the rest of the (still latest-write-wins) property map.
///
/// ## Accepted concurrency race (both reviewers flagged, MEDIUM)
///
/// `MemoryGraphStorage` holds its lock PER-OPERATION, not per-transaction, so two
/// concurrent LIVE `store_extractions_core` calls touching the SAME entity/edge can each
/// read the old property set before either writes back — one call's document linkage can
/// be lost to a last-write-wins race. This is ACCEPTED for this phase (no
/// transactional/locking scope is added here): sequential event-log replay
/// (`rehydrate_extractions`, driven by `rebuild_knowledge_graph`) is the AUTHORITATIVE
/// migration path and is NOT subject to this race (one record materialized at a time),
/// guaranteeing ALL contributing docs end up linked after a rebuild.
#[allow(clippy::too_many_arguments)]
async fn materialize_extractions_to_graph(
    state: &AppState,
    workspace_id: &str,
    tenant_id: &str,
    namespace: &str,
    entities: &[ExtractedEntity],
    relations: &[ExtractedRelation],
    now: &str,
    document_id: &str,
    doc_title: &str,
) -> ApiResult<()> {
    for entity in entities {
        let normalized_name = normalize_entity_name(&entity.name);
        let node_id = scoped_node_id(workspace_id, namespace, &normalized_name);

        let mut properties: HashMap<String, serde_json::Value> = HashMap::new();
        // Write BOTH `type` (interface spec's literal field name) and `entity_type` (the
        // field name `snapshot_export.rs::write_graph_files` / `node_to_entity_response`
        // actually read) so the exported snapshot's entity_types set populates correctly
        // (D-14 gate — nonzero entities for every approved schema type).
        properties.insert("type".to_string(), json!(entity.r#type));
        properties.insert("entity_type".to_string(), json!(entity.r#type));
        properties.insert("description".to_string(), json!(entity.description));
        properties.insert("name".to_string(), json!(normalized_name));
        properties.insert("tenant_id".to_string(), json!(tenant_id));
        properties.insert("workspace_id".to_string(), json!(workspace_id));
        properties.insert("updated_at".to_string(), json!(now));

        // READ-UNION-WRITE source_document_ids/_titles (see fn doc above for the full
        // rationale — upsert is REPLACE, so we must read the existing arrays first).
        // ACCEPTED CONCURRENCY RACE: this get_node -> upsert_node is not atomic; see fn doc.
        let existing = state.graph_storage.get_node(&node_id).await?;
        let mut doc_ids: BTreeSet<String> = existing
            .as_ref()
            .and_then(|n| n.properties.get("source_document_ids"))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        doc_ids.insert(document_id.to_string());
        let mut doc_titles: BTreeSet<String> = existing
            .as_ref()
            .and_then(|n| n.properties.get("source_document_titles"))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        doc_titles.insert(doc_title.to_string());
        properties.insert("source_document_ids".to_string(), json!(doc_ids));
        properties.insert("source_document_titles".to_string(), json!(doc_titles));

        state.graph_storage.upsert_node(&node_id, properties).await?;
    }

    // Per-relation upsert_edge — latest-write-wins per (source, target) pair (see module doc).
    for relation in relations {
        let source_id =
            scoped_node_id(workspace_id, namespace, &normalize_entity_name(&relation.source));
        let target_id =
            scoped_node_id(workspace_id, namespace, &normalize_entity_name(&relation.target));

        let mut edge_properties: HashMap<String, serde_json::Value> = HashMap::new();
        // Same dual-write rationale as entities: `type` (interface spec) + `relation_type`
        // (what `snapshot_export.rs::write_graph_files` actually reads).
        edge_properties.insert("type".to_string(), json!(relation.r#type));
        edge_properties.insert("relation_type".to_string(), json!(relation.r#type));
        edge_properties.insert("description".to_string(), json!(relation.description));
        edge_properties.insert("tenant_id".to_string(), json!(tenant_id));
        edge_properties.insert("workspace_id".to_string(), json!(workspace_id));
        edge_properties.insert("updated_at".to_string(), json!(now));

        // Same read-union-write stamping as entities (LINK-03) — see fn doc for the
        // full read-union-write + accepted-concurrency-race rationale, which applies
        // identically here via get_edge/upsert_edge.
        let existing_edge = state.graph_storage.get_edge(&source_id, &target_id).await?;
        let mut edge_doc_ids: BTreeSet<String> = existing_edge
            .as_ref()
            .and_then(|e| e.properties.get("source_document_ids"))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        edge_doc_ids.insert(document_id.to_string());
        let mut edge_doc_titles: BTreeSet<String> = existing_edge
            .as_ref()
            .and_then(|e| e.properties.get("source_document_titles"))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        edge_doc_titles.insert(doc_title.to_string());
        edge_properties.insert("source_document_ids".to_string(), json!(edge_doc_ids));
        edge_properties.insert("source_document_titles".to_string(), json!(edge_doc_titles));

        state
            .graph_storage
            .upsert_edge(&source_id, &target_id, edge_properties)
            .await?;
    }

    Ok(())
}

// ============================================================================
// Rehydration (extraction-payload event log → graph materialized view)
// ============================================================================

/// Replay every logged extraction payload for `workspace` back into graph storage.
///
/// Lists `extractions/{tenant_id}/{workspace_id}/` in the raw-docs bucket, loads each
/// per-document payload object, and re-materializes graph nodes/edges through the same
/// write path as the live endpoint. Rehydration NEVER re-embeds — entity vectors already
/// persist durably in S3 Vectors from the original `store_extractions` call, so replay
/// writes graph nodes/edges ONLY (this fn does not even take an embedding provider).
///
/// Returns the number of logged documents replayed. Zero logged objects is a no-op `Ok(0)`.
pub(crate) async fn rehydrate_extractions(
    state: &AppState,
    workspace: &Workspace,
) -> ApiResult<usize> {
    let workspace_id_str = workspace.workspace_id.to_string();
    let tenant_id_str = workspace.tenant_id.to_string();
    let prefix = format!("extractions/{tenant_id_str}/{workspace_id_str}/");

    // Phase 40 Plan 09 (D-04 fix): resolve the SAME slug-scoped KV handle
    // store_extractions_core reads/writes `{doc_id}-metadata` through.
    let doc_kv = state.document_kv(&workspace.slug).await;

    let objects = state.raw_docs.list_raw_docs(&prefix).await.map_err(|e| {
        ApiError::Internal(format!(
            "rehydrate_extractions: failed to list event log under '{prefix}': {e}"
        ))
    })?;

    let mut replayed = 0usize;
    for object in &objects {
        let bytes = state.raw_docs.get_object(&object.key).await.map_err(|e| {
            ApiError::Internal(format!(
                "rehydrate_extractions: failed to load '{}': {e}",
                object.key
            ))
        })?;
        let record: ExtractionLogRecord = serde_json::from_slice(&bytes).map_err(|e| {
            ApiError::Internal(format!(
                "rehydrate_extractions: failed to parse '{}': {e}",
                object.key
            ))
        })?;

        // Resolve the doc title from `{doc_id}-metadata` KV (title -> file_name ->
        // document_id fallback, Phase 37 LINK-02 — same chain as the live path and
        // snapshot_export.rs::collect_workspace_documents). TOLERANT of missing metadata:
        // falls back to the raw document_id rather than hard-erroring the whole replay
        // over one document's metadata gap (mirrors collect_workspace_documents).
        let metadata_key = format!("{}-metadata", record.document_id);
        let doc_title = match doc_kv.get_by_id(&metadata_key).await {
            Ok(Some(metadata)) => metadata
                .get("title")
                .and_then(|v| v.as_str())
                .or_else(|| metadata.get("file_name").and_then(|v| v.as_str()))
                .unwrap_or(record.document_id.as_str())
                .to_string(),
            _ => record.document_id.clone(),
        };

        // Scope ids from the AUTHORITATIVE workspace (not the record body) — the prefix
        // already guarantees tenant/workspace ownership; this keeps a tampered body from
        // writing outside the workspace's id space. `record.document_id` is used ONLY as
        // a READ-ONLY KV lookup key above and as the stamped source_document_ids value
        // below — it never steers id scoping (Phase 37 T-37-01).
        let now = Utc::now().to_rfc3339();
        materialize_extractions_to_graph(
            state,
            &workspace_id_str,
            &tenant_id_str,
            &record.namespace,
            &record.entities,
            &record.relations,
            &now,
            &record.document_id,
            &doc_title,
        )
        .await?;
        replayed += 1;
    }

    info!(
        workspace_id = %workspace_id_str,
        tenant_id = %tenant_id_str,
        documents_replayed = replayed,
        "rehydrate_extractions: replayed extraction event log into graph storage"
    );

    Ok(replayed)
}

// ============================================================================
// Axum handler
// ============================================================================

/// Persist agent-extracted entities/relationships for a document into graph + vectors.
#[utoipa::path(
    post,
    path = "/api/v1/workspaces/{workspace_id}/documents/{document_id}/extractions",
    tag = "Documents",
    params(
        ("workspace_id" = Uuid, Path, description = "Workspace ID"),
        ("document_id" = String, Path, description = "Document ID")
    ),
    request_body = StoreExtractionsRequest,
    responses(
        (status = 200, description = "Extractions stored (idempotent — replays overwrite)", body = StoreExtractionsResponse),
        (status = 400, description = "Invalid request"),
        (status = 404, description = "Workspace or document not found")
    )
)]
pub async fn store_extractions(
    State(state): State<AppState>,
    Path((workspace_id, document_id)): Path<(Uuid, String)>,
    Json(req): Json<StoreExtractionsRequest>,
) -> ApiResult<Json<StoreExtractionsResponse>> {
    let workspace = state
        .workspace_service
        .get_workspace(workspace_id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound(format!("Workspace {workspace_id} not found")))?;

    // D-06 (REVIEWS.md Codex HIGH #9): embedder built from the WORKSPACE's validated
    // embedding config — never `state.embedding_provider`.
    let embedding_provider = ProviderFactory::create_safe_embedding_provider(
        &workspace.embedding_provider,
        &workspace.embedding_model,
        workspace.embedding_dimension,
    )
    .map_err(|e| {
        ApiError::Internal(format!(
            "Failed to create workspace embedding provider '{}' (model '{}'): {}",
            workspace.embedding_provider, workspace.embedding_model, e
        ))
    })?;

    let response =
        store_extractions_core(&state, &workspace, embedding_provider, &document_id, req).await?;

    Ok(Json(response))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use edgequake_core::types::{CreateWorkspaceRequest, Tenant};
    use edgequake_llm::error::Result as LlmResult;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Deterministic, call-counting embedding provider — injected per-test (NOT
    /// `state.embedding_provider`) so tests can assert the batch-embed contract (EXACTLY
    /// one `embed()` call for N entities) without a real OpenAI key or network call.
    #[derive(Debug)]
    struct CountingEmbeddingProvider {
        dimension: usize,
        calls: AtomicUsize,
    }

    impl CountingEmbeddingProvider {
        fn new(dimension: usize) -> Self {
            Self {
                dimension,
                calls: AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl EmbeddingProvider for CountingEmbeddingProvider {
        fn name(&self) -> &str {
            "counting-mock"
        }
        fn model(&self) -> &str {
            "counting-mock-embedding"
        }
        fn dimension(&self) -> usize {
            self.dimension
        }
        fn max_tokens(&self) -> usize {
            8192
        }
        async fn embed(&self, texts: &[String]) -> LlmResult<Vec<Vec<f32>>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(texts.iter().map(|_| vec![0.1_f32; self.dimension]).collect())
        }
    }

    async fn fixture_workspace(state: &AppState, slug: &str) -> Workspace {
        let tenant = state
            .workspace_service
            .create_tenant(Tenant::new("Test Tenant", format!("tenant-{slug}")))
            .await
            .expect("create tenant");
        state
            .workspace_service
            .create_workspace(
                tenant.tenant_id,
                CreateWorkspaceRequest {
                    name: "Store Extractions WS".to_string(),
                    slug: Some(slug.to_string()),
                    description: None,
                    max_documents: None,
                    llm_model: None,
                    llm_provider: None,
                    embedding_model: Some("counting-mock-embedding".to_string()),
                    embedding_provider: Some("mock".to_string()),
                    embedding_dimension: Some(1536),
                },
            )
            .await
            .expect("create workspace")
    }

    async fn fixture_document(state: &AppState, document_id: &str, workspace_id: &str) {
        state
            .kv_storage
            .upsert(&[(
                format!("{document_id}-metadata"),
                json!({
                    "id": document_id,
                    "workspace_id": workspace_id,
                    "status": "chunked",
                }),
            )])
            .await
            .expect("kv upsert");
    }

    /// Like `fixture_document` but with an optional `title` field (Phase 37 LINK-02 title
    /// resolution tests). `title: None` seeds a metadata record with NEITHER `title` nor
    /// `file_name` — exercising the id-only fallback leg of the title resolution chain.
    async fn fixture_document_with_title(
        state: &AppState,
        document_id: &str,
        workspace_id: &str,
        title: Option<&str>,
    ) {
        let mut metadata = json!({
            "id": document_id,
            "workspace_id": workspace_id,
            "status": "chunked",
        });
        if let Some(t) = title {
            metadata
                .as_object_mut()
                .expect("metadata is an object")
                .insert("title".to_string(), json!(t));
        }
        state
            .kv_storage
            .upsert(&[(format!("{document_id}-metadata"), metadata)])
            .await
            .expect("kv upsert");
    }

    fn sample_request(namespace: &str) -> StoreExtractionsRequest {
        StoreExtractionsRequest {
            namespace: namespace.to_string(),
            entities: vec![
                ExtractedEntity {
                    name: "Alice Smith".to_string(),
                    r#type: "PERSON".to_string(),
                    description: "A person".to_string(),
                },
                ExtractedEntity {
                    name: "Acme Corp".to_string(),
                    r#type: "ORG".to_string(),
                    description: "A company".to_string(),
                },
            ],
            relations: vec![ExtractedRelation {
                source: "Alice Smith".to_string(),
                target: "Acme Corp".to_string(),
                r#type: "WORKS_AT".to_string(),
                description: "employment".to_string(),
            }],
        }
    }

    #[tokio::test]
    async fn test_store_extractions_persists_scoped_entities_and_relations() {
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "acceptance-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc1", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        let response = store_extractions_core(
            &state,
            &workspace,
            provider.clone(),
            "doc1",
            sample_request("help"),
        )
        .await
        .expect("store_extractions_core");

        assert_eq!(response.entities_stored, 2);
        assert_eq!(response.relationships_stored, 1);
        assert_eq!(response.status, "completed");

        let alice_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Alice Smith"));
        let node = state
            .graph_storage
            .get_node(&alice_id)
            .await
            .expect("get_node")
            .expect("node exists");
        assert_eq!(
            node.properties.get("entity_type").and_then(|v| v.as_str()),
            Some("PERSON")
        );

        let acme_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Acme Corp"));
        let edge = state
            .graph_storage
            .get_edge(&alice_id, &acme_id)
            .await
            .expect("get_edge")
            .expect("edge exists");
        assert_eq!(
            edge.properties.get("relation_type").and_then(|v| v.as_str()),
            Some("WORKS_AT")
        );

        // Document is now `completed` — the ONLY writer of this status (165.1-04).
        let metadata = state
            .kv_storage
            .get_by_id("doc1-metadata")
            .await
            .expect("get metadata")
            .expect("metadata exists");
        assert_eq!(
            metadata.get("status").and_then(|v| v.as_str()),
            Some("completed")
        );
    }

    #[tokio::test]
    async fn test_store_extractions_is_idempotent_on_replay() {
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "idempotent-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc1", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        for _ in 0..2 {
            store_extractions_core(
                &state,
                &workspace,
                provider.clone(),
                "doc1",
                sample_request("help"),
            )
            .await
            .expect("store_extractions_core");
        }

        let all_nodes = state
            .graph_storage
            .get_all_nodes()
            .await
            .expect("get_all_nodes");
        assert_eq!(all_nodes.len(), 2, "replay must overwrite, not accumulate");
        let all_edges = state
            .graph_storage
            .get_all_edges()
            .await
            .expect("get_all_edges");
        assert_eq!(all_edges.len(), 1, "replay must overwrite, not accumulate");
    }

    #[tokio::test]
    async fn test_store_extractions_rejects_dunder_prefixed_type() {
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "reject-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc1", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        let mut req = sample_request("help");
        req.entities[0].r#type = "__RESERVED".to_string();

        let err = store_extractions_core(&state, &workspace, provider.clone(), "doc1", req)
            .await
            .expect_err("must reject __-prefixed type");
        assert!(matches!(err, ApiError::BadRequest(_)));
        assert_eq!(
            provider.call_count(),
            0,
            "validation must run BEFORE any embed call"
        );
    }

    #[tokio::test]
    async fn test_store_extractions_scopes_ids_by_namespace_no_cross_namespace_collision() {
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "scope-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc-help", &ws_id).await;
        fixture_document(&state, "doc-other", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        let mut req_help = sample_request("help");
        req_help.entities.truncate(1); // just "Alice Smith"
        req_help.relations.clear();
        req_help.entities[0].description = "help-namespace Alice".to_string();

        let mut req_other = sample_request("other");
        req_other.entities.truncate(1);
        req_other.relations.clear();
        req_other.entities[0].description = "other-namespace Alice".to_string();

        store_extractions_core(&state, &workspace, provider.clone(), "doc-help", req_help)
            .await
            .expect("store help");
        store_extractions_core(&state, &workspace, provider.clone(), "doc-other", req_other)
            .await
            .expect("store other");

        let all_nodes = state
            .graph_storage
            .get_all_nodes()
            .await
            .expect("get_all_nodes");
        assert_eq!(
            all_nodes.len(),
            2,
            "same-named entity in two namespaces must NOT collide onto one node"
        );

        let help_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Alice Smith"));
        let other_id = scoped_node_id(&ws_id, "other", &normalize_entity_name("Alice Smith"));
        assert_ne!(help_id, other_id);

        let help_node = state.graph_storage.get_node(&help_id).await.unwrap().unwrap();
        let other_node = state
            .graph_storage
            .get_node(&other_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            help_node.properties.get("description").and_then(|v| v.as_str()),
            Some("help-namespace Alice")
        );
        assert_eq!(
            other_node.properties.get("description").and_then(|v| v.as_str()),
            Some("other-namespace Alice")
        );
    }

    #[tokio::test]
    async fn test_store_extractions_batch_embeds_all_entities_in_one_call() {
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "batch-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc1", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        let mut req = sample_request("help");
        req.entities.push(ExtractedEntity {
            name: "Bob Jones".to_string(),
            r#type: "PERSON".to_string(),
            description: "Another person".to_string(),
        });

        store_extractions_core(&state, &workspace, provider.clone(), "doc1", req)
            .await
            .expect("store_extractions_core");

        assert_eq!(
            provider.call_count(),
            1,
            "exactly ONE embed() call for N entities (REVIEWS.md Gemini HIGH)"
        );
    }

    #[tokio::test]
    async fn test_relation_latest_wins_per_pair() {
        // GraphStorage::upsert_edge keys ONLY on (source, target) — no `type` param
        // (edgequake-storage/src/traits/graph.rs:324). Two different relation types between
        // the SAME pair therefore collapse to ONE edge; the LATEST call wins. This is
        // documented, acceptable v1 behavior (not a bug) — this test locks it in.
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "latest-wins-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc1", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        let mut req1 = sample_request("help");
        req1.relations[0].r#type = "WORKS_AT".to_string();
        store_extractions_core(&state, &workspace, provider.clone(), "doc1", req1)
            .await
            .expect("first store");

        let mut req2 = sample_request("help");
        req2.relations[0].r#type = "FOUNDED".to_string();
        store_extractions_core(&state, &workspace, provider.clone(), "doc1", req2)
            .await
            .expect("second store");

        let alice_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Alice Smith"));
        let acme_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Acme Corp"));
        let all_edges = state
            .graph_storage
            .get_all_edges()
            .await
            .expect("get_all_edges");
        assert_eq!(all_edges.len(), 1, "same (source,target) pair collapses to ONE edge");

        let edge = state
            .graph_storage
            .get_edge(&alice_id, &acme_id)
            .await
            .expect("get_edge")
            .expect("edge exists");
        assert_eq!(
            edge.properties.get("relation_type").and_then(|v| v.as_str()),
            Some("FOUNDED"),
            "latest write wins per (source,target) pair"
        );
    }

    #[tokio::test]
    async fn test_store_extractions_persists_payload_event_log() {
        // Phase 165.1: the extraction payload is the DURABLE EVENT LOG — one S3 object per
        // document. Graph backends are rebuildable materialized views of this log.
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "eventlog-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        let tenant_id = workspace.tenant_id.to_string();
        fixture_document(&state, "doc1", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        store_extractions_core(
            &state,
            &workspace,
            provider.clone(),
            "doc1",
            sample_request("help"),
        )
        .await
        .expect("store_extractions_core");

        let key = format!("extractions/{tenant_id}/{ws_id}/help/doc1.json");
        let bytes = state
            .raw_docs
            .get_object(&key)
            .await
            .expect("payload event-log object must exist after store_extractions");
        let record: serde_json::Value =
            serde_json::from_slice(&bytes).expect("payload must be valid JSON");

        assert_eq!(record.get("namespace").and_then(|v| v.as_str()), Some("help"));
        assert_eq!(
            record.get("document_id").and_then(|v| v.as_str()),
            Some("doc1")
        );
        assert_eq!(
            record.get("workspace_id").and_then(|v| v.as_str()),
            Some(ws_id.as_str())
        );
        assert_eq!(
            record.get("tenant_id").and_then(|v| v.as_str()),
            Some(tenant_id.as_str())
        );
        assert!(
            record.get("stored_at").and_then(|v| v.as_str()).is_some(),
            "stored_at rfc3339 timestamp must be present"
        );

        let entities = record
            .get("entities")
            .and_then(|v| v.as_array())
            .expect("entities array");
        assert_eq!(entities.len(), 2);
        let names: Vec<&str> = entities
            .iter()
            .filter_map(|e| e.get("name").and_then(|v| v.as_str()))
            .collect();
        assert!(names.contains(&"Alice Smith"));
        assert!(names.contains(&"Acme Corp"));

        let relations = record
            .get("relations")
            .and_then(|v| v.as_array())
            .expect("relations array");
        assert_eq!(relations.len(), 1);
        assert_eq!(
            relations[0].get("type").and_then(|v| v.as_str()),
            Some("WORKS_AT")
        );
    }

    #[tokio::test]
    async fn test_rehydrate_extractions_rebuilds_graph_without_reembedding() {
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "rehydrate-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc1", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        store_extractions_core(
            &state,
            &workspace,
            provider.clone(),
            "doc1",
            sample_request("help"),
        )
        .await
        .expect("store_extractions_core");
        let embed_calls_after_store = provider.call_count();

        // Simulate a Lambda container recycle: a FRESH (empty) in-memory graph backend
        // sharing the same raw_docs event log + kv handles (live incident 2026-07-13:
        // entity_count 38 → 0 after container recycle).
        let mut recycled = state.clone();
        recycled.graph_storage = Arc::new(
            edgequake_storage::adapters::memory::MemoryGraphStorage::new("test"),
        );
        assert_eq!(
            recycled
                .graph_storage
                .get_all_nodes()
                .await
                .expect("get_all_nodes")
                .len(),
            0,
            "recycled graph starts empty"
        );

        let replayed = rehydrate_extractions(&recycled, &workspace)
            .await
            .expect("rehydrate_extractions");
        assert_eq!(replayed, 1, "one logged document replayed");

        let alice_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Alice Smith"));
        let acme_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Acme Corp"));

        let node = recycled
            .graph_storage
            .get_node(&alice_id)
            .await
            .expect("get_node")
            .expect("alice node rehydrated with same scoped id");
        assert_eq!(
            node.properties.get("entity_type").and_then(|v| v.as_str()),
            Some("PERSON")
        );
        assert_eq!(
            node.properties.get("type").and_then(|v| v.as_str()),
            Some("PERSON")
        );

        let edge = recycled
            .graph_storage
            .get_edge(&alice_id, &acme_id)
            .await
            .expect("get_edge")
            .expect("edge rehydrated");
        assert_eq!(
            edge.properties.get("relation_type").and_then(|v| v.as_str()),
            Some("WORKS_AT")
        );

        assert_eq!(
            recycled
                .graph_storage
                .get_all_nodes()
                .await
                .expect("get_all_nodes")
                .len(),
            2
        );

        assert_eq!(
            provider.call_count(),
            embed_calls_after_store,
            "rehydration must NOT re-embed — entity vectors already persist in S3 Vectors"
        );
    }

    #[tokio::test]
    async fn test_rehydrate_extractions_zero_logged_objects_is_noop() {
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "empty-rehydrate-ws").await;

        let replayed = rehydrate_extractions(&state, &workspace)
            .await
            .expect("rehydrate on empty event log must be Ok");
        assert_eq!(replayed, 0, "zero logged objects is a no-op Ok(0)");
    }

    #[tokio::test]
    async fn test_store_extractions_rejects_missing_document() {
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "missing-doc-ws").await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        let err = store_extractions_core(
            &state,
            &workspace,
            provider.clone(),
            "does-not-exist",
            sample_request("help"),
        )
        .await
        .expect_err("must 404 on unknown document");
        assert!(matches!(err, ApiError::NotFound(_)));
        assert_eq!(
            provider.call_count(),
            0,
            "document existence must be checked BEFORE any embed call"
        );
    }

    // ========================================================================
    // Phase 37: entity -> source-document linkage (LINK-01/02/03) — RED tests.
    //
    // These tests call ONLY the EXISTING public entry points (store_extractions_core /
    // rehydrate_extractions) with their CURRENT signatures. They fail at RUNTIME (assertion
    // on a missing/empty source_document_ids|_titles property), not at compile time — the
    // stamping is added in Task 2 (GREEN).
    // ========================================================================

    #[tokio::test]
    async fn test_materialize_unions_source_document_ids_across_docs() {
        // LINK-01: an entity extracted from TWO documents in the SAME namespace must carry
        // BOTH document ids in source_document_ids (set union, not last-write-wins).
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "union-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc-a", &ws_id).await;
        fixture_document(&state, "doc-b", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        let mut req_a = sample_request("help");
        req_a.entities.truncate(1); // "Alice Smith" only
        req_a.relations.clear();

        let mut req_b = sample_request("help");
        req_b.entities.truncate(1); // same "Alice Smith" name -> same scoped node
        req_b.relations.clear();

        store_extractions_core(&state, &workspace, provider.clone(), "doc-a", req_a)
            .await
            .expect("store doc-a");
        store_extractions_core(&state, &workspace, provider.clone(), "doc-b", req_b)
            .await
            .expect("store doc-b");

        let alice_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Alice Smith"));
        let node = state
            .graph_storage
            .get_node(&alice_id)
            .await
            .expect("get_node")
            .expect("node exists");
        let ids: Vec<&str> = node
            .properties
            .get("source_document_ids")
            .and_then(|v| v.as_array())
            .expect("source_document_ids must be an array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            ids.len(),
            2,
            "entity contributed by 2 docs must carry both doc ids (multi-doc union)"
        );
        assert!(ids.contains(&"doc-a"));
        assert!(ids.contains(&"doc-b"));
    }

    #[tokio::test]
    async fn test_materialize_resolves_source_document_titles_with_fallback() {
        // LINK-02: title resolution -> title -> file_name -> document_id fallback chain.
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "title-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document_with_title(&state, "doc-titled", &ws_id, Some("Course Chapter 1")).await;
        fixture_document_with_title(&state, "doc-untitled", &ws_id, None).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        let mut req_titled = sample_request("help");
        req_titled.entities.truncate(1);
        req_titled.entities[0].name = "Titled Entity".to_string();
        req_titled.relations.clear();

        let mut req_untitled = sample_request("help");
        req_untitled.entities.truncate(1);
        req_untitled.entities[0].name = "Untitled Entity".to_string();
        req_untitled.relations.clear();

        store_extractions_core(&state, &workspace, provider.clone(), "doc-titled", req_titled)
            .await
            .expect("store titled doc");
        store_extractions_core(
            &state,
            &workspace,
            provider.clone(),
            "doc-untitled",
            req_untitled,
        )
        .await
        .expect("store untitled doc");

        let titled_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Titled Entity"));
        let titled_node = state
            .graph_storage
            .get_node(&titled_id)
            .await
            .expect("get_node")
            .expect("titled node exists");
        let titled_titles: Vec<&str> = titled_node
            .properties
            .get("source_document_titles")
            .and_then(|v| v.as_array())
            .expect("source_document_titles must be an array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            titled_titles,
            vec!["Course Chapter 1"],
            "title present in metadata must be used verbatim"
        );

        let untitled_id =
            scoped_node_id(&ws_id, "help", &normalize_entity_name("Untitled Entity"));
        let untitled_node = state
            .graph_storage
            .get_node(&untitled_id)
            .await
            .expect("get_node")
            .expect("untitled node exists");
        let untitled_titles: Vec<&str> = untitled_node
            .properties
            .get("source_document_titles")
            .and_then(|v| v.as_array())
            .expect("source_document_titles must be an array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            untitled_titles,
            vec!["doc-untitled"],
            "fallback to document_id when title/file_name are absent"
        );
    }

    #[tokio::test]
    async fn test_materialize_source_document_ids_idempotent_on_replay_of_same_doc() {
        // LINK-01: replaying the SAME record twice must keep source_document_ids.len() == 1
        // (set semantics, not accumulation) — Pitfall 7.
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "idempotent-link-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc1", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        for _ in 0..2 {
            store_extractions_core(
                &state,
                &workspace,
                provider.clone(),
                "doc1",
                sample_request("help"),
            )
            .await
            .expect("store_extractions_core");
        }

        let alice_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Alice Smith"));
        let node = state
            .graph_storage
            .get_node(&alice_id)
            .await
            .expect("get_node")
            .expect("node exists");
        let ids = node
            .properties
            .get("source_document_ids")
            .and_then(|v| v.as_array())
            .expect("source_document_ids must be an array");
        assert_eq!(
            ids.len(),
            1,
            "replaying the SAME doc twice must not duplicate the id (set semantics)"
        );
    }

    #[tokio::test]
    async fn test_materialize_unions_source_document_ids_on_edges() {
        // LINK-03: relationships get the SAME read-union-write treatment as entities.
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "edge-union-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc-a", &ws_id).await;
        fixture_document(&state, "doc-b", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        // sample_request already carries the Alice-WORKS_AT-Acme relation.
        store_extractions_core(
            &state,
            &workspace,
            provider.clone(),
            "doc-a",
            sample_request("help"),
        )
        .await
        .expect("store doc-a");
        store_extractions_core(
            &state,
            &workspace,
            provider.clone(),
            "doc-b",
            sample_request("help"),
        )
        .await
        .expect("store doc-b");

        let alice_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Alice Smith"));
        let acme_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Acme Corp"));
        let edge = state
            .graph_storage
            .get_edge(&alice_id, &acme_id)
            .await
            .expect("get_edge")
            .expect("edge exists");
        let ids: Vec<&str> = edge
            .properties
            .get("source_document_ids")
            .and_then(|v| v.as_array())
            .expect("source_document_ids must be an array on edges too")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            ids.len(),
            2,
            "relationship contributed by 2 docs must carry both doc ids"
        );
        assert!(ids.contains(&"doc-a"));
        assert!(ids.contains(&"doc-b"));
    }

    #[tokio::test]
    async fn test_rehydrate_extractions_preserves_source_document_linkage() {
        // LINK-01: linkage stamped by the live path must survive a container-recycle +
        // rehydrate_extractions replay (the same container-recycle simulation as
        // test_rehydrate_extractions_rebuilds_graph_without_reembedding).
        let state = AppState::test_state();
        let workspace = fixture_workspace(&state, "rehydrate-link-ws").await;
        let ws_id = workspace.workspace_id.to_string();
        fixture_document(&state, "doc1", &ws_id).await;
        let provider = Arc::new(CountingEmbeddingProvider::new(1536));

        store_extractions_core(
            &state,
            &workspace,
            provider.clone(),
            "doc1",
            sample_request("help"),
        )
        .await
        .expect("store_extractions_core");

        let mut recycled = state.clone();
        recycled.graph_storage = Arc::new(edgequake_storage::adapters::memory::MemoryGraphStorage::new(
            "test",
        ));

        let replayed = rehydrate_extractions(&recycled, &workspace)
            .await
            .expect("rehydrate_extractions");
        assert_eq!(replayed, 1, "one logged document replayed");

        let alice_id = scoped_node_id(&ws_id, "help", &normalize_entity_name("Alice Smith"));
        let node = recycled
            .graph_storage
            .get_node(&alice_id)
            .await
            .expect("get_node")
            .expect("alice node rehydrated with same scoped id");
        let ids: Vec<&str> = node
            .properties
            .get("source_document_ids")
            .and_then(|v| v.as_array())
            .expect("source_document_ids must survive replay")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["doc1"],
            "replay must re-stamp the id from the event-log record's document_id"
        );
    }
}
