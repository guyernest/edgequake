//! Read-only S3 source for the raw-docs import routes (phase 55.1.1).
//!
//! [`ImportSource`] is the injectable seam between the import handlers and S3: production
//! uses [`S3ImportSource`]; tests inject a fake (including one that stalls) so deadline,
//! timeout and byte-budget behaviour is exercised without a bucket.
//!
//! Every call [`S3ImportSource`] makes carries `ExpectedBucketOwner` (the Lambda's own
//! account id), so a bucket owned by another account is refused by S3 itself.

use async_trait::async_trait;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::Client as S3Client;
use aws_smithy_runtime_api::client::orchestrator::HttpResponse;
use bytes::Bytes;

/// One object returned by a listing page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedObject {
    /// Full object key.
    pub key: String,
    /// Size in bytes.
    pub size: u64,
    /// Last-modified timestamp, RFC 3339 (UTC), when S3 reported one.
    pub last_modified: Option<String>,
    /// Entity tag exactly as S3 returned it (quotes included).
    pub etag: Option<String>,
}

/// One page of a listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListPage {
    /// Objects on this page, in key order.
    pub objects: Vec<ListedObject>,
    /// Continuation token for the next page; `None` on the last page.
    pub next_token: Option<String>,
}

/// Why a source call failed. Variants map 1:1 to the import item/request codes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    /// The object does not exist (HTTP 404 / `NoSuchKey`).
    #[error("not found")]
    NotFound,
    /// Access denied, including an `ExpectedBucketOwner` mismatch (HTTP 403).
    #[error("access denied")]
    AccessDenied,
    /// The `If-Match` precondition failed (HTTP 412).
    #[error("precondition failed")]
    PreconditionFailed,
    /// S3 asked the caller to slow down (`SlowDown` / HTTP 503).
    #[error("slow down")]
    SlowDown,
    /// Any other failure; the string carries the S3 error code or a short description.
    #[error("{0}")]
    Other(String),
}

/// Streaming object body.
#[async_trait]
pub trait SourceBody: Send {
    /// Next chunk, or `Ok(None)` at end of stream.
    async fn next_chunk(&mut self) -> Result<Option<Bytes>, SourceError>;
}

/// A successful `GetObject`.
pub struct SourceObject {
    /// `Content-Length` declared by S3, when present.
    pub content_length: Option<u64>,
    /// The body, not yet read.
    pub body: Box<dyn SourceBody>,
}

/// Read access to an import location.
#[async_trait]
pub trait ImportSource: Send + Sync {
    /// List one page of `bucket` under `prefix`, resuming from `token`.
    async fn list_page(
        &self,
        bucket: &str,
        prefix: &str,
        token: Option<&str>,
        max_keys: u32,
    ) -> Result<ListPage, SourceError>;

    /// Start a `GetObject`, with `If-Match` when `if_match` is supplied.
    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        if_match: Option<&str>,
    ) -> Result<SourceObject, SourceError>;
}

/// Production [`ImportSource`] over the AWS SDK.
pub struct S3ImportSource {
    client: S3Client,
    account_id: String,
}

impl S3ImportSource {
    /// Build from the ambient AWS configuration and the owning account id
    /// (see [`resolve_account_id`]).
    pub async fn new(account_id: String) -> Self {
        let cfg = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
        Self {
            client: S3Client::new(&cfg),
            account_id,
        }
    }
}

/// The Lambda's own account id from `sts:GetCallerIdentity` (needs no IAM grant).
///
/// # Errors
///
/// A description of the STS failure, or of a response without an account.
pub async fn resolve_account_id() -> Result<String, String> {
    let cfg = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let sts = aws_sdk_sts::Client::new(&cfg);
    let out = sts
        .get_caller_identity()
        .send()
        .await
        .map_err(|e| format!("sts:GetCallerIdentity failed: {e}"))?;
    out.account()
        .filter(|a| !a.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "sts:GetCallerIdentity returned no account".to_string())
}

/// Map an SDK error to a [`SourceError`] by HTTP status, then by error code.
fn classify<E>(err: SdkError<E, HttpResponse>) -> SourceError
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    if let SdkError::ServiceError(svc) = &err {
        let status = svc.raw().status().as_u16();
        let code = svc.err().code().unwrap_or("");
        return match (status, code) {
            (404, _) | (_, "NoSuchKey") | (_, "NotFound") | (_, "NoSuchBucket") => {
                SourceError::NotFound
            }
            (412, _) | (_, "PreconditionFailed") => SourceError::PreconditionFailed,
            (403, _) | (_, "AccessDenied") => SourceError::AccessDenied,
            (503, _) | (_, "SlowDown") => SourceError::SlowDown,
            (_, "") => SourceError::Other(format!("HTTP {status}")),
            (_, c) => SourceError::Other(c.to_string()),
        };
    }
    SourceError::Other(err.to_string())
}

struct S3Body(aws_sdk_s3::primitives::ByteStream);

#[async_trait]
impl SourceBody for S3Body {
    async fn next_chunk(&mut self) -> Result<Option<Bytes>, SourceError> {
        match self.0.try_next().await {
            Ok(chunk) => Ok(chunk),
            Err(e) => Err(SourceError::Other(format!("body read: {e}"))),
        }
    }
}

#[async_trait]
impl ImportSource for S3ImportSource {
    async fn list_page(
        &self,
        bucket: &str,
        prefix: &str,
        token: Option<&str>,
        max_keys: u32,
    ) -> Result<ListPage, SourceError> {
        let mut req = self
            .client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .max_keys(max_keys.min(1000) as i32)
            .expected_bucket_owner(&self.account_id);
        if let Some(t) = token {
            req = req.continuation_token(t);
        }
        let out = req.send().await.map_err(classify)?;
        let objects = out
            .contents()
            .iter()
            .filter_map(|o| {
                Some(ListedObject {
                    key: o.key()?.to_string(),
                    size: o.size().unwrap_or(0).max(0) as u64,
                    last_modified: o
                        .last_modified()
                        .and_then(|t| t.fmt(aws_smithy_types::date_time::Format::DateTime).ok()),
                    etag: o.e_tag().map(str::to_string),
                })
            })
            .collect();
        let next_token = if out.is_truncated().unwrap_or(false) {
            out.next_continuation_token().map(str::to_string)
        } else {
            None
        };
        Ok(ListPage {
            objects,
            next_token,
        })
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        if_match: Option<&str>,
    ) -> Result<SourceObject, SourceError> {
        let mut req = self
            .client
            .get_object()
            .bucket(bucket)
            .key(key)
            .expected_bucket_owner(&self.account_id);
        if let Some(etag) = if_match {
            req = req.if_match(etag);
        }
        let out = req.send().await.map_err(classify)?;
        Ok(SourceObject {
            content_length: out.content_length().map(|n| n.max(0) as u64),
            body: Box::new(S3Body(out.body)),
        })
    }
}
