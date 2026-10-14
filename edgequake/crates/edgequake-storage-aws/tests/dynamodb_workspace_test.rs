//! DynamoDB-local-gated integration tests for [`DynamoWorkspaceService`].
//!
//! These tests are the pre-deploy behavioral backstop for the Phase 33 Wave 8
//! workspace store — they exercise the three live happy-path key shapes
//! (tenant list, get_workspace-by-id, get_workspace_by_slug) against a real
//! (local) DynamoDB before any AWS round-trip.
//!
//! They are SKIPPED in the default `cargo test` (no DynamoDB) via the
//! `DYNAMODB_LOCAL_ENDPOINT`-unset guard, so they never trip the ~26 pre-existing
//! app-state `block_on` failures. They construct ONLY a `DynamoWorkspaceService`
//! against a local DynamoDB client — never the API crate's shared application
//! state harness — so they stay hermetic.
//!
//! ## Running against DynamoDB Local
//!
//! ```bash
//! # Start DynamoDB local (e.g. amazon/dynamodb-local on :8000):
//! docker run -p 8000:8000 amazon/dynamodb-local
//!
//! # Run the round-trip:
//! DYNAMODB_LOCAL_ENDPOINT=http://localhost:8000 \
//!   cargo test -p edgequake-storage-aws --features dynamodb \
//!   --test dynamodb_workspace_test -- --nocapture ws_dynamo_roundtrip
//! ```

#![cfg(feature = "dynamodb")]

use aws_sdk_dynamodb::config::Credentials;
use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType, TableStatus,
};
use aws_sdk_dynamodb::Client;
use edgequake_core::types::{CreateWorkspaceRequest, Tenant};
use edgequake_core::WorkspaceService;
use edgequake_storage_aws::{DynamoWorkspaceConfig, DynamoWorkspaceService};
use uuid::Uuid;

/// Whether the DynamoDB-local integration tests should run.
///
/// Keyed on `DYNAMODB_LOCAL_ENDPOINT` (e.g. `http://localhost:8000`). When unset,
/// every test early-returns with a skip-print so default `cargo test` stays green.
fn should_run() -> Option<String> {
    std::env::var("DYNAMODB_LOCAL_ENDPOINT").ok()
}

/// The single PK/SK test table all round-trips share.
const TEST_TABLE: &str = "edgequake-test-workspaces";

/// Build a DynamoDB client pointed at the local endpoint with dummy test creds.
///
/// Hermetic: constructs only an `aws_sdk_dynamodb::Client`.
async fn local_client(endpoint: &str) -> Client {
    Client::new(&local_sdk_config(endpoint).await)
}

/// Shared SDK config for the local endpoint (dummy creds) — also the base for the
/// fault-injecting client in the delete tests.
async fn local_sdk_config(endpoint: &str) -> aws_config::SdkConfig {
    let creds = Credentials::new("test", "test", None, None, "dynamodb-local-test");
    aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region("us-east-1")
        .endpoint_url(endpoint)
        .credentials_provider(creds)
        .load()
        .await
}

/// Ensure the single PK/SK test table exists and is ACTIVE before use.
///
/// Review edit H: tolerates a parallel-create race (treats `ResourceInUseException`
/// from CreateTable as "already exists, fall through") and waits for the table to
/// reach `TableStatus::Active` via a bounded DescribeTable poll, so concurrent test
/// binaries do not flake.
async fn ensure_table_active(client: &Client) {
    // Attempt CreateTable; tolerate ResourceInUseException (already created by a
    // sibling test binary / previous run).
    let create = client
        .create_table()
        .table_name(TEST_TABLE)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("PK")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("SK")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("PK")
                .key_type(KeyType::Hash)
                .build()
                .unwrap(),
        )
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("SK")
                .key_type(KeyType::Range)
                .build()
                .unwrap(),
        )
        .send()
        .await;

    if let Err(e) = create {
        let msg = format!("{:?}", e);
        // ResourceInUseException => table already exists; fall through to the
        // DescribeTable-until-ACTIVE wait. Any other error is fatal.
        if !msg.contains("ResourceInUse") {
            panic!("CreateTable failed (and not ResourceInUse): {}", msg);
        }
    }

    // DescribeTable poll until ACTIVE (bounded retries with a short sleep).
    for attempt in 0..30 {
        let desc = client
            .describe_table()
            .table_name(TEST_TABLE)
            .send()
            .await
            .expect("DescribeTable failed");
        let status = desc
            .table
            .and_then(|t| t.table_status)
            .unwrap_or(TableStatus::Creating);
        if status == TableStatus::Active {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if attempt == 29 {
            panic!("Test table never reached ACTIVE (last status: {:?})", status);
        }
    }
}

