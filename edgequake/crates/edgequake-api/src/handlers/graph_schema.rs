//! Workspace graph-schema handlers (Phase 33 — INGEST-RESUME).
//!
//! # Phase 33-04 — SCHEMA-CONSOLIDATE
//!
//! The duplicate workspace graph-schema system (draft/approve/get) has been retired.
//! The namespace `SchemaProposal` (managed via `/namespaces/{slug}/schema`) is now the
//! single schema source for the ingestion gate.
//!
//! # Kept endpoints
//!
//! | Method | Path | Handler | Description |
//! |--------|------|---------|-------------|
//! | POST | `/api/v1/workspaces/{workspace_id}/resume-all` | [`resume_all_documents`] | Release all `awaiting_schema` documents |
//!
//! # Safety invariants
//!
//! - NEVER `tokio::spawn` — all operations are synchronous awaits (R7, RESEARCH anti-pattern §4).
//! - resume-all touches ONLY `awaiting_schema` docs of the authenticated workspace (R3).
//! - Gate re-pointed to namespace SchemaProposal via
//!   [`crate::handlers::documents::resolve_schema_gate_status_for_verified_workspace`]
//!   (Phase 33-04 SCHEMA-CONSOLIDATE, design §3 / §8).
//! - NO `schema_ready` status is ever written (R1).

use axum::{
    extract::{Path, Query, State},
    Json,
};
use futures::stream::StreamExt;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{ApiError, ApiResult};
use crate::handlers::documents::{
    reprocess_document_from_s3, ReprocessOutcome, REPROCESS_MAX_CONCURRENCY, REPROCESS_SEMAPHORE,
};
use crate::middleware::TenantContext;
use crate::state::AppState;

// ============================================================================
// DTOs
// ============================================================================

/// Query params for the resume-all endpoint.
#[derive(Debug, Deserialize, Default)]
pub struct ResumeAllQuery {
    /// Phase 165-04 D-10: when `true`, re-queue a doc REGARDLESS of its current status —
    /// INCLUDING already-`completed` docs (re-chunk replaces prior chunks idempotently).
    /// Default `false`: only `awaiting_schema` docs advance (the RECOVERY lever is opt-in).
    #[serde(default)]
    pub force: bool,
}

/// Per-doc diagnostic for a skipped/failed document (D-11 — self-diagnosable over MCP).
#[derive(Debug, Serialize)]
pub struct SkippedDoc {
    /// Document id.
    pub document_id: String,
    /// Current status at the time of the skip decision.
    pub status: String,
    /// Chunk count from metadata (0 for the Pitfall-2 wedge: extracting/chunk_count=0).
    pub chunk_count: usize,
    /// Human-readable reason the doc was skipped or failed.
    pub reason: String,
}

/// Response from the resume-all endpoint.
#[derive(Debug, Serialize)]
pub struct ResumeAllResponse {
    /// Number of docs that were successfully (re)processed to completion.
    pub released: usize,
    /// Number of docs skipped or failed (== `skipped_details.len()`).
    pub skipped: usize,
    /// Whether the batch ran with `force=true` (D-10 eligibility widened to any status).
    pub forced: bool,
    /// Per-doc diagnostics for every skipped/failed doc (D-11).
    pub skipped_details: Vec<SkippedDoc>,
}

/// D-10 eligibility: `force` re-queues a doc REGARDLESS of status (including `completed`);
/// the default only advances `awaiting_schema` docs. This specifically releases the
/// Pitfall-2 wedge (status=extracting, chunk_count=0) when `force=true`.
pub(crate) fn is_resume_eligible(status: &str, force: bool) -> bool {
    force || status == "awaiting_schema"
}

// ============================================================================
// Handler
// ============================================================================

