//! Idempotent `<slug>-query` McpServer registry seed-write (Phase 40 Plan 02, D-05).
//!
//! When a workspace is created, `create_workspace` seeds ONE flat McpServer
//! DynamoDB row (`id = "<slug>-query"`) in pmcp-run's `McpServer` table — the
//! join point the live embedding-key chain (Plans 40-04/40-05) resolves
//! against, and the row Phase 39's field-scoped deploy-upsert (REG-04) later
//! merges `functionArn`/`status`/deployment fields onto without ever touching
//! the embedding config.
//!
//! ## Contract (`.planning/notes/graphrag-per-instance-embedding-key-spec.md` §3/§4/§5)
//!
//! - `id` = `<slug>-query`.
//! - `organizationId` = the creating org's id, sourced from the SAME
//!   authoritative tenant record `create_workspace` already fetched (via
//!   `get_tenant`, which 404s if the tenant doesn't exist) — never a raw,
//!   pre-validation path parameter, never hardcoded (T-40-05).
//! - `status` = `"inactive"` (Phase 39 D-01 addendum) — LOCKED. Never
//!   `"pending"` (Pitfall 6 — that value belongs to the separate
//!   `Deployment` model's status enum, not `McpServer`'s).
//! - `readOnly` = the create-contract's posture if the caller has one, else
//!   the fail-closed default `true` (Codex HIGH — CFG-02 posture does not
//!   exist at workspace-create time; the real deploy-upsert overwrites this
//!   authoritatively once a posture is known, D-12).
//! - `embeddingConfig` = a DynamoDB MAP `{ "EMBEDDING_MODEL": "<model>" }`
//!   (pinned shape, both cross-AI reviewers) with a non-empty model value.
//!   Attribute name is `embeddingConfig`, never `codeModeConfig` (the
//!   deploy-owned field `register-mcp-server/handler.ts` owns and never
//!   touches — the never-own guard, quick task 260716-h03).
//! - `functionArn` is intentionally ABSENT — this is what keeps the seed
//!   invisible to `sync-secrets`'s `getAllDeployedServers()` scan filter
//!   until the real deploy sets it (SPEC §6, verified against the live
//!   handler source).
//!
//! ## Idempotency (Codex HIGH, T-40-26)
//!
//! The write is a conditional `PutItem` — the ConditionExpression requires
//! the primary key to be absent — so a retried workspace-create can never
//! overwrite an already-deployed row's `functionArn`/`status`/URLs. On
//! `ConditionalCheckFailedException` the row already exists — we fetch it
//! and verify `organizationId` matches (reconciliation, never a clobbering
//! overwrite). A mismatch is a real, surfaced error, never silently accepted.
//!
//! ## Non-atomicity (Codex HIGH; Gemini's "atomic" framing REJECTED)
//!
//! This is a SEPARATE DDB write from the workspace-record write — not a
//! transaction. If it fails, `create_workspace` surfaces a real error (never
//! swallows it) so the operator can retry; the conditional create above
//! makes that retry reconcilable.
//!
//! ## Cross-repo write (Pitfall 7)
//!
//! The McpServer table is a plain, flat DynamoDB item — confirmed by reading
//! `register-mcp-server/handler.ts` (a hand-written Lambda that writes this
//! same table, not through AppSync/DataStore): no `__typename`, no DataStore
//! sync metadata. This module writes the same flat shape via
//! `aws-sdk-dynamodb`, reached through `edgequake_storage_aws`'s existing
//! re-export (`edgequake_storage_aws::aws_sdk_dynamodb`) rather than adding a
//! new direct Cargo dependency — see the module's `Cargo.toml` note in
//! 40-02-SUMMARY.md for why (`edgequake-api-lambda/Cargo.toml`'s own comment
//! documents a deliberate prior decision to keep `aws-sdk-dynamodb`/
//! `aws-config` OUT of `edgequake-api`'s direct dependencies).
//!
//! Gated behind the `aws-namespace` feature (same gate as
//! `AppState::new_dynamodb` and the other DynamoDB-backed admin stores) —
//! in-memory/dev builds have no McpServer table to write to and skip this
//! entirely.