/// Build a Tenant fixture with deterministic-per-run unique slug/id.
fn fresh_tenant(run: &str) -> Tenant {
    Tenant::new(format!("Test Tenant {}", run), format!("test-{}", run))
        .with_embedding_config("text-embedding-3-small", "openai", 1536)
        .with_llm_config("gpt-4o-mini", "openai")
}

/// Round-trip (1): `create_tenant` then `list_tenants` returns the created tenant.
///
/// Also exercises the consistent_read path — the read must see the just-written
/// tenant immediately.
#[tokio::test]
async fn ws_dynamo_roundtrip_tenant_list() {
    let Some(endpoint) = should_run() else {
        println!("Skipping — set DYNAMODB_LOCAL_ENDPOINT to run");
        return;
    };
    let client = local_client(&endpoint).await;
    ensure_table_active(&client).await;
    let service = DynamoWorkspaceService::new(
        DynamoWorkspaceConfig {
            table_name: TEST_TABLE.to_string(),
        },
        client,
    );

    let run = Uuid::new_v4().simple().to_string();
    let tenant = fresh_tenant(&run);
    let tenant_id = tenant.tenant_id;
    service.create_tenant(tenant).await.expect("create_tenant");

    let tenants = service.list_tenants(1000, 0).await.expect("list_tenants");
    assert!(
        tenants.iter().any(|t| t.tenant_id == tenant_id),
        "list_tenants must return the just-created tenant (consistent read)"
    );
}

/// Round-trip (2): `create_workspace` then `get_workspace(workspace_id)` returns
/// it in a single GetItem (no tenant arg — Pitfall 5).
#[tokio::test]
async fn ws_dynamo_roundtrip_get_workspace_by_id() {
    let Some(endpoint) = should_run() else {
        println!("Skipping — set DYNAMODB_LOCAL_ENDPOINT to run");
        return;
    };
    let client = local_client(&endpoint).await;
    ensure_table_active(&client).await;
    let service = DynamoWorkspaceService::new(
        DynamoWorkspaceConfig {
            table_name: TEST_TABLE.to_string(),
        },
        client,
    );

    let run = Uuid::new_v4().simple().to_string();
    let tenant = fresh_tenant(&run);
    let tenant_id = tenant.tenant_id;
    service.create_tenant(tenant).await.expect("create_tenant");

    let request = CreateWorkspaceRequest {
        name: format!("KB {}", run),
        slug: Some(format!("kb-{}", run)),
        description: Some("Round-trip KB".to_string()),
        max_documents: Some(1000),
        ..Default::default()
    };
    let created = service
        .create_workspace(tenant_id, request)
        .await
        .expect("create_workspace");

    let fetched = service
        .get_workspace(created.workspace_id)
        .await
        .expect("get_workspace")
        .expect("workspace must exist after create");
    assert_eq!(fetched.workspace_id, created.workspace_id);
    assert_eq!(fetched.tenant_id, tenant_id);
    assert_eq!(fetched.slug, created.slug);
}

