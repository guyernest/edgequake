# KV Slug-Partition Migration Triage (Phase 40 Plan 09, D-04 fix)

**Goal:** route every MUST-MIGRATE workspace document/chunk KV read/write
(`{doc_id}-metadata` / `{doc_id}-content` / `{doc_id}-chunk-{index}`) through the ONE
slug-scoped seam `AppState::document_kv(&slug)` (state.rs), so the DynamoDB partition the
ingest-write, export-read, and live-query-read all agree on the REAL workspace slug — never
the app-global literal `"default"` partition. Closes the "Known Gap" 40-01-SUMMARY.md
deferred and 40-03-SC1-EVIDENCE.md proved live (Check 2 RED: document/chunk KV under
`"default"`, zero rows under the real slug; Check 3b/4 RED: export cold-start `"default"`
vector namespace = Defect B).

**The seam (Task 1):** `AppState::document_kv(&self, namespace) -> Arc<dyn KVStorage>`
— under `aws-namespace` with a `kv_namespace_registry: Some`, returns
`registry.get_or_create(namespace)` (DynamoDB partition = namespace slug); otherwise
(registry `None`, in-memory/test mode, or a non-`aws-namespace` build) returns the existing
app-global `self.kv_storage` handle UNCHANGED. Consistency-by-construction: two call sites
given the same `namespace` can never resolve to different partitions, so a read-modify-write
pair (create → status-update → export) can never split across two never-reconciled
partitions — the exact failure 40-01 stopped Task 3 to avoid.

**API-layer resolver:** `documents.rs::document_kv_storage_strict(state, workspace_id)`
mirrors `get_workspace_vector_storage_strict`'s workspace resolution EXACTLY (same
`"default"`/empty → well-known-UUID mapping, same memory-mode fallback to `state.kv_storage`,
same production hard-error on unresolvable workspace), then returns
`state.document_kv(&workspace.slug)`. This guarantees the KV partition and the vector-storage
namespace always agree for a given `workspace_id` — both resolve the SAME workspace record's
`slug`.

**Live read contract (this repo, `mcp-rag-server-core`, UNCHANGED):**
`storage.rs:314` builds the live KV as `DynamoKVConfig::new(table, namespace=slug)`;
`tools/query.rs:132,146` reads chunk text via `kv.get_by_ids` and fails closed on a miss.
The write/export side migrated here catches up to this already-correct read.

---

## MUST-MIGRATE (routed through `document_kv(&slug)` / `document_kv_storage_strict`)

Any read OR write of the `{doc_id}-metadata` / `{doc_id}-content` / `{doc_id}-chunk-{index}`
document/chunk surface that the LIVE query OR the export touches, on the live-serving
critical path.

### `handlers/documents.rs` — the bulk of the surface

