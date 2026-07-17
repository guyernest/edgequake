//! Namespace-scoped DynamoDB KV factory (Phase 40 Plan 01, Task 2).
//!
//! Given a shared `aws_sdk_dynamodb::Client` plus a KV table name, produces a
//! per-namespace [`DynamoKVStorage`] instance (DynamoDB partition = the namespace
//! slug) via [`KvNamespaceRegistry::get_or_create`], cached by namespace string.
//!
//! ## Why this exists
//!
//! The admin ingestion Lambda's `new_dynamodb` constructor wires a SINGLE
//! app-global `DynamoKVStorage` whose partition is the literal string `"default"` —
//! every workspace's documents/chunks land in the same shared partition, one the
//! live query side (which reads under the REAL namespace slug) never scans. This
//! factory produces a per-namespace handle instead, so a caller with the real
//! workspace slug in hand (the API layer, per-operation) can obtain a KV store
//! scoped to that slug's own partition.

use std::collections::HashMap;
use std::sync::Arc;

use aws_sdk_dynamodb::Client as DynamoDbClient;
use tokio::sync::RwLock;

use crate::dynamodb_kv::{DynamoKVConfig, DynamoKVStorage};

/// Factory/registry producing namespace-scoped [`DynamoKVStorage`] instances.
///
/// Each namespace (workspace slug) gets its own `DynamoKVStorage` handle whose
/// `DynamoKVConfig.namespace` — the DynamoDB PARTITION-KEY value — is that slug,
/// so documents/chunks written for one workspace never land in another
/// workspace's partition, and never in the app-global `"default"` partition.
pub struct KvNamespaceRegistry {
    table_name: String,
    client: DynamoDbClient,
    instances: RwLock<HashMap<String, Arc<DynamoKVStorage>>>,
}

impl KvNamespaceRegistry {
    /// Construct from the KV table name plus a shared, pre-built DynamoDB client.
    pub fn new(table_name: String, client: DynamoDbClient) -> Self {
        Self {
            table_name,
            client,
            instances: RwLock::new(HashMap::new()),
        }
    }

    /// Get or create the [`DynamoKVStorage`] for a given namespace (workspace slug).
    ///
    /// Cached by namespace string — a repeat call for the same namespace returns
    /// the SAME handle (avoids re-allocating the wrapper on every call).
    pub async fn get_or_create(&self, namespace: &str) -> Arc<DynamoKVStorage> {
        {
            let instances = self.instances.read().await;
            if let Some(storage) = instances.get(namespace) {
                return Arc::clone(storage);
            }
        }

        let mut instances = self.instances.write().await;
        if let Some(storage) = instances.get(namespace) {
            return Arc::clone(storage);
        }

        let storage = Arc::new(DynamoKVStorage::new_with_client(
            DynamoKVConfig::new(self.table_name.clone(), namespace.to_string()),
            self.client.clone(),
        ));
        instances.insert(namespace.to_string(), Arc::clone(&storage));

        tracing::debug!(
            namespace = namespace,
            table = %self.table_name,
            "Created namespace-scoped DynamoDB KV storage"
        );

        storage
    }

    /// Number of cached namespace-scoped KV handles (observability/test helper).
    pub async fn cached_namespace_count(&self) -> usize {
        self.instances.read().await.len()
    }
}

impl std::fmt::Debug for KvNamespaceRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KvNamespaceRegistry")
            .field("table_name", &self.table_name)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edgequake_storage::KVStorage;

    /// Build a DynamoDB client with explicit dummy credentials — no credential-chain
    /// resolution (IMDS/env/files) is attempted, and no network call is made unless a
    /// client method is actually invoked.
    fn test_client() -> DynamoDbClient {
        let config = aws_sdk_dynamodb::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_sdk_dynamodb::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_dynamodb::config::Credentials::new(
                "test-access-key",
                "test-secret-key",
                None,
                None,
                "test",
            ))
            .build();
        DynamoDbClient::from_conf(config)
    }

    #[tokio::test]
    async fn test_get_or_create_partitions_by_namespace_no_cross_namespace_collision() {
        let registry = KvNamespaceRegistry::new("pmcp-graphrag-kv".to_string(), test_client());

        let acme = registry.get_or_create("acme").await;
        let beta = registry.get_or_create("beta").await;

        assert_eq!(acme.namespace(), "acme");
        assert_eq!(beta.namespace(), "beta");
        assert_ne!(acme.namespace(), beta.namespace());
    }

    #[tokio::test]
    async fn test_get_or_create_caches_per_namespace() {
        let registry = KvNamespaceRegistry::new("pmcp-graphrag-kv".to_string(), test_client());

        let first = registry.get_or_create("acme").await;
        let second = registry.get_or_create("acme").await;

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(registry.cached_namespace_count().await, 1);
    }

    #[tokio::test]
    async fn test_get_or_create_never_defaults_to_the_literal_default_partition() {
        let registry = KvNamespaceRegistry::new("pmcp-graphrag-kv".to_string(), test_client());

        let acme = registry.get_or_create("acme").await;
        assert_ne!(acme.namespace(), "default");
    }
}