/// Round-trip (3): `get_workspace_by_slug(tenant_id, slug)` returns the workspace
/// via the two-hop WSBYSLUG -> WS#id lookup.
#[tokio::test]
async fn ws_dynamo_roundtrip_get_workspace_by_slug() {
    let Some(endpoint) = should_run() else {
        println!("Skipping — set DYNAMODB_LOCAL_ENDPOINT to run");
        return;
    };
    let client = local_client(&endpoint).await;
    ensure_table_active(&client).await;
    let service = DynamoWorkspaceService::new(
        DynamoWorkspaceConfig {
            table_name: TEST_TABLE.to_string(),
        },
        client,
    );

    let run = Uuid::new_v4().simple().to_string();
    let tenant = fresh_tenant(&run);
    let tenant_id = tenant.tenant_id;
    service.create_tenant(tenant).await.expect("create_tenant");

    let slug = format!("kb-slug-{}", run);
    let request = CreateWorkspaceRequest {
        name: format!("KB Slug {}", run),
        slug: Some(slug.clone()),
        ..Default::default()
    };
    let created = service
        .create_workspace(tenant_id, request)
        .await
        .expect("create_workspace");

    let by_slug = service
        .get_workspace_by_slug(tenant_id, &slug)
        .await
        .expect("get_workspace_by_slug")
        .expect("workspace must be found by slug");
    assert_eq!(by_slug.workspace_id, created.workspace_id);
    assert_eq!(by_slug.slug, slug);

    // Duplicate-slug create must fail cleanly (conditional attribute_not_exists).
    let dup = CreateWorkspaceRequest {
        name: format!("Dup {}", run),
        slug: Some(slug.clone()),
        ..Default::default()
    };
    let dup_result = service.create_workspace(tenant_id, dup).await;
    assert!(
        dup_result.is_err(),
        "duplicate slug create must fail (conditional put), not overwrite"
    );
}

// ---------------------------------------------------------------------------
// delete_workspace regression tests
//
// Bug (debug session workspace-delete-wslist-orphan): `delete_workspace` used to be
// a no-op stub returning `Ok(())`, so the API cascade reported success while the
// `WS#{id}/META`, `WSLIST#{tenant}/{id}` and `WSBYSLUG#{tenant}/{slug}` rows stayed
// behind and kept counting toward the tenant `max_workspaces` cap.
//
// Oracle: SPECIFIED — the `WorkspaceService::delete_workspace` contract ("Delete a
// workspace and all its data") plus the documented table design in
// `dynamodb_workspace.rs` (three rows per workspace). The raw-row assertions below
// read the table directly (not through the service) so they cannot be satisfied by a
// service-level read that merely hides the row.
// ---------------------------------------------------------------------------

/// Build the service plus a raw client handle on the same table.
async fn service_and_client(endpoint: &str) -> (DynamoWorkspaceService, Client) {
    let client = local_client(endpoint).await;
    ensure_table_active(&client).await;
    let service = DynamoWorkspaceService::new(
        DynamoWorkspaceConfig {
            table_name: TEST_TABLE.to_string(),
        },
        client.clone(),
    );
    (service, client)
}

/// Strongly-consistent raw existence check for one `PK`/`SK` row.
async fn row_exists(client: &Client, pk: &str, sk: &str) -> bool {
    client
        .get_item()
        .table_name(TEST_TABLE)
        .key("PK", AttributeValue::S(pk.to_string()))
        .key("SK", AttributeValue::S(sk.to_string()))
        .consistent_read(true)
        .send()
        .await
        .expect("raw GetItem")
        .item
        .is_some()
}

/// Raw DeleteItem used to simulate a delete that crashed part-way through.
async fn raw_delete_row(client: &Client, pk: &str, sk: &str) {
    client
        .delete_item()
        .table_name(TEST_TABLE)
        .key("PK", AttributeValue::S(pk.to_string()))
        .key("SK", AttributeValue::S(sk.to_string()))
        .send()
        .await
        .expect("raw DeleteItem");
}

/// The three raw `(PK, SK)` rows a workspace owns (documented table design).
fn workspace_rows(tenant_id: Uuid, workspace_id: Uuid, slug: &str) -> [(String, String); 3] {
    [
        (format!("WS#{}", workspace_id), "META".to_string()),
        (format!("WSLIST#{}", tenant_id), workspace_id.to_string()),
        (format!("WSBYSLUG#{}", tenant_id), slug.to_string()),
    ]
}