use std::collections::HashMap;

use edgequake_storage_aws::aws_sdk_dynamodb::types::AttributeValue;
use thiserror::Error;
use tracing::{info, warn};

use crate::error::ApiError;

/// Errors from the registry seed-write path.
#[derive(Debug, Error)]
pub enum RegistrySeedError {
    /// The embedding model value was empty/blank — refuse to write a seed
    /// row with a meaningless `embeddingConfig`.
    #[error("embedding model must not be empty")]
    EmptyModel,

    /// A DynamoDB SDK error (network, throttling, permissions, etc.) that is
    /// NOT a `ConditionalCheckFailedException`.
    #[error("registry seed DynamoDB error: {0}")]
    DynamoDb(String),

    /// The seed row already existed (conditional create failed) but its
    /// `organizationId` did not match the expected value — refuse to
    /// reconcile silently.
    #[error(
        "existing `<slug>-query` seed row {id} belongs to organization {existing_org}, \
         expected {expected_org} — refusing to reconcile"
    )]
    OrganizationMismatch {
        /// The seed row's DynamoDB `id`.
        id: String,
        /// The `organizationId` actually stored on the existing row.
        existing_org: String,
        /// The `organizationId` this call expected.
        expected_org: String,
    },
}

/// Surface registry seed-write failures as a real API error (never swallow
/// — Codex HIGH non-atomic-write finding).
impl From<RegistrySeedError> for ApiError {
    fn from(err: RegistrySeedError) -> Self {
        ApiError::Internal(format!("registry seed-write failed: {err}"))
    }
}

/// Fixed McpServer `status` value for a freshly-seeded, not-yet-deployed
/// query server row (Phase 39 D-01 addendum / Pitfall 6). LOCKED — never
/// `"pending"`.
const SEED_STATUS: &str = "inactive";

/// Fail-closed default for `readOnly` when the create-request carries no
/// explicit posture (Codex HIGH).
const FAIL_CLOSED_READ_ONLY: bool = true;

/// Build the flat DynamoDB item for the `<slug>-query` McpServer seed row.
///
/// Pure, offline-testable — no AWS I/O. Mirrors the flat item shape
/// `register-mcp-server/handler.ts` already writes to this same table (no
/// `__typename`/DataStore sync metadata, Pitfall 7).
pub fn build_seed_item(
    slug: &str,
    organization_id: &str,
    embedding_model: &str,
    read_only: Option<bool>,
) -> Result<HashMap<String, AttributeValue>, RegistrySeedError> {
    if embedding_model.trim().is_empty() {
        return Err(RegistrySeedError::EmptyModel);
    }

    let read_only = read_only.unwrap_or(FAIL_CLOSED_READ_ONLY);

    let mut embedding_config = HashMap::new();
    embedding_config.insert(
        "EMBEDDING_MODEL".to_string(),
        AttributeValue::S(embedding_model.to_string()),
    );

    let mut item = HashMap::new();
    item.insert("id".to_string(), AttributeValue::S(seed_id(slug)));
    // `name` is REQUIRED (`String!`) on the McpServer GraphQL type. A raw PutItem
    // that omits it produces a row the admin dashboard's `listMcpServers` query
    // rejects with a `FieldUndefined`/non-null-violation, breaking the whole list
    // for a seeded-but-never-deployed workspace (a probe workspace, or any workspace
    // created before its instance is deployed). Seed it = the row id (`<slug>-query`),
    // matching what the deploy-upsert's `[server].name` sets so there is no churn on
    // deploy. (Phase 40 follow-up: nameless-seed dashboard break.)
    item.insert("name".to_string(), AttributeValue::S(seed_id(slug)));
    item.insert(
        "organizationId".to_string(),
        AttributeValue::S(organization_id.to_string()),
    );
    item.insert(
        "status".to_string(),
        AttributeValue::S(SEED_STATUS.to_string()),
    );
    item.insert("readOnly".to_string(), AttributeValue::Bool(read_only));
    item.insert(
        "embeddingConfig".to_string(),
        AttributeValue::M(embedding_config),
    );
    // NOTE: `functionArn` is intentionally ABSENT here — SPEC §3/§6: this is
    // what keeps the seed invisible to sync-secrets' getAllDeployedServers()
    // scan filter (`attribute_exists(functionArn) OR ...`) until the real
    // deploy sets it.

    Ok(item)
}

