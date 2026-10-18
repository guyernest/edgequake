//! Test-only fakes for the S3 seams, including ones that stall.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use edgequake_storage_aws::import_source::{
    ImportSource, ListPage, SourceBody, SourceError, SourceObject,
};

use super::sink::{ImportSink, PutMeta};

/// A fake source object.
#[derive(Clone)]
pub struct FakeObject {
    pub etag: String,
    pub data: Vec<u8>,
    /// `Content-Length` to declare; `None` declares the real length.
    pub declared: Option<Option<u64>>,
    /// Delay before `get_object` answers.
    pub get_delay: Duration,
    /// Never answer `get_object`.
    pub stall_get: bool,
    /// Deliver the first chunk, then stall.
    pub stall_body: bool,
    /// Fail `get_object` with this error.
    pub error: Option<SourceError>,
}

impl FakeObject {
    pub fn new(data: &[u8]) -> Self {
        Self {
            etag: "\"e1\"".into(),
            data: data.to_vec(),
            declared: None,
            get_delay: Duration::ZERO,
            stall_get: false,
            stall_body: false,
            error: None,
        }
    }
}

#[derive(Default)]
pub struct FakeSource {
    pages: Mutex<VecDeque<ListPage>>,
    list_error: Option<SourceError>,
    list_stall: bool,
    objects: Mutex<HashMap<(String, String), FakeObject>>,
    /// `(bucket, prefix, token)` per `list_page`.
    pub list_calls: Mutex<Vec<(String, String, Option<String>)>>,
    /// `(bucket, key, if_match)` per `get_object`.
    pub get_calls: Mutex<Vec<(String, String, Option<String>)>>,
    in_flight: AtomicUsize,
    /// Highest number of `get_object` calls observed running at once.
    pub max_in_flight: AtomicUsize,
}

impl FakeSource {
    pub fn with_pages(pages: Vec<ListPage>) -> Self {
        Self {
            pages: Mutex::new(pages.into()),
            ..Self::default()
        }
    }

    pub fn failing_list(e: SourceError) -> Self {
        Self {
            list_error: Some(e),
            ..Self::default()
        }
    }

    pub fn stalled() -> Self {
        Self {
            list_stall: true,
            ..Self::default()
        }
    }

    pub fn put(&self, bucket: &str, key: &str, obj: FakeObject) {
        self.objects
            .lock()
            .unwrap()
            .insert((bucket.into(), key.into()), obj);
    }
}

struct FakeBody {
    chunks: VecDeque<Vec<u8>>,
    stall_after_first: bool,
    gave_first: bool,
}

#[async_trait]
impl SourceBody for FakeBody {
    async fn next_chunk(&mut self) -> Result<Option<Bytes>, SourceError> {
        if self.gave_first && self.stall_after_first {
            std::future::pending::<()>().await;
        }
        self.gave_first = true;
        Ok(self.chunks.pop_front().map(Bytes::from))
    }
}

#[async_trait]
impl ImportSource for FakeSource {
    async fn list_page(
        &self,
        bucket: &str,
        prefix: &str,
        token: Option<&str>,
        _max_keys: u32,
    ) -> Result<ListPage, SourceError> {
        self.list_calls.lock().unwrap().push((
            bucket.into(),
            prefix.into(),
            token.map(str::to_string),
        ));
        if self.list_stall {
            std::future::pending::<()>().await;
        }
        if let Some(e) = &self.list_error {
            return Err(e.clone());
        }
        Ok(self.pages.lock().unwrap().pop_front().unwrap_or_default())
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        if_match: Option<&str>,
    ) -> Result<SourceObject, SourceError> {
        self.get_calls.lock().unwrap().push((
            bucket.into(),
            key.into(),
            if_match.map(str::to_string),
        ));
        let obj = self
            .objects
            .lock()
            .unwrap()
            .get(&(bucket.to_string(), key.to_string()))
            .cloned()
            .ok_or(SourceError::NotFound)?;
        if obj.stall_get {
            std::future::pending::<()>().await;
        }
        if !obj.get_delay.is_zero() {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(obj.get_delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
        }
        if let Some(e) = obj.error {
            return Err(e);
        }
        if let Some(want) = if_match {
            if want != obj.etag {
                return Err(SourceError::PreconditionFailed);
            }
        }
        // Two chunks so streaming (and a stall after the first) is observable.
        let mid = obj.data.len() / 2;
        let (a, b) = obj.data.split_at(mid);
        let chunks: VecDeque<Vec<u8>> = [a, b]
            .iter()
            .filter(|c| !c.is_empty())
            .map(|c| c.to_vec())
            .collect();
        Ok(SourceObject {
            content_length: obj.declared.unwrap_or(Some(obj.data.len() as u64)),
            body: Box::new(FakeBody {
                chunks,
                stall_after_first: obj.stall_body,
                gave_first: false,
            }),
        })
    }
}

/// Written object, as the sink saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub bytes: Vec<u8>,
    pub filename: String,
    pub sha256: String,
    pub namespace: String,
    pub content_type: Option<String>,
}

#[derive(Default)]
pub struct FakeSink {
    pub existing: Mutex<HashSet<String>>,
    pub written: Mutex<HashMap<String, Written>>,
    pub exists_calls: Mutex<Vec<String>>,
    pub put_delay: Duration,
    pub fail_put: bool,
    pub stall_put: bool,
}

#[async_trait]
impl ImportSink for FakeSink {
    async fn exists(&self, key: &str) -> Result<bool, String> {
        self.exists_calls.lock().unwrap().push(key.to_string());
        Ok(self.existing.lock().unwrap().contains(key)
            || self.written.lock().unwrap().contains_key(key))
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, meta: PutMeta<'_>) -> Result<(), String> {
        if self.stall_put {
            std::future::pending::<()>().await;
        }
        if !self.put_delay.is_zero() {
            tokio::time::sleep(self.put_delay).await;
        }
        if self.fail_put {
            return Err("boom".into());
        }
        self.written.lock().unwrap().insert(
            key.to_string(),
            Written {
                bytes,
                filename: meta.filename.into(),
                sha256: meta.sha256.into(),
                namespace: meta.namespace.into(),
                content_type: meta.content_type.map(str::to_string),
            },
        );
        Ok(())
    }
}