/// Assert that every raw row of the workspace is present (`true`) or absent (`false`).
async fn assert_rows(
    client: &Client,
    tenant_id: Uuid,
    workspace_id: Uuid,
    slug: &str,
    expect_present: bool,
    context: &str,
) {
    for (pk, sk) in workspace_rows(tenant_id, workspace_id, slug) {
        assert_eq!(
            row_exists(client, &pk, &sk).await,
            expect_present,
            "{}: row {}/{} presence mismatch (expected present={})",
            context,
            pk,
            sk,
            expect_present
        );
    }
}

fn ws_request(run: &str, tag: &str) -> CreateWorkspaceRequest {
    CreateWorkspaceRequest {
        name: format!("KB {} {}", tag, run),
        slug: Some(format!("kb-{}-{}", tag, run)),
        ..Default::default()
    }
}

fn is_cap_error<T: std::fmt::Debug>(result: &edgequake_core::error::Result<T>) -> bool {
    matches!(result, Err(e) if e.to_string().contains("maximum workspace limit"))
}

/// Core regression: a successful `delete_workspace` removes ALL THREE rows and frees
/// both the cap slot and the slug. Reproduces the reported "10 WSLIST rows, 7 live"
/// state at cap=1 scale.
#[tokio::test]
async fn ws_dynamo_delete_workspace_removes_all_rows_and_frees_cap_and_slug() {
    let Some(endpoint) = should_run() else {
        println!("Skipping — set DYNAMODB_LOCAL_ENDPOINT to run");
        return;
    };
    let (service, client) = service_and_client(&endpoint).await;

    let run = Uuid::new_v4().simple().to_string();
    let mut tenant = fresh_tenant(&run);
    tenant.max_workspaces = 1;
    let tenant_id = tenant.tenant_id;
    service.create_tenant(tenant).await.expect("create_tenant");

    let a_req = ws_request(&run, "a");
    let a_slug = a_req.slug.clone().unwrap();
    let a = service
        .create_workspace(tenant_id, a_req.clone())
        .await
        .expect("create A");
    assert_rows(
        &client,
        tenant_id,
        a.workspace_id,
        &a_slug,
        true,
        "after create",
    )
    .await;

    // Precondition: the cap really is full (proves the cap mechanism is live, so the
    // post-delete create below is meaningful rather than vacuous).
    let blocked = service
        .create_workspace(tenant_id, ws_request(&run, "b"))
        .await;
    assert!(
        is_cap_error(&blocked),
        "cap=1 must block 2nd workspace: {:?}",
        blocked
    );

    service
        .delete_workspace(a.workspace_id)
        .await
        .expect("delete_workspace must succeed");

    // Raw table: nothing of A may remain (this is the reported bug).
    assert_rows(
        &client,
        tenant_id,
        a.workspace_id,
        &a_slug,
        false,
        "after delete",
    )
    .await;

    // Service reads agree.
    assert!(service
        .get_workspace(a.workspace_id)
        .await
        .unwrap()
        .is_none());
    assert!(service
        .get_workspace_by_slug(tenant_id, &a_slug)
        .await
        .unwrap()
        .is_none());
    assert!(service.list_workspaces(tenant_id).await.unwrap().is_empty());

    // The cap slot AND the slug are free again: re-create with the SAME slug.
    let again = service
        .create_workspace(tenant_id, a_req)
        .await
        .expect("slot + slug must be reusable after delete");
    assert_ne!(again.workspace_id, a.workspace_id);
    assert_eq!(again.slug, a_slug);
}