/// The seed row's DynamoDB `id` for a given workspace slug: `<slug>-query`.
/// MUST equal the org-credentials JSON key (SPEC §1) and the sync-secrets
/// `serverId`.
fn seed_id(slug: &str) -> String {
    format!("{slug}-query")
}

/// Idempotently seed the `<slug>-query` McpServer row.
///
/// Builds its own `aws_sdk_dynamodb::Client` from the Lambda's default AWS
/// config (region/credentials from the environment, same pattern as
/// `DynamoKVStorage::new`) and writes against the table named by the
/// `MCP_SERVERS_TABLE` env var (already wired to `pmcp-graphrag-api` per the
/// companion pmcp-run-side commit, `graphrag-api.ts:555`).
///
/// Uses a conditional `PutItem` (`attribute_not_exists(id)`) so a retried
/// workspace-create never clobbers an already-deployed row's
/// `functionArn`/`status`/URLs (Codex HIGH, T-40-26). On
/// `ConditionalCheckFailedException`, the row already exists — fetch it and
/// verify `organizationId` matches (reconciliation, not overwrite).
pub async fn seed_query_server_row(
    slug: &str,
    organization_id: &str,
    embedding_model: &str,
    read_only: Option<bool>,
) -> Result<(), RegistrySeedError> {
    let table_name = std::env::var("MCP_SERVERS_TABLE").map_err(|_| {
        RegistrySeedError::DynamoDb(
            "MCP_SERVERS_TABLE env var not set — cannot seed <slug>-query McpServer row"
                .to_string(),
        )
    })?;

    let aws_config = edgequake_storage_aws::aws_config::load_defaults(
        edgequake_storage_aws::aws_config::BehaviorVersion::latest(),
    )
    .await;
    let client = edgequake_storage_aws::aws_sdk_dynamodb::Client::new(&aws_config);

    seed_query_server_row_with_client(
        &client,
        &table_name,
        slug,
        organization_id,
        embedding_model,
        read_only,
    )
    .await
}

/// Same as [`seed_query_server_row`], but takes an already-constructed
/// client — split out for future testability (mirrors
/// `DynamoKVStorage::new_with_client`'s existing pattern in this workspace).
async fn seed_query_server_row_with_client(
    client: &edgequake_storage_aws::aws_sdk_dynamodb::Client,
    table_name: &str,
    slug: &str,
    organization_id: &str,
    embedding_model: &str,
    read_only: Option<bool>,
) -> Result<(), RegistrySeedError> {
    let item = build_seed_item(slug, organization_id, embedding_model, read_only)?;
    let id = seed_id(slug);

    let result = client
        .put_item()
        .table_name(table_name)
        .set_item(Some(item))
        .condition_expression("attribute_not_exists(id)")
        .send()
        .await;

    match result {
        Ok(_) => {
            info!(seed_id = %id, organization_id, "Seeded <slug>-query McpServer row");
            Ok(())
        }
        Err(err) => {
            let is_conditional_check_failed = err
                .as_service_error()
                .map(|e| e.is_conditional_check_failed_exception())
                .unwrap_or(false);

            if is_conditional_check_failed {
                warn!(
                    seed_id = %id,
                    "<slug>-query McpServer row already exists — reconciling instead of \
                     overwriting deploy-owned fields"
                );
                reconcile_existing_row(client, table_name, &id, organization_id).await
            } else {
                Err(RegistrySeedError::DynamoDb(format!("{err:?}")))
            }
        }
    }
}