| Function | Disposition | Rationale |
|----------|-------------|-----------|
| `delete_document_for_reingestion` | MUST-MIGRATE | metadata status-transition + chunk/content delete; read-modify-write on `{doc_id}-metadata` must share the slug handle with upload/reprocess |
| `reprocess_document_from_s3` | MUST-MIGRATE | chunk-record upsert + metadata get/upsert (the SC1 write-back path) |
| `upload_document` | MUST-MIGRATE | dedup hash marker + `{doc_id}-metadata` creation — the FIRST writer of a document's rows; sets the partition every later site must match |
| `upload_file` | MUST-MIGRATE | same as `upload_document`, multipart variant |
| `list_documents` | MUST-MIGRATE | reads `{doc_id}-metadata` + chunk keys to render the doc list; also fixes a pre-existing cross-workspace `keys()` scan (Rule-2) |
| `get_document` | MUST-MIGRATE | reads `{doc_id}-metadata` + `{doc_id}-content` + chunk keys |
| `get_document_chunks` | MUST-MIGRATE | reads `{doc_id}-chunk-*` text (the endpoint the extract loop consumes); workspace already resolved → uses `state.document_kv(&workspace.slug)` directly |
| `purge_document` | MUST-MIGRATE | deletes metadata/content/chunk/dedup rows; must delete from the SAME partition the caller's `all_keys` snapshot was read from |
| `purge_workspace_documents` | MUST-MIGRATE | snapshots keys + loops `purge_document`; scopes to the workspace partition |
| `delete_document` | MUST-MIGRATE | reads keys + delegates to `purge_document`; **+tenant_ctx added (Rule-2)** — endpoint previously had NO tenant scoping at all |
| `analyze_deletion_impact` | MUST-MIGRATE | reads chunk/metadata/content keys; **+tenant_ctx added (Rule-2)** |
| `update_document` | MUST-MIGRATE | metadata get + status-transition + chunk delete + content write; **+tenant_ctx added (Rule-2)** |
| `resume_document` | MUST-MIGRATE | metadata get + status transition (already had tenant_ctx) |
| `get_track_status` | MUST-MIGRATE | reads all `{doc_id}-metadata` to summarize a track; **+tenant_ctx added (Rule-2)** |
| `scan_directory` | MUST-MIGRATE | writes `{doc_id}-metadata` + `{doc_id}-content` (already had tenant_ctx) |
| `reprocess_failed` | MUST-MIGRATE | reads `{doc_id}-metadata`/`{doc_id}-content`, writes status (already had tenant_ctx) |
| `recover_stuck` | MUST-MIGRATE | reads `{doc_id}-metadata`/`{doc_id}-content`, writes status (already had tenant_ctx) |
| `retry_failed_chunks` | MUST-MIGRATE | reads `{doc_id}-metadata`; **+tenant_ctx added (Rule-2)** |
| `list_failed_chunks` | MUST-MIGRATE | reads `{doc_id}-metadata`; **+tenant_ctx added (Rule-2)** |
| `process_single_file` | MUST-MIGRATE | dead code (`#[allow(dead_code)]`, batch path fenced 501) but writes the doc/chunk surface; migrated for uniformity so it can never regress if re-enabled |

### `handlers/store_extractions.rs` — the SC1 write-back path

| Site | Disposition | Rationale |
|------|-------------|-----------|
| `store_extractions_core` `{doc_id}-metadata` get (line ~281) + status-transition upsert (line ~410) | MUST-MIGRATE | THE Phase 165.1-04 write-back the 40-03 probe exercised; resolves `state.document_kv(&workspace.slug)` from the AUTHORITATIVE `workspace.slug` (NOT `req.namespace`, which is caller-supplied and not guaranteed to equal the slug) |
| `rehydrate_extractions` `{doc_id}-metadata` title read (line ~612) | MUST-MIGRATE | resolves the SAME slug handle for the doc-title lookup during replay |

### `snapshot_export.rs` + `handlers/workspaces.rs` — the export-read path (Task 3)

| Site | Disposition | Rationale |
|------|-------------|-----------|
| `workspaces.rs::export_workspace_snapshot` `SnapshotExportSources.kv_storage` | MUST-MIGRATE | now `state.document_kv(&workspace.slug)` instead of the app-global `state.kv_storage`, so `collect_workspace_documents`/`collect_workspace_chunks` read the SAME partition ingest wrote |
| `workspaces.rs::export_workspace_snapshot` `WorkspaceVectorConfig::new(...)` (was line 2575) | MUST-MIGRATE (**Defect B**) | `.with_namespace(workspace.slug.clone())` so a cold-container first export derives `{slug}-embeddings` not `default-embeddings` (40-03 Check 3b/4 RED) |

`snapshot_export.rs`'s `collect_workspace_documents`/`collect_workspace_chunks` keep their
`&Arc<dyn KVStorage>` parameter shape — only the HANDLE passed in by the workspaces.rs
caller changes (from app-global to slug-scoped).

---

## LEAVE (intentionally NOT migrated)