/// Boundary neighbours around the cap (N-1 / N / N+1) and sibling isolation: deleting
/// one of two workspaces frees exactly one slot and leaves the sibling fully intact.
#[tokio::test]
async fn ws_dynamo_delete_workspace_cap_boundaries_and_sibling_isolation() {
    let Some(endpoint) = should_run() else {
        println!("Skipping — set DYNAMODB_LOCAL_ENDPOINT to run");
        return;
    };
    let (service, client) = service_and_client(&endpoint).await;

    let run = Uuid::new_v4().simple().to_string();
    let mut tenant = fresh_tenant(&run);
    tenant.max_workspaces = 2;
    let tenant_id = tenant.tenant_id;
    service.create_tenant(tenant).await.expect("create_tenant");

    let a_req = ws_request(&run, "a");
    let b_req = ws_request(&run, "b");
    let a_slug = a_req.slug.clone().unwrap();
    let b_slug = b_req.slug.clone().unwrap();
    let a = service.create_workspace(tenant_id, a_req).await.expect("A");
    let b = service.create_workspace(tenant_id, b_req).await.expect("B");

    // N: at the cap, a third is rejected.
    let at_cap = service
        .create_workspace(tenant_id, ws_request(&run, "c"))
        .await;
    assert!(is_cap_error(&at_cap), "at cap must reject: {:?}", at_cap);

    // Delete A only.
    service
        .delete_workspace(a.workspace_id)
        .await
        .expect("delete A");
    assert_rows(&client, tenant_id, a.workspace_id, &a_slug, false, "A gone").await;
    // Sibling B is untouched (all three rows + service reads).
    assert_rows(
        &client,
        tenant_id,
        b.workspace_id,
        &b_slug,
        true,
        "B intact",
    )
    .await;
    let listed = service.list_workspaces(tenant_id).await.unwrap();
    assert_eq!(listed.len(), 1, "exactly the sibling must remain");
    assert_eq!(listed[0].workspace_id, b.workspace_id);
    assert!(service
        .get_workspace_by_slug(tenant_id, &b_slug)
        .await
        .unwrap()
        .is_some());

    // N-1 -> N: exactly one slot is free.
    let c = service
        .create_workspace(tenant_id, ws_request(&run, "c"))
        .await
        .expect("one slot freed by the delete");
    // N+1: and only one.
    let over = service
        .create_workspace(tenant_id, ws_request(&run, "d"))
        .await;
    assert!(
        is_cap_error(&over),
        "only ONE slot may be freed: {:?}",
        over
    );

    // Empty: delete everything -> partition is empty.
    service
        .delete_workspace(b.workspace_id)
        .await
        .expect("delete B");
    service
        .delete_workspace(c.workspace_id)
        .await
        .expect("delete C");
    assert!(service.list_workspaces(tenant_id).await.unwrap().is_empty());
}

/// `delete_workspace` is idempotent: an unknown id and a repeated delete both succeed
/// (same contract as the in-memory and PostgreSQL implementations).
#[tokio::test]
async fn ws_dynamo_delete_workspace_is_idempotent() {
    let Some(endpoint) = should_run() else {
        println!("Skipping — set DYNAMODB_LOCAL_ENDPOINT to run");
        return;
    };
    let (service, client) = service_and_client(&endpoint).await;

    // Unknown id.
    service
        .delete_workspace(Uuid::new_v4())
        .await
        .expect("deleting an unknown workspace id is a no-op success");

    let run = Uuid::new_v4().simple().to_string();
    let tenant = fresh_tenant(&run);
    let tenant_id = tenant.tenant_id;
    service.create_tenant(tenant).await.expect("create_tenant");
    let req = ws_request(&run, "a");
    let slug = req.slug.clone().unwrap();
    let a = service.create_workspace(tenant_id, req).await.expect("A");

    service
        .delete_workspace(a.workspace_id)
        .await
        .expect("first delete");
    service
        .delete_workspace(a.workspace_id)
        .await
        .expect("second delete is a no-op success");
    assert_rows(
        &client,
        tenant_id,
        a.workspace_id,
        &slug,
        false,
        "after 2 deletes",
    )
    .await;
}

