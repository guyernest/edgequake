//! S3 Vectors-backed [`WorkspaceVectorRegistry`] (Phase 40 Plan 01, Task 1).
//!
//! Replaces the in-memory `MemoryWorkspaceVectorRegistry` the admin ingestion Lambda
//! wires today (`edgequake-api::state::new_dynamodb`) — every ingested vector was held
//! only in process memory and lost on the next Lambda cold start. This registry persists
//! per-workspace vectors durably via [`S3VectorsStorage`], the same backend the live
//! query side already uses.
//!
//! ## Index naming (cross-repo naming contract)
//!
//! The S3 Vectors index name is derived from the caller-supplied
//! `WorkspaceVectorConfig.namespace` — the REAL workspace slug, resolved by the API
//! layer before calling this registry — as `{namespace}-embeddings`. This is the exact
//! convention the live query side already relies on (`{namespace}-embeddings`, one index
//! per namespace). This registry does NOT resolve any workspace record itself: doing so
//! from inside this crate would introduce a dependency cycle between the storage layer
//! and the layer that owns workspace lookups, so slug resolution stays entirely in the
//! caller (the API layer).
//!
//! ## Caching strategy
//!
//! One [`S3VectorsStorage`] handle is cached per workspace UUID — mirroring
//! `MemoryWorkspaceVectorRegistry`'s cache-by-UUID strategy exactly, so the
//! `WorkspaceVectorRegistry` trait needs no redesign.

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use uuid::Uuid;

use edgequake_storage::error::Result as StorageResult;
use edgequake_storage::traits::{VectorStorage, WorkspaceVectorConfig, WorkspaceVectorRegistry};

use crate::error::AwsStorageError;
use crate::s3_vectors::{S3VectorsConfig, S3VectorsStorage};

/// Environment variable carrying the dedicated S3 Vectors bucket name.
///
/// S3 Vectors buckets are a distinct AWS service/resource from a plain S3 bucket used
/// for raw document storage — this registry deliberately reads ONLY this variable and
/// never substitutes a different, general-purpose bucket when it is absent.
pub const VECTOR_BUCKET_ENV: &str = "VECTOR_BUCKET";

/// Resolve the S3 Vectors bucket name given an environment-lookup function.
///
/// Fails closed (returns an error) if the resolved value is missing or blank. The
/// lookup function is injected so this resolution logic is unit-testable without
/// mutating real process environment variables.
pub fn resolve_vector_bucket_name(
    get_env: impl Fn(&str) -> Option<String>,
) -> crate::error::Result<String> {
    match get_env(VECTOR_BUCKET_ENV) {
        Some(v) if !v.trim().is_empty() => Ok(v),
        _ => Err(AwsStorageError::InvalidConfig(format!(
            "{VECTOR_BUCKET_ENV} environment variable is not set (or blank). S3 Vectors \
             storage requires its own dedicated vector-storage bucket; this deliberately \
             does not substitute any other, general-purpose bucket when it is absent."
        ))),
    }
}

/// Resolve the S3 Vectors bucket name from the real process environment.
pub fn resolve_vector_bucket_from_env() -> crate::error::Result<String> {
    resolve_vector_bucket_name(|key| std::env::var(key).ok())
}

/// Derive the S3 Vectors index name for a given namespace slug.
///
/// Cross-repo naming contract: one S3 Vectors index per namespace, named
/// `{namespace}-embeddings` — matches the convention the live query side already uses.
fn derive_index_name(namespace: &str) -> String {
    format!("{namespace}-embeddings")
}

/// Build the [`S3VectorsConfig`] for a given workspace config. Pure (no I/O) so the
/// index-name/namespace/dimension derivation can be unit-tested independently of any
/// AWS call.
fn build_s3_vectors_config(
    vector_bucket_name: &str,
    config: &WorkspaceVectorConfig,
) -> S3VectorsConfig {
    S3VectorsConfig {
        vector_bucket_name: vector_bucket_name.to_string(),
        index_name: derive_index_name(&config.namespace),
        dimension: config.dimension,
        namespace: config.namespace.clone(),
    }
}

/// S3 Vectors-backed [`WorkspaceVectorRegistry`].
///
/// Persists per-workspace vectors durably (survives a Lambda cold start) instead of
/// holding them only in process memory. Caches one [`S3VectorsStorage`] handle per
/// workspace UUID.
pub struct S3WorkspaceVectorRegistry {
    vector_bucket_name: String,
    client: aws_sdk_s3vectors::Client,
    instances: RwLock<HashMap<Uuid, Arc<dyn VectorStorage>>>,
    default_storage: Arc<dyn VectorStorage>,
}