| Site / category | Rationale |
|-----------------|-----------|
| **`processor.rs` `DocumentTaskProcessor` KV sites** (metadata sites ~1798/1866/1902/2013/2035/2121/2221 + chunk upsert 1338 + `with_document_metadata` 2242) | **DEAD in the deployed Lambda.** `DocumentTaskProcessor::process_task` (the `TaskProcessor` trait impl, processor.rs:2449) has ZERO non-test callers in the fork; `DocumentTaskProcessor::new`/`with_workspace_support*` are constructed ONLY in processor.rs's own test module; the lambda binary `edgequake-api-lambda/src/main.rs` never constructs it, references `task_queue`, or spawns a queue worker. The live upload path was DELIBERATELY moved OFF the task queue to SYNCHRONOUS processing (`reprocess_document_from_s3`) precisely because "the ENQUEUE/task_queue path does not reliably drain to completion in the request Lambda" (documents.rs:1534, Phase 165-04). These writes therefore NEVER execute in production → leaving them cannot split any live document's records. Migrating them would require threading the `KvNamespaceRegistry` through `DocumentTaskProcessor`'s constructors (a struct never driven live here) for ZERO live effect + added risk. **Residual (documented for a future plan):** IF a background queue worker is ever wired into the live Lambda, processor.rs's `self.kv_storage` sites must be migrated (inject the registry + resolve slug per-task from `task.workspace_id`) to stay consistent. |
| `workspaces.rs::delete_workspace` KV cascade (lines ~1169–1210, `state.kv_storage.keys()/get_by_id/delete`) | Workspace-cascade delete over the app-global handle. LEAVE — it operates on the legacy `"default"`-partition contents and is orthogonal to the live document/chunk write/export/query path this plan makes consistent. (A follow-up may migrate it once no `"default"`-partition data remains; migrating it in isolation now, while some historic data still lives under `"default"`, would ORPHAN that data from the cascade.) |
| `workspaces.rs` legacy-compat filters `doc_workspace != "default"` (rebuild/enumeration loops ~1993/2341/3560 per plan interface) | Value-equality FILTERS, not the metadata/content/chunk KV surface — explicitly called out as LEAVE by the plan interface. |
| `workspaces.rs::try_kv_storage_stats` + rebuild/batch-track KV (`extraction_batch_track`, `rebuild_kg_*` track state, cost/health) | Task-tracking / stats / batch-orchestration KV — not the `{doc_id}-metadata/content/chunk` document surface the query/export touch. App-global by design. |
| `snapshot_export.rs` rebuild-track helpers (`rebuild_track_is_terminal`, `sources.kv_storage` in tests) | Track-state KV (`rebuild_kg_*`), not document/chunk surface. |
| Config / namespace-meta / auth / cost / dedup-only-marker KV elsewhere | Not the document/chunk surface. |
| All `#[cfg(test)]` fixtures writing `state.kv_storage` directly | Test fixtures deliberately seed the app-global (registry-None) handle — memory mode resolves `document_kv` to the SAME handle, so tests are unaffected. |

---

## Counts

- **MUST-MIGRATE call-site groups: 24** — 20 in `documents.rs`, 2 in `store_extractions.rs`
  (`store_extractions_core` = 1 group covering the get+upsert pair, `rehydrate_extractions`
  = 1), 2 in the export path (`workspaces.rs::export_workspace_snapshot` KV source +
  Defect-B vector namespace).
- **LEAVE categories: 7** — headlined by the `processor.rs` `DocumentTaskProcessor`
  dead-async-path (9 metadata sites + 1 chunk-upsert + 1 `with_document_metadata`) and the
  `delete_workspace` cascade.

## Consistency-by-construction — verified

Ingest-write (documents.rs / store_extractions.rs), export-read
(snapshot_export.rs via workspaces.rs), and the already-correct live-query-read (this-repo
storage.rs:314) ALL resolve their KV partition through the single `document_kv(&slug)` seam
(or the identical `DynamoKVConfig::new(table, slug)` on the read side). No MUST-MIGRATE site
references `state.kv_storage`/`sources.kv_storage`/`self.kv_storage` directly for the
metadata/content/chunk surface. The only un-migrated document-surface writes
(processor.rs) are never executed in the live Lambda, so no live document's rows can split
across partitions.