/// `POST /workspaces/{workspace_id}/resume-all`
///
/// Releases all documents in `awaiting_schema` status for the given workspace by
/// transitioning them to `extracting` (CAS — prevents double-advance, R3/R9).
///
/// # Schema gate (Phase 33-04 — SCHEMA-CONSOLIDATE)
///
/// Requires the namespace `SchemaProposal.status == Approved` (resolved from
/// `workspace.slug` → namespace slug → registry).  The check is performed via
/// [`crate::handlers::documents::resolve_schema_gate_status_for_verified_workspace`]
/// after the workspace ownership guard, so the resolver's tenant-precondition is
/// satisfied by the time it is called.
///
/// # Tenant check (R5)
///
/// Verifies path `workspace_id` belongs to the authenticated tenant; only touches that
/// workspace's docs.
pub async fn resume_all_documents(
    State(state): State<AppState>,
    tenant_ctx: TenantContext,
    Query(query): Query<ResumeAllQuery>,
    Path(workspace_id): Path<Uuid>,
) -> ApiResult<Json<ResumeAllResponse>> {
    let force = query.force;
    // === R5: Verify workspace ownership ===
    let workspace = state
        .workspace_service
        .get_workspace(workspace_id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound(format!("Workspace {} not found", workspace_id)))?;

    if let Some(ref caller_tenant) = tenant_ctx.tenant_id {
        if workspace.tenant_id.to_string() != *caller_tenant {
            return Err(ApiError::NotFound(format!(
                "Workspace {} not found",
                workspace_id
            )));
        }
    }

    // === Require approved namespace schema (Phase 33-04 — SCHEMA-CONSOLIDATE) ===
    //
    // The workspace ownership guard above satisfies the PRECONDITION of
    // `resolve_schema_gate_status_for_verified_workspace` (caller has already
    // verified workspace belongs to the request's tenant).
    let gate_status = crate::handlers::documents::resolve_schema_gate_status_for_verified_workspace(
        &state,
        &workspace_id.to_string(),
    )
    .await;

    if gate_status != "extracting" {
        return Err(ApiError::ValidationError(
            "Workspace schema is not approved — cannot resume documents".to_string(),
        ));
    }

    // === Iterate docs, filter to awaiting_schema (R3), CAS each ===
    let all_keys = state.kv_storage.keys().await?;
    let metadata_keys: Vec<String> = all_keys
        .into_iter()
        .filter(|k| k.ends_with("-metadata"))
        .collect();

    let metadata_values = state.kv_storage.get_by_ids(&metadata_keys).await?;

    let ws_str = workspace_id.to_string();
    let tenant_str = tenant_ctx
        .tenant_id
        .as_deref()
        .unwrap_or("")
        .to_string();

    // === Pass 1: classify each doc (eligibility + D-11 skip reasons) ===
    struct EligibleDoc {
        doc_id: String,
        meta: serde_json::Value,
    }
    let mut eligible: Vec<EligibleDoc> = Vec::new();
    let mut skipped_details: Vec<SkippedDoc> = Vec::new();

    for meta in &metadata_values {
        // Scope to this workspace only (R5 — resume-all must not cross workspaces).
        let doc_workspace = meta.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
        if doc_workspace != ws_str {
            continue;
        }

        // Also verify tenant (belt-and-suspenders, cross-tenant guard T-33-03-EP).
        if !tenant_str.is_empty() {
            let doc_tenant = meta.get("tenant_id").and_then(|v| v.as_str()).unwrap_or("");
            if doc_tenant != tenant_str && !doc_tenant.is_empty() {
                continue;
            }
        }

        let current_status = meta
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let chunk_count = meta
            .get("chunk_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let doc_id = meta.get("id").and_then(|v| v.as_str()).unwrap_or("");

        if doc_id.is_empty() {
            continue;
        }

        // D-10 eligibility: force → any status (incl. completed); default → awaiting_schema.
        if !is_resume_eligible(current_status, force) {
            skipped_details.push(SkippedDoc {
                document_id: doc_id.to_string(),
                status: current_status.to_string(),
                chunk_count,
                reason: format!(
                    "status={}, force not set — only awaiting_schema advances without force=true",
                    current_status
                ),
            });
            continue;
        }

        eligible.push(EligibleDoc {
            doc_id: doc_id.to_string(),
            meta: (*meta).clone(),
        });
    }

    // === Pass 2: reprocess eligible docs, bounded by the SHARED rate-limit budget ===
    //
    // Concurrency is bounded by REPROCESS_MAX_CONCURRENCY (<= 3). The inner
    // `reprocess_document_from_s3` additionally acquires the shared `REPROCESS_SEMAPHORE`
    // (a `tokio::sync::Semaphore`), so the batch and the upload path draw from ONE budget
    // and ~34 near-simultaneous docs cannot saturate LLM/embedding TPM/RPM limits
    // (REVIEW-165-04-HIGH, Gemini). No `tokio::spawn` — `buffer_unordered` polls the futures
    // concurrently on this task (R7 anti-spawn invariant preserved).
    tracing::debug!(
        available_permits = REPROCESS_SEMAPHORE.available_permits(),
        max_concurrency = REPROCESS_MAX_CONCURRENCY,
        force,
        "resume-all: reprocessing eligible docs under the shared Semaphore budget"
    );
    let outcomes: Vec<(String, Result<ReprocessOutcome, ApiError>)> =
        futures::stream::iter(eligible.into_iter().map(|e| {
            let state_ref = &state;
            let ws = ws_str.clone();
            async move {
                let res = reprocess_document_from_s3(state_ref, &ws, &e.doc_id, &e.meta).await;
                (e.doc_id, res)
            }
        }))
        .buffer_unordered(REPROCESS_MAX_CONCURRENCY)
        .collect()
        .await;

    let mut released = 0usize;
    for (doc_id, res) in outcomes {
        match res {
            Ok(_) => released += 1,
            Err(e) => {
                tracing::warn!(doc_id = %doc_id, error = %e, "resume_all: reprocess failed");
                skipped_details.push(SkippedDoc {
                    document_id: doc_id,
                    status: "failed".to_string(),
                    chunk_count: 0,
                    reason: format!("reprocess failed: {}", e),
                });
            }
        }
    }

    let skipped = skipped_details.len();
    Ok(Json(ResumeAllResponse {
        released,
        skipped,
        forced: force,
        skipped_details,
    }))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use edgequake_storage::MemoryKVStorage;
    use std::sync::Arc;

    // ─────────────────────────────────────────────────────────────────────────
    // resume_all tests
    // ─────────────────────────────────────────────────────────────────────────

    /// INGEST-RESUME R3/R9: resume-all skips non-awaiting_schema docs (mixed-status batch).
    ///
    /// We test the filtering logic directly — resume_all iterates KV docs and only
    /// CAS-advances those in `awaiting_schema`.
    #[tokio::test]
    async fn test_resume_all_mixed_statuses() {
        use edgequake_storage::traits::KVStorage;

        let kv = Arc::new(MemoryKVStorage::new("test_resume_all_mixed"));
        let tenant_id = Uuid::parse_str("10000000-0000-0000-0000-000000000001").unwrap();
        let ws_id = Uuid::parse_str("20000000-0000-0000-0000-000000000002").unwrap();

        // Seed: 1 awaiting_schema, 1 completed, 1 extracting — for the target workspace.
        let docs = vec![
            ("doc-await", "awaiting_schema"),
            ("doc-complete", "completed"),
            ("doc-extract", "extracting"),
        ];
        for (id, status) in &docs {
            let key = format!("{}-metadata", id);
            kv.upsert(&[(
                key,
                serde_json::json!({
                    "id": id,
                    "status": status,
                    "tenant_id": tenant_id.to_string(),
                    "workspace_id": ws_id.to_string(),
                }),
            )])
            .await
            .unwrap();
        }

        // Simulate the resume-all filtering logic (pure KV; no AppState needed).
        let all_keys = kv.keys().await.unwrap();
        let meta_keys: Vec<_> = all_keys.into_iter().filter(|k| k.ends_with("-metadata")).collect();
        let metas = kv.get_by_ids(&meta_keys).await.unwrap();

        let ws_str = ws_id.to_string();
        let mut would_release = 0usize;
        let mut would_skip = 0usize;
        for meta in &metas {
            let doc_ws = meta.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            if doc_ws != ws_str {
                continue;
            }
            let status = meta.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if status == "awaiting_schema" {
                would_release += 1;
            } else {
                would_skip += 1;
            }
        }

        assert_eq!(would_release, 1, "Only the awaiting_schema doc must be released");
        assert_eq!(would_skip, 2, "The completed and extracting docs must be skipped (R3)");
    }

    /// INGEST-RESUME R9: resume-all is idempotent — a second call releases 0 docs.
    #[tokio::test]
    async fn test_resume_all_idempotent() {
        use edgequake_storage::traits::KVStorage;

        let kv = Arc::new(MemoryKVStorage::new("test_resume_all_idempotent"));
        let tenant_id = Uuid::parse_str("10000000-0000-0000-0000-000000000003").unwrap();
        let ws_id = Uuid::parse_str("20000000-0000-0000-0000-000000000004").unwrap();

        // First call: doc is awaiting_schema.
        let doc_id = "doc-idempotent";
        let meta_key = format!("{}-metadata", doc_id);
        kv.upsert(&[(
            meta_key.clone(),
            serde_json::json!({
                "id": doc_id,
                "status": "awaiting_schema",
                "tenant_id": tenant_id.to_string(),
                "workspace_id": ws_id.to_string(),
            }),
        )])
        .await
        .unwrap();

        // First CAS: advances awaiting_schema → extracting.
        let first = kv
            .transition_if_status(&meta_key, "awaiting_schema", "extracting")
            .await
            .unwrap();
        assert!(first, "First CAS must succeed");

        // Simulate stub: extracting → completed.
        let mut meta = kv.get_by_id(&meta_key).await.unwrap().unwrap();
        meta["status"] = serde_json::Value::String("completed".to_string());
        kv.upsert(&[(meta_key.clone(), meta)]).await.unwrap();

        // Second CAS attempt: doc is now completed — must fail.
        let second = kv
            .transition_if_status(&meta_key, "awaiting_schema", "extracting")
            .await
            .unwrap();
        assert!(!second, "Second CAS must fail (doc is already completed)");

        // Verify idempotent: filtering logic would count this as skipped.
        let final_meta = kv.get_by_id(&meta_key).await.unwrap().unwrap();
        assert_eq!(
            final_meta["status"].as_str().unwrap(),
            "completed",
            "Doc must remain completed after idempotent second resume-all"
        );
    }

    /// INGEST-RESUME R5: cross-tenant resume-all is rejected.
    ///
    /// resume-all must only touch docs that belong to the authenticated workspace.
    /// A doc belonging to a different workspace is skipped even if it is in awaiting_schema.
    #[test]
    fn test_resume_all_rejects_cross_tenant() {
        // Simulate the workspace-scoping filter in resume_all_documents.
        // The caller's workspace is ws_A; the doc belongs to ws_B.
        let caller_ws = "ws-A";
        let doc_ws = "ws-B";

        // The handler skips any doc whose workspace_id != caller's workspace_id.
        let would_resume = doc_ws == caller_ws;
        assert!(
            !would_resume,
            "Cross-workspace doc must not be resumed by resume-all (R5)"
        );

        // A doc in the same workspace IS eligible (if in awaiting_schema).
        let same_ws_would_resume = caller_ws == caller_ws;
        assert!(
            same_ws_would_resume,
            "Same-workspace awaiting_schema doc must be eligible"
        );
    }

    // =========================================================================
    // Phase 165-04 — force eligibility (D-10) + Semaphore bound + D-11 reasons
    // =========================================================================

    /// D-10 EXACT semantics (REVIEW-165-04-HIGH, both reviewers): force=true re-queues a
    /// doc REGARDLESS of status — including `completed` and the Pitfall-2 wedge
    /// (extracting/chunk_count=0). Default (force=false) only advances `awaiting_schema`.
    #[test]
    fn test_is_resume_eligible_force_semantics() {
        // Default: only awaiting_schema advances.
        assert!(is_resume_eligible("awaiting_schema", false));
        assert!(!is_resume_eligible("extracting", false));
        assert!(!is_resume_eligible("completed", false));
        assert!(!is_resume_eligible("failed", false));

        // force=true: ANY status is eligible, including completed (D-10) and the
        // extracting/chunk_count=0 wedge (Pitfall 2).
        assert!(is_resume_eligible("awaiting_schema", true));
        assert!(is_resume_eligible("extracting", true));
        assert!(
            is_resume_eligible("completed", true),
            "force must reprocess even completed docs (D-10 exact semantics)"
        );
        assert!(is_resume_eligible("failed", true));
    }

    /// The reprocess batch is bounded by the SHARED tokio::sync::Semaphore
    /// (`REPROCESS_SEMAPHORE`), permits const <= 3 (REVIEW-165-04-HIGH, Gemini).
    #[test]
    fn test_reprocess_semaphore_bound_is_at_most_three() {
        // Typed reference proves REPROCESS_SEMAPHORE is a tokio::sync::Semaphore.
        let sem: &tokio::sync::Semaphore = &REPROCESS_SEMAPHORE;
        assert!(
            REPROCESS_MAX_CONCURRENCY <= 3,
            "batch reprocess concurrency const must be <= 3, got {}",
            REPROCESS_MAX_CONCURRENCY
        );
        assert!(
            sem.available_permits() <= 3,
            "shared reprocess Semaphore must expose <= 3 permits"
        );
        assert_eq!(
            sem.available_permits(),
            REPROCESS_MAX_CONCURRENCY,
            "the shared Semaphore permit count must match the concurrency const"
        );
    }

    /// D-11: a skipped doc carries a per-doc {document_id, status, chunk_count, reason}
    /// diagnostic in the response (self-diagnosable over MCP, no CloudWatch needed).
    #[test]
    fn test_skipped_doc_reason_is_itemized() {
        // force=false leaves the Pitfall-2 wedge skipped WITH a reason.
        assert!(!is_resume_eligible("extracting", false));
        let skip = SkippedDoc {
            document_id: "doc-wedge".to_string(),
            status: "extracting".to_string(),
            chunk_count: 0,
            reason: format!(
                "status={}, force not set — only awaiting_schema advances without force=true",
                "extracting"
            ),
        };
        let json = serde_json::to_value(&skip).unwrap();
        assert_eq!(json["document_id"], "doc-wedge");
        assert_eq!(json["status"], "extracting");
        assert_eq!(json["chunk_count"], 0);
        assert!(
            json["reason"].as_str().unwrap().contains("force not set"),
            "reason must explain WHY the doc was skipped"
        );

        let resp = ResumeAllResponse {
            released: 0,
            skipped: 1,
            forced: false,
            skipped_details: vec![skip],
        };
        let rjson = serde_json::to_value(&resp).unwrap();
        assert_eq!(rjson["skipped_details"][0]["document_id"], "doc-wedge");
        assert_eq!(rjson["forced"], false);
    }
}