impl S3WorkspaceVectorRegistry {
    /// Construct with an explicit bucket name and a pre-built S3 Vectors client.
    ///
    /// `default_dimension` seeds the registry's `default_storage()` fallback handle
    /// (constructed eagerly, synchronously — no AWS call is made until that handle is
    /// actually used).
    pub fn new_with_client(
        vector_bucket_name: String,
        client: aws_sdk_s3vectors::Client,
        default_dimension: usize,
    ) -> Self {
        let default_storage: Arc<dyn VectorStorage> =
            Arc::new(S3VectorsStorage::new_with_client(
                S3VectorsConfig {
                    vector_bucket_name: vector_bucket_name.clone(),
                    index_name: derive_index_name("default"),
                    dimension: default_dimension,
                    namespace: "default".to_string(),
                },
                client.clone(),
            ));

        Self {
            vector_bucket_name,
            client,
            instances: RwLock::new(HashMap::new()),
            default_storage,
        }
    }

    /// Construct from the ambient AWS config plus the `VECTOR_BUCKET` env var.
    ///
    /// Fails closed if `VECTOR_BUCKET` is unset/blank.
    pub async fn from_env(default_dimension: usize) -> crate::error::Result<Self> {
        let vector_bucket_name = resolve_vector_bucket_from_env()?;
        let aws_config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
        let client = aws_sdk_s3vectors::Client::new(&aws_config);
        Ok(Self::new_with_client(vector_bucket_name, client, default_dimension))
    }
}

#[async_trait]
impl WorkspaceVectorRegistry for S3WorkspaceVectorRegistry {
    async fn get_or_create(
        &self,
        config: WorkspaceVectorConfig,
    ) -> StorageResult<Arc<dyn VectorStorage>> {
        // Check cache first (read lock) — mirrors MemoryWorkspaceVectorRegistry.
        {
            let instances = self.instances.read().await;
            if let Some(storage) = instances.get(&config.workspace_id) {
                return Ok(Arc::clone(storage));
            }
        }

        // Create new storage (write lock).
        let mut instances = self.instances.write().await;

        // Double-check after acquiring write lock.
        if let Some(storage) = instances.get(&config.workspace_id) {
            return Ok(Arc::clone(storage));
        }

        let s3_config = build_s3_vectors_config(&self.vector_bucket_name, &config);
        let index_name = s3_config.index_name.clone();

        let storage = S3VectorsStorage::new_with_client(s3_config, self.client.clone());
        storage.initialize().await?;
        let storage: Arc<dyn VectorStorage> = Arc::new(storage);

        instances.insert(config.workspace_id, Arc::clone(&storage));

        tracing::info!(
            workspace_id = %config.workspace_id,
            index_name = %index_name,
            dimension = config.dimension,
            "Created S3 Vectors-backed workspace vector storage"
        );

        Ok(storage)
    }

    async fn get(&self, workspace_id: &Uuid) -> Option<Arc<dyn VectorStorage>> {
        let instances = self.instances.read().await;
        instances.get(workspace_id).cloned()
    }

    async fn has_storage(&self, workspace_id: &Uuid) -> bool {
        let instances = self.instances.read().await;
        instances.contains_key(workspace_id)
    }

    async fn get_dimension(&self, workspace_id: &Uuid) -> Option<usize> {
        let instances = self.instances.read().await;
        instances.get(workspace_id).map(|s| s.dimension())
    }

    async fn list_workspaces(&self) -> Vec<Uuid> {
        let instances = self.instances.read().await;
        instances.keys().copied().collect()
    }

    async fn evict(&self, workspace_id: &Uuid) {
        let mut instances = self.instances.write().await;
        instances.remove(workspace_id);
    }

    async fn clear_cache(&self) {
        let mut instances = self.instances.write().await;
        instances.clear();
    }

    fn default_storage(&self) -> Arc<dyn VectorStorage> {
        Arc::clone(&self.default_storage)
    }
}

impl std::fmt::Debug for S3WorkspaceVectorRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3WorkspaceVectorRegistry")
            .field("vector_bucket_name", &self.vector_bucket_name)
            .finish()
    }
}