/// Verify a pre-existing seed row's `organizationId` matches, without
/// touching any deploy-owned fields (no overwrite — reconciliation only,
/// per SPEC §5's field-scoped-update invariant).
async fn reconcile_existing_row(
    client: &edgequake_storage_aws::aws_sdk_dynamodb::Client,
    table_name: &str,
    id: &str,
    expected_organization_id: &str,
) -> Result<(), RegistrySeedError> {
    let result = client
        .get_item()
        .table_name(table_name)
        .key("id", AttributeValue::S(id.to_string()))
        .send()
        .await
        .map_err(|err| RegistrySeedError::DynamoDb(format!("{err:?}")))?;

    let Some(item) = result.item else {
        // The row reported ConditionalCheckFailed on create but is now
        // missing (e.g. a concurrent delete) — surface a real error so the
        // caller can retry; never silently succeed.
        return Err(RegistrySeedError::DynamoDb(format!(
            "seed row {id} reported ConditionalCheckFailed on create but is now missing"
        )));
    };

    let existing_org = item
        .get("organizationId")
        .and_then(|v| v.as_s().ok())
        .cloned()
        .unwrap_or_default();

    if existing_org != expected_organization_id {
        return Err(RegistrySeedError::OrganizationMismatch {
            id: id.to_string(),
            existing_org,
            expected_org: expected_organization_id.to_string(),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_seed_item_shape() {
        let item =
            build_seed_item("acme", "org-123", "text-embedding-3-small", None).unwrap();

        assert_eq!(item.get("id").unwrap().as_s().unwrap(), "acme-query");
        // `name` (String! on McpServer) MUST be present + non-empty so the admin
        // dashboard's listMcpServers does not break on a seeded-but-never-deployed row.
        assert_eq!(item.get("name").unwrap().as_s().unwrap(), "acme-query");
        assert_eq!(
            item.get("organizationId").unwrap().as_s().unwrap(),
            "org-123"
        );
        assert_eq!(item.get("status").unwrap().as_s().unwrap(), "inactive");
        assert!(*item.get("readOnly").unwrap().as_bool().unwrap());

        let embedding_config = item.get("embeddingConfig").unwrap().as_m().unwrap();
        assert_eq!(
            embedding_config
                .get("EMBEDDING_MODEL")
                .unwrap()
                .as_s()
                .unwrap(),
            "text-embedding-3-small"
        );

        assert!(item.get("functionArn").is_none());
    }

    #[test]
    fn test_build_seed_item_status_is_exactly_inactive_never_pending() {
        let item =
            build_seed_item("acme", "org-123", "text-embedding-3-small", None).unwrap();
        assert_eq!(item.get("status").unwrap().as_s().unwrap(), "inactive");
    }

    #[test]
    fn test_build_seed_item_rejects_empty_model() {
        let result = build_seed_item("acme", "org-123", "", None);
        assert!(matches!(result, Err(RegistrySeedError::EmptyModel)));

        let result = build_seed_item("acme", "org-123", "   ", None);
        assert!(matches!(result, Err(RegistrySeedError::EmptyModel)));
    }

    #[test]
    fn test_build_seed_item_honors_explicit_read_only_posture() {
        let item =
            build_seed_item("acme", "org-123", "text-embedding-3-small", Some(false)).unwrap();
        assert!(!*item.get("readOnly").unwrap().as_bool().unwrap());
    }

    /// Source-inspection test: `seed_query_server_row` MUST call
    /// `.condition_expression("attribute_not_exists(id)")` on its `put_item`
    /// builder to stay idempotent (Codex HIGH, T-40-26). Only the PRODUCTION
    /// portion of the file (before this `#[cfg(test)]` module) is scanned,
    /// so this test's own string literal (needed to describe what it looks
    /// for) can never make it pass by matching itself — it must find the
    /// real call-site. Checked via source inspection rather than a
    /// live/mocked DynamoDB call because this crate has no AWS-mocking test
    /// infra today.
    #[test]
    fn test_seed_query_server_row_uses_conditional_put() {
        let source = include_str!("registry_seed.rs");
        let production_code = source
            .split("#[cfg(test)]")
            .next()
            .expect("registry_seed.rs must contain a #[cfg(test)] module marker");
        assert!(
            production_code.contains(r#".condition_expression("attribute_not_exists(id)")"#),
            "seed_query_server_row must call \
             .condition_expression(\"attribute_not_exists(id)\") on its \
             put_item() builder (in production code, before #[cfg(test)]) \
             to stay idempotent"
        );
    }
}