/// A delete that crashed part-way must be completable by simply retrying: META is the
/// LAST row removed, so a retry can still resolve the tenant id and slug.
#[tokio::test]
async fn ws_dynamo_delete_workspace_retry_completes_partial_delete() {
    let Some(endpoint) = should_run() else {
        println!("Skipping — set DYNAMODB_LOCAL_ENDPOINT to run");
        return;
    };
    let (service, client) = service_and_client(&endpoint).await;

    let run = Uuid::new_v4().simple().to_string();
    let tenant = fresh_tenant(&run);
    let tenant_id = tenant.tenant_id;
    service.create_tenant(tenant).await.expect("create_tenant");

    // Partial state 1: only the WSLIST row was removed before the "crash".
    let req1 = ws_request(&run, "p1");
    let slug1 = req1.slug.clone().unwrap();
    let w1 = service.create_workspace(tenant_id, req1).await.expect("p1");
    raw_delete_row(
        &client,
        &format!("WSLIST#{}", tenant_id),
        &w1.workspace_id.to_string(),
    )
    .await;
    service
        .delete_workspace(w1.workspace_id)
        .await
        .expect("retry p1");
    assert_rows(
        &client,
        tenant_id,
        w1.workspace_id,
        &slug1,
        false,
        "retry p1",
    )
    .await;

    // Partial state 2: WSLIST and WSBYSLUG removed, only META left.
    let req2 = ws_request(&run, "p2");
    let slug2 = req2.slug.clone().unwrap();
    let w2 = service.create_workspace(tenant_id, req2).await.expect("p2");
    raw_delete_row(
        &client,
        &format!("WSLIST#{}", tenant_id),
        &w2.workspace_id.to_string(),
    )
    .await;
    raw_delete_row(&client, &format!("WSBYSLUG#{}", tenant_id), &slug2).await;
    service
        .delete_workspace(w2.workspace_id)
        .await
        .expect("retry p2");
    assert_rows(
        &client,
        tenant_id,
        w2.workspace_id,
        &slug2,
        false,
        "retry p2",
    )
    .await;
}

/// `delete_workspace(id)` must never free a slug claim that belongs to a DIFFERENT
/// workspace (e.g. an inconsistent index row): the slug-index delete is conditional on
/// the row pointing at THIS workspace.
#[tokio::test]
async fn ws_dynamo_delete_workspace_does_not_free_foreign_slug_claim() {
    let Some(endpoint) = should_run() else {
        println!("Skipping — set DYNAMODB_LOCAL_ENDPOINT to run");
        return;
    };
    let (service, client) = service_and_client(&endpoint).await;

    let run = Uuid::new_v4().simple().to_string();
    let tenant = fresh_tenant(&run);
    let tenant_id = tenant.tenant_id;
    service.create_tenant(tenant).await.expect("create_tenant");

    let req = ws_request(&run, "a");
    let slug = req.slug.clone().unwrap();
    let a = service.create_workspace(tenant_id, req).await.expect("A");

    // Re-point A's slug index at some other workspace id.
    let other = Uuid::new_v4();
    client
        .put_item()
        .table_name(TEST_TABLE)
        .item("PK", AttributeValue::S(format!("WSBYSLUG#{}", tenant_id)))
        .item("SK", AttributeValue::S(slug.clone()))
        .item("workspace_id", AttributeValue::S(other.to_string()))
        .send()
        .await
        .expect("re-point slug index");

    service
        .delete_workspace(a.workspace_id)
        .await
        .expect("delete A");

    // A's own rows are gone...
    assert!(!row_exists(&client, &format!("WS#{}", a.workspace_id), "META").await);
    assert!(
        !row_exists(
            &client,
            &format!("WSLIST#{}", tenant_id),
            &a.workspace_id.to_string()
        )
        .await
    );
    // ...but the foreign slug claim survives.
    assert!(
        row_exists(&client, &format!("WSBYSLUG#{}", tenant_id), &slug).await,
        "a slug index owned by another workspace must NOT be deleted"
    );
}

// ---------------------------------------------------------------------------
// Fault injection: storage errors must SURFACE and the step order must keep a
// failed delete retryable.
// ---------------------------------------------------------------------------