#[cfg(test)]
impl S3WorkspaceVectorRegistry {
    /// Test-only: seed the cache directly, bypassing any AWS call, so caching
    /// behavior (the "no duplicate construction" guarantee) can be unit-tested
    /// without live S3 Vectors credentials or network access.
    async fn seed_for_test(&self, workspace_id: Uuid, storage: Arc<dyn VectorStorage>) {
        self.instances.write().await.insert(workspace_id, storage);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edgequake_storage::MemoryVectorStorage;

    /// Build an S3 Vectors client with explicit dummy credentials — no credential-chain
    /// resolution (IMDS/env/files) is attempted, and no network call is made unless a
    /// client method is actually invoked.
    fn test_client() -> aws_sdk_s3vectors::Client {
        let config = aws_sdk_s3vectors::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_sdk_s3vectors::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3vectors::config::Credentials::new(
                "test-access-key",
                "test-secret-key",
                None,
                None,
                "test",
            ))
            .build();
        aws_sdk_s3vectors::Client::from_conf(config)
    }

    #[test]
    fn test_derives_index_name_from_namespace() {
        let config = WorkspaceVectorConfig::new(Uuid::new_v4(), 1536).with_namespace("acme");
        let s3_config = build_s3_vectors_config("my-vector-bucket", &config);

        assert_eq!(s3_config.index_name, "acme-embeddings");
        assert_eq!(s3_config.namespace, "acme");
        assert_eq!(s3_config.dimension, 1536);
        assert_eq!(s3_config.vector_bucket_name, "my-vector-bucket");
    }

    #[test]
    fn test_derives_index_name_for_different_namespaces_no_collision() {
        let acme = WorkspaceVectorConfig::new(Uuid::new_v4(), 1536).with_namespace("acme");
        let beta = WorkspaceVectorConfig::new(Uuid::new_v4(), 768).with_namespace("beta");

        let acme_config = build_s3_vectors_config("bucket", &acme);
        let beta_config = build_s3_vectors_config("bucket", &beta);

        assert_eq!(acme_config.index_name, "acme-embeddings");
        assert_eq!(beta_config.index_name, "beta-embeddings");
        assert_ne!(acme_config.index_name, beta_config.index_name);
    }

    #[tokio::test]
    async fn test_get_or_create_returns_cached_handle_without_reinitializing() {
        let registry =
            S3WorkspaceVectorRegistry::new_with_client("test-bucket".to_string(), test_client(), 1536);

        let workspace_id = Uuid::new_v4();
        let seeded: Arc<dyn VectorStorage> = Arc::new(MemoryVectorStorage::new("acme", 1536));
        registry
            .seed_for_test(workspace_id, Arc::clone(&seeded))
            .await;

        // A cache hit must return before any AWS call would be attempted — proving
        // "no duplicate S3 client construction" on a repeat get_or_create for the
        // same workspace UUID.
        let config = WorkspaceVectorConfig::new(workspace_id, 1536).with_namespace("acme");
        let result = registry.get_or_create(config).await.unwrap();
        assert!(Arc::ptr_eq(&result, &seeded));
    }

    #[tokio::test]
    async fn test_get_and_has_storage_reflect_cache_state() {
        let registry =
            S3WorkspaceVectorRegistry::new_with_client("test-bucket".to_string(), test_client(), 1536);

        let workspace_id = Uuid::new_v4();
        assert!(!registry.has_storage(&workspace_id).await);
        assert!(registry.get(&workspace_id).await.is_none());

        let seeded: Arc<dyn VectorStorage> = Arc::new(MemoryVectorStorage::new("acme", 1536));
        registry.seed_for_test(workspace_id, seeded).await;

        assert!(registry.has_storage(&workspace_id).await);
        assert!(registry.get(&workspace_id).await.is_some());
        assert_eq!(registry.get_dimension(&workspace_id).await, Some(1536));

        registry.evict(&workspace_id).await;
        assert!(!registry.has_storage(&workspace_id).await);
    }

    #[test]
    fn test_missing_vector_bucket_fails_closed() {
        let result = resolve_vector_bucket_name(|_| None);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        // The failure must reference the exact env var name it read, and must not
        // silently succeed by substituting a different bucket.
        assert!(err.contains(VECTOR_BUCKET_ENV));
    }

    #[test]
    fn test_blank_vector_bucket_fails_closed() {
        let result = resolve_vector_bucket_name(|_| Some("   ".to_string()));
        assert!(result.is_err());
    }

    #[test]
    fn test_present_vector_bucket_resolves() {
        let result = resolve_vector_bucket_name(|key| {
            if key == VECTOR_BUCKET_ENV {
                Some("my-real-bucket".to_string())
            } else {
                None
            }
        });
        assert_eq!(result.unwrap(), "my-real-bucket");
    }
}
