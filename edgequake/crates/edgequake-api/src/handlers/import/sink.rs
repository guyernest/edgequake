//! Destination seam for the copy: the raw-docs bucket.

use std::sync::Arc;

use async_trait::async_trait;
use edgequake_storage_aws::RawDocsStorage;

/// Metadata an imported object carries, identical to a presigned browser upload.
pub struct PutMeta<'a> {
    /// The ENCODED relative path.
    pub filename: &'a str,
    pub sha256: &'a str,
    pub namespace: &'a str,
    pub content_type: Option<&'a str>,
}

/// Write access to the instance's raw-docs prefix.
#[async_trait]
pub trait ImportSink: Send + Sync {
    /// Whether `key` already exists (content-addressed dedup).
    async fn exists(&self, key: &str) -> Result<bool, String>;
    /// Store `bytes` at `key` with `meta`.
    async fn put(&self, key: &str, bytes: Vec<u8>, meta: PutMeta<'_>) -> Result<(), String>;
}

/// Production sink over [`RawDocsStorage`].
pub struct RawDocsSink(pub Arc<RawDocsStorage>);

#[async_trait]
impl ImportSink for RawDocsSink {
    async fn exists(&self, key: &str) -> Result<bool, String> {
        self.0.head_exists(key).await.map_err(|e| e.to_string())
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, meta: PutMeta<'_>) -> Result<(), String> {
        self.0
            .put_object_with_metadata(
                key,
                bytes,
                meta.filename,
                meta.sha256,
                meta.namespace,
                meta.content_type,
            )
            .await
            .map_err(|e| e.to_string())
    }
}