/// SDK interceptor that fails every `DeleteItem` whose partition key starts with the
/// given prefix — simulates a missing `dynamodb:DeleteItem` grant / throttling for ONE
/// row type while every other call (reads, other deletes) behaves normally.
#[derive(Debug)]
struct FailDeleteWithPkPrefix(&'static str);

impl aws_smithy_runtime_api::client::interceptors::Intercept for FailDeleteWithPkPrefix {
    fn name(&self) -> &'static str {
        "FailDeleteWithPkPrefix"
    }

    fn read_before_execution(
        &self,
        context: &aws_smithy_runtime_api::client::interceptors::context::BeforeSerializationInterceptorContextRef<'_>,
        _cfg: &mut aws_smithy_types::config_bag::ConfigBag,
    ) -> Result<(), aws_smithy_runtime_api::box_error::BoxError> {
        if let Some(input) = context
            .input()
            .downcast_ref::<aws_sdk_dynamodb::operation::delete_item::DeleteItemInput>(
        ) {
            let pk = input
                .key()
                .and_then(|k| k.get("PK"))
                .and_then(|v| v.as_s().ok());
            if pk.is_some_and(|s| s.starts_with(self.0)) {
                return Err("injected DeleteItem failure".into());
            }
        }
        Ok(())
    }
}

/// For each of the three delete steps: when that step's `DeleteItem` fails, (1) the error
/// is RETURNED (a delete that did not happen never reports success), (2) exactly the
/// rows of the EARLIER steps are gone — proving the order WSLIST -> WSBYSLUG -> META and
/// that META is the last survivor — and (3) a plain retry then completes the delete.
#[tokio::test]
async fn ws_dynamo_delete_workspace_failure_surfaces_keeps_order_and_retry_completes() {
    let Some(endpoint) = should_run() else {
        println!("Skipping — set DYNAMODB_LOCAL_ENDPOINT to run");
        return;
    };
    let (service, client) = service_and_client(&endpoint).await;
    let base_conf = local_sdk_config(&endpoint).await;

    let run = Uuid::new_v4().simple().to_string();
    let tenant = fresh_tenant(&run);
    let tenant_id = tenant.tenant_id;
    service.create_tenant(tenant).await.expect("create_tenant");

    // (failing PK prefix, expected presence of [META, WSLIST, WSBYSLUG] afterwards)
    let cases: [(&'static str, [bool; 3]); 3] = [
        // WSLIST step fails first -> nothing was deleted yet.
        ("WSLIST#", [true, true, true]),
        // slug step fails -> WSLIST already gone.
        ("WSBYSLUG#", [true, false, true]),
        // META step fails (last) -> WSLIST and slug already gone, META survives.
        ("WS#", [true, false, false]),
    ];

    for (prefix, expected) in cases {
        let req = ws_request(&run, &prefix.trim_end_matches('#').to_lowercase());
        let slug = req.slug.clone().unwrap();
        let ws = service
            .create_workspace(tenant_id, req)
            .await
            .expect("create");

        let failing_conf = aws_sdk_dynamodb::config::Builder::from(&base_conf)
            .interceptor(FailDeleteWithPkPrefix(prefix))
            .build();
        let failing_service = DynamoWorkspaceService::new(
            DynamoWorkspaceConfig {
                table_name: TEST_TABLE.to_string(),
            },
            Client::from_conf(failing_conf),
        );

        let result = failing_service.delete_workspace(ws.workspace_id).await;
        assert!(
            result.is_err(),
            "[{}] a failed DeleteItem must be returned, not swallowed (got {:?})",
            prefix,
            result
        );

        let rows = workspace_rows(tenant_id, ws.workspace_id, &slug);
        for (i, (pk, sk)) in rows.iter().enumerate() {
            assert_eq!(
                row_exists(&client, pk, sk).await,
                expected[i],
                "[{}] row {}/{} presence after the failed delete",
                prefix,
                pk,
                sk
            );
        }

        // Retry with a healthy client completes the job.
        service
            .delete_workspace(ws.workspace_id)
            .await
            .unwrap_or_else(|e| panic!("[{}] retry must succeed: {}", prefix, e));
        assert_rows(&client, tenant_id, ws.workspace_id, &slug, false, prefix).await;
    }
}
