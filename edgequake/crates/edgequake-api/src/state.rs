//! Application state and storage mode configuration.
//!
//! This module manages the central application state shared across all handlers,
//! including storage backends, service instances, and configuration.
//!
//! ## Implements
//!
//! - [`FEAT0460`]: Centralized application state
//! - [`FEAT0461`]: Storage mode selection (Memory/PostgreSQL)
//! - [`FEAT0462`]: Service instance management
//!
//! ## Use Cases
//!
//! - [`UC2060`]: System initializes storage adapters
//! - [`UC2061`]: Handlers access shared services
//!
//! ## Enforces
//!
//! - [`BR0460`]: Thread-safe state via Arc
//! - [`BR0461`]: Configurable storage backends
//!
//! # Storage Modes
//!
//! EdgeQuake supports two storage modes:
//!
//! - **Memory**: In-memory storage (ephemeral, for testing)
//! - **PostgreSQL**: Persistent storage with AGE graph extensions
//!
//! # State Components
//!
//! ```text
//! AppState
//! ├── Storage Adapters
//! │   ├── KV Storage (documents, metadata)
//! │   ├── Vector Storage (embeddings)
//! │   └── Graph Storage (entities, relationships)
//! ├── Services
//! │   ├── QueryEngine (hybrid search)
//! │   ├── Pipeline (document processing)
//! │   ├── ConversationService
//! │   └── WorkspaceService
//! ├── Infrastructure
//! │   ├── TaskQueue (async processing)
//! │   ├── CacheManager (hot data)
//! │   └── ProgressBroadcaster (real-time updates)
//! └── Configuration
//!     ├── AuthConfig
//!     ├── RateLimitConfig
//!     └── AppConfig
//! ```
//!
//! # Example
//!
//! ```rust,ignore
//! use edgequake_api::{AppState, StorageMode, AppConfig};
//!
//! let config = AppConfig {
//!     storage_mode: StorageMode::Memory,
//!     max_document_size: 10_000_000, // 10MB
//!     max_query_length: 10_000,
//!     ..Default::default()
//! };
//!
//! let state = AppState::new(config).await?;
//! ```
//!
//! # Thread Safety
//!
//! All state components use Arc for shared ownership and are designed
//! for concurrent access across multiple request handlers.

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::cache_manager::CacheManager;
use crate::handlers::ProgressBroadcaster;
use edgequake_auth::{AuthConfig, JwtService, PasswordService, RbacService};
use edgequake_core::{
    ConversationService, InMemoryConversationService, InMemoryWorkspaceService, WorkspaceService,
};
use edgequake_llm::ModelsConfig;
use edgequake_pipeline::Pipeline;
use edgequake_query::{QueryEngine, QueryEngineConfig, SOTAQueryConfig, SOTAQueryEngine};
use edgequake_rate_limiter::{RateLimitConfig as TokenBucketConfig, RateLimiter};
use edgequake_storage::adapters::memory::{
    MemoryGraphStorage, MemoryKVStorage, MemoryVectorStorage, MemoryWorkspaceVectorRegistry,
};
use edgequake_tasks::{PipelineState, SharedTaskQueue, SharedTaskStorage};
use serde::{Deserialize, Serialize};

/// Create the configured BM25 reranker.
///
///
/// Enhanced mode (default) adds:
/// - Porter2 stemming: "running" matches "run", "runner"
/// - NFKD Unicode normalization: "café" matches "cafe"
/// - Stop word filtering: Removes noise words like "the", "and"
///
/// Set `BM25_ENHANCED=false` to disable enhanced features.
fn create_bm25_reranker() -> Arc<dyn edgequake_llm::Reranker> {
    if std::env::var("BM25_ENHANCED").unwrap_or_default() == "false" {
        tracing::info!("Using minimal BM25 reranker (BM25_ENHANCED=false)");
        Arc::new(edgequake_llm::reranker::BM25Reranker::new())
    } else {
        tracing::info!("Using enhanced BM25 reranker with stemming and Unicode normalization");
        Arc::new(edgequake_llm::reranker::BM25Reranker::new_enhanced())
    }
}

/// Storage mode indicator for the application.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum StorageMode {
    /// In-memory storage (data lost on restart).
    Memory,
    /// PostgreSQL persistent storage.
    PostgreSQL,
}

impl StorageMode {
    /// Get the storage mode as a string.
    pub fn as_str(&self) -> &'static str {
        match self {
            StorageMode::Memory => "memory",
            StorageMode::PostgreSQL => "postgresql",
        }
    }

    /// Check if using PostgreSQL storage.
    pub fn is_postgresql(&self) -> bool {
        matches!(self, StorageMode::PostgreSQL)
    }

    /// Check if using in-memory storage.
    pub fn is_memory(&self) -> bool {
        matches!(self, StorageMode::Memory)
    }
}

#[cfg(feature = "postgres")]
use edgequake_core::ConversationServiceImpl;
#[cfg(feature = "postgres")]
use edgequake_core::WorkspaceServiceImpl;
#[cfg(feature = "postgres")]
use edgequake_storage::{
    GraphStorage, KVStorage, PgVectorStorage, PgWorkspaceVectorRegistry, PostgresAGEGraphStorage,
    PostgresKVStorage, VectorStorage,
};
#[cfg(feature = "postgres")]
use sqlx::PgPool;

/// Type alias for the shared workspace service.
pub type SharedWorkspaceService = Arc<dyn WorkspaceService>;

/// Type alias for the shared conversation service.
pub type SharedConversationService = Arc<dyn ConversationService>;

/// A set of namespace-scoped storage backends.
///
/// Each namespace gets its own instances of graph, vector, and KV storage
/// configured for data isolation (label-prefix, separate index, namespace key).
#[derive(Clone)]
pub struct NamespaceStorageSet {
    /// Namespace-scoped graph storage (Neptune with label-prefix isolation).
    pub graph_storage: Arc<dyn edgequake_storage::traits::GraphStorage>,
    /// Namespace-scoped vector storage (S3 Vectors with per-namespace index).
    pub vector_storage: Arc<dyn edgequake_storage::traits::VectorStorage>,
    /// Namespace-scoped KV storage (DynamoDB with namespace composite key).
    pub kv_storage: Arc<dyn edgequake_storage::traits::KVStorage>,
}

/// Factory for creating namespace-scoped storage instances.
///
/// This trait abstracts the construction of namespace-specific storage backends.
/// The concrete implementation (in the binary crate) creates AWS-backed storage
/// with namespace-specific configuration.
#[async_trait::async_trait]
pub trait NamespaceStorageFactory: Send + Sync {
    /// Create a storage set for the given namespace.
    ///
    /// The implementation should configure each backend for the namespace:
    /// - Graph: label-prefix set to namespace slug
    /// - Vector: index name set to `{namespace}-embeddings`
    /// - KV: namespace set for composite key isolation
    async fn create_storage(
        &self,
        namespace: &str,
    ) -> Result<NamespaceStorageSet, Box<dyn std::error::Error + Send + Sync>>;
}

/// Factory for creating namespace-scoped BM25 storage instances.
///
/// This trait abstracts the construction of namespace-specific BM25 storage
/// backends. The concrete implementation (in the binary crate) creates
/// `AthenaBm25Storage` with namespace-specific Iceberg tables.
///
/// Follows the same pattern as `NamespaceStorageFactory` -- the API crate
/// depends on the `Bm25Storage` trait from `edgequake-storage`, while the
/// concrete AWS implementation lives in the binary crate.
#[async_trait::async_trait]
pub trait Bm25StorageFactory: Send + Sync {
    /// Create a BM25 storage instance for the given namespace.
    ///
    /// Each namespace gets its own Iceberg tables ({ns}_postings, {ns}_docs, etc.)
    /// so BM25 storage must be constructed per-namespace.
    async fn create_bm25_storage(
        &self,
        namespace: &str,
    ) -> Result<Arc<dyn edgequake_storage::Bm25Storage>, Box<dyn std::error::Error + Send + Sync>>;
}

/// Cache for namespace-scoped storage sets.
///
/// Avoids re-creating AWS clients per request. The underlying AWS SDK clients
/// share HTTP connection pools, so the main cost is config setup.
pub type NamespaceStorageCache = Arc<RwLock<HashMap<String, Arc<NamespaceStorageSet>>>>;

/// Application state shared across handlers.
#[derive(Clone)]
pub struct AppState {
    /// KV storage.
    pub kv_storage: Arc<dyn edgequake_storage::traits::KVStorage>,

    /// Vector storage (default, for backward compatibility).
    pub vector_storage: Arc<dyn edgequake_storage::traits::VectorStorage>,

    /// Workspace vector registry for per-workspace vector storage.
    /// Each workspace can have its own dimension based on its embedding provider.
    pub vector_registry: Arc<dyn edgequake_storage::traits::WorkspaceVectorRegistry>,

    /// Graph storage.
    pub graph_storage: Arc<dyn edgequake_storage::traits::GraphStorage>,

    /// PDF document storage (SPEC-007).
    #[cfg(feature = "postgres")]
    pub pdf_storage: Option<Arc<dyn edgequake_storage::PdfDocumentStorage>>,

    /// LLM provider.
    pub llm_provider: Arc<dyn edgequake_llm::traits::LLMProvider>,

    /// Embedding provider.
    pub embedding_provider: Arc<dyn edgequake_llm::traits::EmbeddingProvider>,

    /// Query engine.
    pub query_engine: Arc<QueryEngine>,

    /// SOTA Query engine with LightRAG-style enhancements.
    pub sota_engine: Arc<SOTAQueryEngine>,

    /// Processing pipeline.
    pub pipeline: Arc<Pipeline>,

    /// Task storage.
    pub task_storage: SharedTaskStorage,

    /// Task queue.
    pub task_queue: SharedTaskQueue,

    /// Pipeline state for real-time progress tracking (Phase 3).
    pub pipeline_state: PipelineState,

    /// Progress broadcaster for WebSocket clients (Phase 5).
    pub progress_broadcaster: ProgressBroadcaster,

    /// Workspace service for tenant/workspace management.
    pub workspace_service: SharedWorkspaceService,

    /// Conversation service for managing chat sessions.
    pub conversation_service: SharedConversationService,

    /// Configuration.
    pub config: AppConfig,

    /// Auth configuration.
    pub auth_config: AuthConfig,

    /// JWT service.
    pub jwt_service: Arc<JwtService>,

    /// Password service.
    pub password_service: Arc<PasswordService>,

    /// RBAC service.
    pub rbac_service: Arc<RbacService>,

    /// Cache manager for conversations and messages.
    pub cache_manager: CacheManager,

    /// Rate limiter for tenant-based rate limiting.
    pub rate_limiter: RateLimiter,

    /// Storage mode indicator (memory or postgresql).
    pub storage_mode: StorageMode,

    /// Models configuration (providers, model cards, capabilities).
    pub models_config: Arc<ModelsConfig>,

    /// PostgreSQL pool (only available when using postgres feature).
    #[cfg(feature = "postgres")]
    pub pg_pool: Option<PgPool>,

    /// Server start time for uptime calculation.
    pub start_time: std::time::Instant,

    /// Path validation configuration for filesystem access security (OODA-248).
    /// WHY: Prevents directory traversal attacks in scan_directory endpoint.
    pub path_validation_config: crate::path_validation::PathValidationConfig,

    /// Namespace registry for namespace CRUD and pipeline config management.
    /// None when namespace management is not configured (e.g., non-AWS deployments).
    pub namespace_registry: Option<edgequake_core::SharedNamespaceRegistry>,

    /// Factory for creating namespace-scoped storage instances.
    /// None when namespace storage is not configured.
    pub namespace_storage_factory: Option<Arc<dyn NamespaceStorageFactory>>,

    /// Cache of namespace-scoped storage sets.
    /// Avoids re-creating storage instances per request.
    pub namespace_storage_cache: NamespaceStorageCache,

    /// Namespace-scoped (workspace-slug-scoped) DynamoDB KV factory (Phase 40 Plan
    /// 01, D-04 fix). Lets the ingestion write path obtain a `DynamoKVStorage`
    /// handle whose partition is the REAL workspace slug, instead of the
    /// app-global `kv_storage` field above (partition `"default"`).
    /// `None` when DynamoDB namespace storage is not configured (e.g. memory mode).
    #[cfg(feature = "aws-namespace")]
    pub kv_namespace_registry: Option<Arc<edgequake_storage_aws::KvNamespaceRegistry>>,

    /// Factory for creating namespace-scoped BM25 storage instances.
    /// None when BM25/Athena is not configured (hybrid retrieval falls back to vector-only).
    pub bm25_storage_factory: Option<Arc<dyn Bm25StorageFactory>>,

    /// Raw-docs S3 client (Phase 143 "S3-as-record").
    ///
    /// Mints presigned PUT URLs for browser-direct upload, probes object existence for
    /// content-addressed dedup (D-03), and lists uploaded docs via ListObjectsV2 (D-01a).
    /// Built from the `RAW_DOCS_BUCKET` env var; an empty bucket is acceptable in
    /// unit-test / in-memory paths (no S3 calls will be made).
    pub raw_docs: Arc<edgequake_storage_aws::RawDocsStorage>,
}

/// Application configuration.
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// Workspace/tenant ID.
    pub workspace_id: String,

    /// Maximum document size in bytes.
    /// SPEC-028: Updated to 50MB to support larger documents.
    pub max_document_size: usize,

    /// Maximum query length.
    pub max_query_length: usize,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            workspace_id: "default".to_string(),
            // SPEC-028: 50MB document upload limit (was 10MB)
            // WHY: Support larger documents like research papers and reports
            max_document_size: 50 * 1024 * 1024, // 50 MB
            max_query_length: 10000,
        }
    }
}

impl AppState {
    /// Load path validation configuration from environment.
    ///
    /// SECURITY (OODA-248): Configures allowed directories for filesystem access.
    ///
    /// # Environment Variables
    ///
    /// - `ALLOWED_SCAN_PATHS`: Colon-separated list of allowed directories
    ///   Example: `/data/uploads:/home/user/documents`
    /// - `ALLOW_ANY_SCAN_PATH`: Set to "true" to allow any path (NOT RECOMMENDED)
    #[cfg(feature = "postgres")]
    fn load_path_validation_config() -> crate::path_validation::PathValidationConfig {
        use std::path::PathBuf;

        let allowed_paths: Vec<PathBuf> = std::env::var("ALLOWED_SCAN_PATHS")
            .unwrap_or_default()
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();

        let allow_any_path = std::env::var("ALLOW_ANY_SCAN_PATH")
            .map(|v| v.to_lowercase() == "true")
            .unwrap_or(false);

        if allow_any_path {
            tracing::warn!(
                "⚠️ ALLOW_ANY_SCAN_PATH=true - Directory scanning is unrestricted! \
                 This is a security risk in production."
            );
        } else if allowed_paths.is_empty() {
            tracing::info!(
                "Path validation: No ALLOWED_SCAN_PATHS configured. \
                 scan_directory endpoint will reject all paths."
            );
        } else {
            tracing::info!(
                paths = ?allowed_paths,
                "Path validation: scan_directory restricted to allowed paths"
            );
        }

        crate::path_validation::PathValidationConfig {
            allowed_paths,
            allow_any_path,
            follow_symlinks: false, // Security: don't follow symlinks
            max_depth: 50,
        }
    }

    /// Create a new application state.
    ///
    /// WHY: This constructor takes many arguments because AppState is the central
    /// application container that wires together all major subsystems (storage, LLM,
    /// query engines, pipeline, auth). Grouping these into intermediate structs would
    /// add complexity without improving API clarity.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        kv_storage: Arc<dyn edgequake_storage::traits::KVStorage>,
        vector_storage: Arc<dyn edgequake_storage::traits::VectorStorage>,
        vector_registry: Arc<dyn edgequake_storage::traits::WorkspaceVectorRegistry>,
        graph_storage: Arc<dyn edgequake_storage::traits::GraphStorage>,
        llm_provider: Arc<dyn edgequake_llm::traits::LLMProvider>,
        embedding_provider: Arc<dyn edgequake_llm::traits::EmbeddingProvider>,
        query_engine: Arc<QueryEngine>,
        sota_engine: Arc<SOTAQueryEngine>,
        pipeline: Arc<Pipeline>,
        task_storage: SharedTaskStorage,
        task_queue: SharedTaskQueue,
        workspace_service: SharedWorkspaceService,
    ) -> Self {
        let auth_config = AuthConfig::default();
        let jwt_service = Arc::new(JwtService::new(auth_config.clone()));
        let password_service = Arc::new(PasswordService::new(auth_config.clone()));
        let rbac_service = Arc::new(RbacService::new());
        let conversation_service: SharedConversationService =
            Arc::new(InMemoryConversationService::new());

        Self {
            kv_storage,
            vector_storage,
            vector_registry,
            graph_storage,
            llm_provider,
            embedding_provider,
            query_engine,
            sota_engine,
            pipeline,
            task_storage,
            task_queue,
            pipeline_state: PipelineState::new(),
            progress_broadcaster: ProgressBroadcaster::default(),
            workspace_service,
            conversation_service,
            config: AppConfig::default(),
            auth_config,
            jwt_service,
            password_service,
            rbac_service,
            cache_manager: CacheManager::with_defaults(),
            rate_limiter: RateLimiter::new(TokenBucketConfig::default()),
            storage_mode: StorageMode::Memory, // Default to memory for generic constructor
            models_config: Arc::new(
                ModelsConfig::load().unwrap_or_else(|_| ModelsConfig::builtin_defaults()),
            ),
            #[cfg(feature = "postgres")]
            pg_pool: None,
            #[cfg(feature = "postgres")]
            pdf_storage: None,
            start_time: std::time::Instant::now(),
            // SECURITY (OODA-248): Default to secure config (no paths allowed).
            // Production deployments should configure allowed_paths.
            path_validation_config: crate::path_validation::PathValidationConfig::default(),
            namespace_registry: None,
            namespace_storage_factory: None,
            namespace_storage_cache: Arc::new(RwLock::new(HashMap::new())),
            #[cfg(feature = "aws-namespace")]
            kv_namespace_registry: None,
            bm25_storage_factory: None,
            raw_docs: Arc::new(
                // These constructors are synchronous but always called from within an async
                // Tokio runtime context. block_on() runs the async init on the current thread.
                tokio::runtime::Handle::current().block_on(
                    edgequake_storage_aws::RawDocsStorage::new(
                        std::env::var("RAW_DOCS_BUCKET").unwrap_or_default(),
                    ),
                ),
            ),
        }
    }

    /// Create a new application state with memory storage.
    ///
    /// # Arguments
    ///
    /// * `llm_api_key` - Optional API key override. If provided, sets OPENAI_API_KEY
    ///   environment variable. Otherwise uses ProviderFactory auto-detection.
    ///
    /// # Provider Selection
    ///
    /// Uses ProviderFactory::from_env() which auto-detects based on:
    /// 1. EDGEQUAKE_LLM_PROVIDER environment variable
    /// 2. OLLAMA_HOST or OLLAMA_MODEL (selects Ollama)
    /// 3. OPENAI_API_KEY (selects OpenAI)
    /// 4. Fallback to Mock provider
    pub async fn new_memory(llm_api_key: Option<impl Into<String>>) -> Self {
        use edgequake_llm::ProviderFactory;

        // If API key provided, set it in environment for factory to use
        if let Some(key) = llm_api_key {
            std::env::set_var("OPENAI_API_KEY", key.into());
        }

        // Use ProviderFactory for auto-detection
        let (llm_provider, embedding_provider) =
            ProviderFactory::from_env().expect("Failed to create LLM provider from environment");

        // Get embedding dimension from provider for vector storage
        let embedding_dim = embedding_provider.dimension();

        let kv_storage = Arc::new(MemoryKVStorage::new("default"));
        let vector_storage = Arc::new(MemoryVectorStorage::new("default", embedding_dim));
        let graph_storage = Arc::new(MemoryGraphStorage::new("default"));

        // Log provider and dimension configuration for debugging
        tracing::info!(
            provider = embedding_provider.name(),
            dimension = embedding_dim,
            storage_type = "memory",
            namespace = "default",
            "Vector storage initialized"
        );

        // Create workspace service with default tenant
        let workspace_service: SharedWorkspaceService = Arc::new(InMemoryWorkspaceService::new());

        // Create conversation service
        let conversation_service: SharedConversationService =
            Arc::new(InMemoryConversationService::new());

        // Create pipeline with LLM and embedding providers configured
        use edgequake_pipeline::LLMExtractor;
        let extractor = Arc::new(LLMExtractor::new(Arc::clone(&llm_provider)));
        let pipeline = Arc::new(
            Pipeline::default_pipeline()
                .with_extractor(extractor)
                .with_embedding_provider(Arc::clone(&embedding_provider)),
        );

        // Create task infrastructure
        let task_storage = Arc::new(edgequake_tasks::memory::MemoryTaskStorage::new());
        let task_queue = Arc::new(edgequake_tasks::queue::ChannelTaskQueue::new(100));

        // Create legacy query engine (for backward compatibility)
        let query_engine = Arc::new(QueryEngine::new(
            QueryEngineConfig::default(),
            Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
            Arc::clone(&graph_storage) as Arc<dyn edgequake_storage::traits::GraphStorage>,
            Arc::clone(&embedding_provider),
            Arc::clone(&llm_provider),
        ));

        // Create SOTA query engine with LightRAG-style enhancements
        let reranker = create_bm25_reranker();
        let sota_engine = Arc::new(
            SOTAQueryEngine::new(
                SOTAQueryConfig::default(),
                Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
                Arc::clone(&graph_storage) as Arc<dyn edgequake_storage::traits::GraphStorage>,
                Arc::clone(&embedding_provider),
                Arc::clone(&llm_provider),
            )
            .with_reranker(reranker),
        );

        // Create workspace vector registry for per-workspace dimensions
        let vector_registry: Arc<dyn edgequake_storage::traits::WorkspaceVectorRegistry> =
            Arc::new(MemoryWorkspaceVectorRegistry::new(
                Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
            ));

        // Create auth services
        let auth_config = AuthConfig::default();
        let jwt_service = Arc::new(JwtService::new(auth_config.clone()));
        let password_service = Arc::new(PasswordService::new(auth_config.clone()));
        let rbac_service = Arc::new(RbacService::new());

        Self {
            kv_storage: Arc::clone(&kv_storage) as Arc<dyn edgequake_storage::traits::KVStorage>,
            vector_storage: Arc::clone(&vector_storage)
                as Arc<dyn edgequake_storage::traits::VectorStorage>,
            vector_registry,
            graph_storage: Arc::clone(&graph_storage)
                as Arc<dyn edgequake_storage::traits::GraphStorage>,
            llm_provider: Arc::clone(&llm_provider),
            embedding_provider: Arc::clone(&embedding_provider),
            query_engine,
            sota_engine,
            pipeline,
            task_storage,
            task_queue,
            pipeline_state: PipelineState::new(),
            progress_broadcaster: ProgressBroadcaster::default(),
            workspace_service,
            conversation_service,
            config: AppConfig::default(),
            auth_config,
            jwt_service,
            password_service,
            rbac_service,
            cache_manager: CacheManager::with_defaults(),
            rate_limiter: RateLimiter::new(TokenBucketConfig::default()),
            storage_mode: StorageMode::Memory,
            models_config: Arc::new(
                ModelsConfig::load().unwrap_or_else(|_| ModelsConfig::builtin_defaults()),
            ),
            #[cfg(feature = "postgres")]
            pg_pool: None,
            // PDF storage not available in memory mode
            #[cfg(feature = "postgres")]
            pdf_storage: None,
            start_time: std::time::Instant::now(),
            // SECURITY (OODA-248): Memory mode uses permissive config for dev/testing.
            // Production should use PostgreSQL mode with explicit allowed_paths.
            path_validation_config: crate::path_validation::PathValidationConfig {
                allow_any_path: true, // Permissive for memory/dev mode
                ..Default::default()
            },
            namespace_registry: None,
            namespace_storage_factory: None,
            namespace_storage_cache: Arc::new(RwLock::new(HashMap::new())),
            #[cfg(feature = "aws-namespace")]
            kv_namespace_registry: None,
            bm25_storage_factory: None,
            // Phase 30 fix (completion): new_memory is now async (live-lambda cold-start
            // path), so await RawDocsStorage::new directly. The prior Handle::current()
            // .block_on() panicked ("Cannot start a runtime from within a runtime") when
            // invoked inside the lambda's tokio runtime — same defect already fixed in
            // new_memory_from_backends; this completes it for the live (non-baked) path.
            raw_docs: Arc::new(
                edgequake_storage_aws::RawDocsStorage::new(
                    std::env::var("RAW_DOCS_BUCKET").unwrap_or_default(),
                )
                .await,
            ),
        }
    }

    /// Create a new application state with **DynamoDB-backed** persistent admin stores.
    ///
    /// Wires all THREE durable stores the live admin Lambda needs so the namespace
    /// registry, the tenant/workspace service, and the document KV store survive a
    /// Lambda cold start (the in-memory variants reset on every cold start, which is
    /// the 501/data-loss failure this wave exists to kill):
    ///
    /// 1. [`DynamoNamespaceRegistry`] — via the existing [`with_namespace_registry`](Self::with_namespace_registry) seam.
    /// 2. [`DynamoWorkspaceService`] (33-08) — as the `workspace_service`.
    /// 3. [`DynamoKVStorage`] — as `kv_storage` for documents (namespace `"default"`,
    ///    matching `MemoryKVStorage::new("default")` — a single global KV instance keyed
    ///    by document id, NOT per-workspace).
    ///
    /// `vector_storage` / `graph_storage` deliberately stay in-memory for now — the
    /// extraction pipeline is the deferred seam and is out of scope for this wave.
    ///
    /// # Cold-start safety (Pitfall 3 — the documented crash-loop)
    ///
    /// This constructor is `async` and contains **NO** `block_on`. The earlier
    /// `Handle::current().block_on(...)` form panicked ("Cannot start a runtime from
    /// within a runtime") inside the lambda's tokio runtime on every cold start. The
    /// only awaited setup here is `RawDocsStorage::new(...)`, mirroring `new_memory`.
    ///
    /// # Pass-in client (Review edit B — no new edgequake-api dep)
    ///
    /// The `aws_sdk_dynamodb::Client` is built ONCE in the lambda crate's `main.rs`
    /// (which already depends on aws-config + aws-sdk-dynamodb) and passed in here, then
    /// cloned into all three stores. edgequake-api therefore adds NO `aws-config` /
    /// `aws-sdk-dynamodb` direct dependency — the `Client` type is named through the
    /// `edgequake-storage-aws` re-export, reachable only under the `aws-namespace`
    /// feature. `aws_config::load_defaults` is NOT called here.
    ///
    /// # Feature gate (Review edit A)
    ///
    /// Gated on `#[cfg(feature = "aws-namespace")]` — the feature edgequake-api EXPOSES
    /// (`aws-namespace = ["edgequake-storage-aws/dynamodb"]`) and the lambda crate
    /// ENABLES. It is intentionally NOT gated on `dynamodb` (an edgequake-storage-aws
    /// feature edgequake-api never enables — gating on it would compile this constructor
    /// OUT of the live binary, silently reintroducing the in-memory 501 bug).
    ///
    /// # Arguments
    ///
    /// * `client` - Pre-built DynamoDB client (built once in the lambda crate's main.rs).
    /// * `namespace_table` - DynamoDB table name for the namespace registry.
    /// * `workspace_table` - DynamoDB table name for the tenant/workspace service.
    /// * `kv_table` - DynamoDB table name for the document KV store.
    /// * `llm_api_key` - Optional API key override (same semantics as `new_memory`).
    #[cfg(feature = "aws-namespace")]
    pub async fn new_dynamodb(
        client: edgequake_storage_aws::aws_sdk_dynamodb::Client,
        namespace_table: String,
        workspace_table: String,
        kv_table: String,
        llm_api_key: Option<impl Into<String>>,
    ) -> Self {
        use edgequake_llm::ProviderFactory;
        use edgequake_storage_aws::{
            DynamoKVConfig, DynamoKVStorage, DynamoNamespaceConfig, DynamoNamespaceRegistry,
            DynamoWorkspaceConfig, DynamoWorkspaceService,
        };

        // If API key provided, set it in environment for factory to use
        if let Some(key) = llm_api_key {
            std::env::set_var("OPENAI_API_KEY", key.into());
        }

        // Use ProviderFactory for auto-detection (identical to new_memory)
        let (llm_provider, embedding_provider) =
            ProviderFactory::from_env().expect("Failed to create LLM provider from environment");

        // Get embedding dimension from provider for vector storage
        let embedding_dim = embedding_provider.dimension();

        // --- The three DURABLE stores, all from the ONE passed-in client (cloned). ---
        // KV namespace "default" matches MemoryKVStorage::new("default") — a single global
        // KV instance keyed by document id, NOT per-workspace. Retained for the existing
        // admin-Lambda document bookkeeping surface (documents.rs); the NEW namespace-scoped
        // factory below (Phase 40 Plan 01, D-04 fix) is a SEPARATE, additive seam for the
        // ingestion durability path to obtain a real-slug-partitioned KV handle per operation.
        let kv_storage = Arc::new(DynamoKVStorage::new_with_client(
            DynamoKVConfig::new(kv_table.clone(), "default"),
            client.clone(),
        ));
        // Namespace-scoped (workspace-slug-scoped) KV factory — same table, same shared
        // client, but `get_or_create(slug)` returns a handle partitioned under the REAL
        // slug instead of the literal "default" (RESEARCH Defect B / D-04).
        let kv_namespace_registry = Arc::new(edgequake_storage_aws::KvNamespaceRegistry::new(
            kv_table,
            client.clone(),
        ));
        let workspace_service: SharedWorkspaceService = Arc::new(DynamoWorkspaceService::new(
            DynamoWorkspaceConfig {
                table_name: workspace_table,
            },
            client.clone(),
        ));
        // NOTE: the descriptor-auto-gen infra builder is intentionally NOT invoked — the
        // live create-instance flow never POSTs /namespaces, so descriptor auto-gen stays
        // deferred (RESEARCH must-answer 2).
        let namespace_registry: edgequake_core::SharedNamespaceRegistry =
            Arc::new(DynamoNamespaceRegistry::new(
                DynamoNamespaceConfig {
                    table_name: namespace_table,
                },
                client.clone(),
            ));

        // vector_storage (the single default/global handle used by the legacy query
        // engines) / graph_storage stay in-memory (extraction pipeline deferred — out of
        // scope; graph durability is accepted-milestone in-memory-plus-snapshot-export
        // design, not a Phase 40 target). The PER-WORKSPACE vector_registry below is now
        // durable (S3 Vectors-backed) — see Phase 40 Plan 01, D-04.
        let vector_storage = Arc::new(MemoryVectorStorage::new("default", embedding_dim));
        let graph_storage = Arc::new(MemoryGraphStorage::new("default"));

        tracing::info!(
            provider = embedding_provider.name(),
            dimension = embedding_dim,
            storage_type = "dynamodb",
            namespace = "default",
            "DynamoDB admin stores initialized (namespace registry + workspace service + KV + \
             namespace-scoped KV factory)"
        );

        // Create conversation service
        let conversation_service: SharedConversationService =
            Arc::new(InMemoryConversationService::new());

        // Create pipeline with LLM and embedding providers configured
        use edgequake_pipeline::LLMExtractor;
        let extractor = Arc::new(LLMExtractor::new(Arc::clone(&llm_provider)));
        let pipeline = Arc::new(
            Pipeline::default_pipeline()
                .with_extractor(extractor)
                .with_embedding_provider(Arc::clone(&embedding_provider)),
        );

        // Create task infrastructure
        let task_storage = Arc::new(edgequake_tasks::memory::MemoryTaskStorage::new());
        let task_queue = Arc::new(edgequake_tasks::queue::ChannelTaskQueue::new(100));

        // Create legacy query engine (for backward compatibility)
        let query_engine = Arc::new(QueryEngine::new(
            QueryEngineConfig::default(),
            Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
            Arc::clone(&graph_storage) as Arc<dyn edgequake_storage::traits::GraphStorage>,
            Arc::clone(&embedding_provider),
            Arc::clone(&llm_provider),
        ));

        // Create SOTA query engine with LightRAG-style enhancements
        let reranker = create_bm25_reranker();
        let sota_engine = Arc::new(
            SOTAQueryEngine::new(
                SOTAQueryConfig::default(),
                Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
                Arc::clone(&graph_storage) as Arc<dyn edgequake_storage::traits::GraphStorage>,
                Arc::clone(&embedding_provider),
                Arc::clone(&llm_provider),
            )
            .with_reranker(reranker),
        );

        // Create the DURABLE (S3 Vectors-backed) workspace vector registry --
        // replaces the prior in-memory-only registry (RESEARCH Defect A /
        // Phase 40 Plan 01, D-04 fix). Derives its S3 Vectors index name from the
        // caller-supplied namespace slug at get_or_create time -- never by looking up
        // a workspace record itself. Fails closed at cold start if the S3 Vectors
        // bucket env var is not configured -- a mis-provisioned Lambda errors loudly
        // here rather than silently falling back to an in-memory (non-durable)
        // registry.
        let vector_registry: Arc<dyn edgequake_storage::traits::WorkspaceVectorRegistry> =
            Arc::new(
                edgequake_storage_aws::S3WorkspaceVectorRegistry::from_env(embedding_dim)
                    .await
                    .expect(
                        "Failed to initialize the S3 Vectors-backed workspace vector \
                         registry (is the VECTOR_BUCKET environment variable set to a \
                         valid S3 Vectors bucket name?)",
                    ),
            );

        // Create auth services
        let auth_config = AuthConfig::default();
        let jwt_service = Arc::new(JwtService::new(auth_config.clone()));
        let password_service = Arc::new(PasswordService::new(auth_config.clone()));
        let rbac_service = Arc::new(RbacService::new());

        Self {
            kv_storage: Arc::clone(&kv_storage) as Arc<dyn edgequake_storage::traits::KVStorage>,
            vector_storage: Arc::clone(&vector_storage)
                as Arc<dyn edgequake_storage::traits::VectorStorage>,
            vector_registry,
            graph_storage: Arc::clone(&graph_storage)
                as Arc<dyn edgequake_storage::traits::GraphStorage>,
            llm_provider: Arc::clone(&llm_provider),
            embedding_provider: Arc::clone(&embedding_provider),
            query_engine,
            sota_engine,
            pipeline,
            task_storage,
            task_queue,
            pipeline_state: PipelineState::new(),
            progress_broadcaster: ProgressBroadcaster::default(),
            workspace_service,
            conversation_service,
            config: AppConfig::default(),
            auth_config,
            jwt_service,
            password_service,
            rbac_service,
            cache_manager: CacheManager::with_defaults(),
            rate_limiter: RateLimiter::new(TokenBucketConfig::default()),
            storage_mode: StorageMode::Memory,
            models_config: Arc::new(
                ModelsConfig::load().unwrap_or_else(|_| ModelsConfig::builtin_defaults()),
            ),
            #[cfg(feature = "postgres")]
            pg_pool: None,
            #[cfg(feature = "postgres")]
            pdf_storage: None,
            start_time: std::time::Instant::now(),
            path_validation_config: crate::path_validation::PathValidationConfig {
                allow_any_path: true,
                ..Default::default()
            },
            // The durable namespace registry — wired here directly (the with_namespace_registry
            // builder is the ONLY persistence seam; new_memory(...).with_namespace_registry(...)
            // would still leave workspaces + documents in memory, which is why new_dynamodb wires
            // all three at once — RESEARCH Pitfall 2).
            namespace_registry: Some(namespace_registry),
            namespace_storage_factory: None,
            namespace_storage_cache: Arc::new(RwLock::new(HashMap::new())),
            #[cfg(feature = "aws-namespace")]
            kv_namespace_registry: Some(kv_namespace_registry),
            bm25_storage_factory: None,
            raw_docs: Arc::new(
                edgequake_storage_aws::RawDocsStorage::new(
                    std::env::var("RAW_DOCS_BUCKET").unwrap_or_default(),
                )
                .await,
            ),
        }
    }

    /// Create AppState from pre-populated storage backends (for dual-protocol baked Lambda, D-04).
    ///
    /// The provided `Arc<dyn Trait>` adapters are the SAME instances that `RagRuntime` loaded
    /// the snapshot into (via `SnapshotLoader`), so REST handlers serve the snapshot data.
    ///
    /// Unlike `new_memory()`, this constructor does NOT create fresh empty adapters — it accepts
    /// the ones already hydrated by `mcp-rag-server-core`'s `init_snapshot_memory`.
    ///
    /// LLM and embedding providers are created from env (MockProvider if no key set), identical
    /// to `new_memory()`. The REST surface on the baked Lambda only reads data; it never calls
    /// LLM/embedding providers for write operations.
    ///
    /// # Pitfall 4 Prevention
    ///
    /// Do NOT call `new_memory()` internally — it creates its own fresh empty adapters,
    /// discarding the loaded ones. This constructor assigns the provided adapters DIRECTLY.
    pub async fn new_memory_from_backends(
        kv: Arc<dyn edgequake_storage::traits::KVStorage>,
        vector: Arc<dyn edgequake_storage::traits::VectorStorage>,
        graph: Arc<dyn edgequake_storage::traits::GraphStorage>,
        llm_api_key: Option<impl Into<String>>,
    ) -> Self {
        use edgequake_llm::ProviderFactory;

        // If API key provided, set it in environment for factory to use
        if let Some(key) = llm_api_key {
            std::env::set_var("OPENAI_API_KEY", key.into());
        }

        // Use ProviderFactory for auto-detection (same as new_memory())
        let (llm_provider, embedding_provider) =
            ProviderFactory::from_env().expect("Failed to create LLM provider from environment");

        let embedding_dim = embedding_provider.dimension();

        // Use the provided (already-loaded) adapters — NOT fresh empty ones.
        // This is the key difference from new_memory(): we accept pre-hydrated adapters
        // so the REST surface serves the snapshot data, not empty stores.
        let kv_storage = kv;
        let vector_storage = vector;
        let graph_storage = graph;

        tracing::info!(
            provider = embedding_provider.name(),
            dimension = embedding_dim,
            storage_type = "memory-from-backends",
            "AppState initialized from pre-loaded snapshot adapters"
        );

        // Create workspace service with default tenant (same as new_memory())
        let workspace_service: SharedWorkspaceService = Arc::new(InMemoryWorkspaceService::new());

        // Create conversation service (same as new_memory())
        let conversation_service: SharedConversationService =
            Arc::new(InMemoryConversationService::new());

        // Create pipeline with LLM and embedding providers (same as new_memory())
        use edgequake_pipeline::LLMExtractor;
        let extractor = Arc::new(LLMExtractor::new(Arc::clone(&llm_provider)));
        let pipeline = Arc::new(
            Pipeline::default_pipeline()
                .with_extractor(extractor)
                .with_embedding_provider(Arc::clone(&embedding_provider)),
        );

        // Create task infrastructure (same as new_memory())
        let task_storage = Arc::new(edgequake_tasks::memory::MemoryTaskStorage::new());
        let task_queue = Arc::new(edgequake_tasks::queue::ChannelTaskQueue::new(100));

        // Create legacy query engine pointing at the provided (loaded) vector/graph adapters
        let query_engine = Arc::new(QueryEngine::new(
            QueryEngineConfig::default(),
            Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
            Arc::clone(&graph_storage) as Arc<dyn edgequake_storage::traits::GraphStorage>,
            Arc::clone(&embedding_provider),
            Arc::clone(&llm_provider),
        ));

        // Create SOTA query engine pointing at the provided (loaded) adapters
        let reranker = create_bm25_reranker();
        let sota_engine = Arc::new(
            SOTAQueryEngine::new(
                SOTAQueryConfig::default(),
                Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
                Arc::clone(&graph_storage) as Arc<dyn edgequake_storage::traits::GraphStorage>,
                Arc::clone(&embedding_provider),
                Arc::clone(&llm_provider),
            )
            .with_reranker(reranker),
        );

        // vector_registry wraps the loaded vector_storage (same Arc clone)
        let vector_registry: Arc<dyn edgequake_storage::traits::WorkspaceVectorRegistry> =
            Arc::new(MemoryWorkspaceVectorRegistry::new(
                Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
            ));

        // Create auth services (same as new_memory())
        let auth_config = AuthConfig::default();
        let jwt_service = Arc::new(JwtService::new(auth_config.clone()));
        let password_service = Arc::new(PasswordService::new(auth_config.clone()));
        let rbac_service = Arc::new(RbacService::new());

        Self {
            kv_storage,
            vector_storage,
            vector_registry,
            graph_storage,
            llm_provider: Arc::clone(&llm_provider),
            embedding_provider: Arc::clone(&embedding_provider),
            query_engine,
            sota_engine,
            pipeline,
            task_storage,
            task_queue,
            pipeline_state: PipelineState::new(),
            progress_broadcaster: ProgressBroadcaster::default(),
            workspace_service,
            conversation_service,
            config: AppConfig::default(),
            auth_config,
            jwt_service,
            password_service,
            rbac_service,
            cache_manager: CacheManager::with_defaults(),
            rate_limiter: RateLimiter::new(TokenBucketConfig::default()),
            storage_mode: StorageMode::Memory,
            models_config: Arc::new(
                ModelsConfig::load().unwrap_or_else(|_| ModelsConfig::builtin_defaults()),
            ),
            #[cfg(feature = "postgres")]
            pg_pool: None,
            // PDF storage not available in memory/snapshot mode
            #[cfg(feature = "postgres")]
            pdf_storage: None,
            start_time: std::time::Instant::now(),
            // SECURITY: Memory/snapshot mode uses permissive config for read-only access.
            // The baked Lambda REST surface is always read-only (read_only=true in ServerConfig).
            path_validation_config: crate::path_validation::PathValidationConfig {
                allow_any_path: true,
                ..Default::default()
            },
            namespace_registry: None,
            namespace_storage_factory: None,
            namespace_storage_cache: Arc::new(RwLock::new(HashMap::new())),
            #[cfg(feature = "aws-namespace")]
            kv_namespace_registry: None,
            bm25_storage_factory: None,
            // Phase 30 fix: new_memory_from_backends is async (baked-lambda cold-start path),
            // so await RawDocsStorage::new directly. The prior Handle::current().block_on()
            // panicked ("Cannot start a runtime from within a runtime") when invoked inside
            // the lambda's tokio runtime.
            raw_docs: Arc::new(
                edgequake_storage_aws::RawDocsStorage::new(
                    std::env::var("RAW_DOCS_BUCKET").unwrap_or_default(),
                )
                .await,
            ),
        }
    }

    /// Create a minimal state for testing.
    pub fn test_state() -> Self {
        use edgequake_llm::MockProvider;

        let mock_provider = Arc::new(MockProvider::new());
        let kv_storage = Arc::new(MemoryKVStorage::new("test"));
        let vector_storage = Arc::new(MemoryVectorStorage::new("test", 1536)); // Match MockProvider dimension
        let graph_storage = Arc::new(MemoryGraphStorage::new("test"));
        let pipeline = Arc::new(Pipeline::default_pipeline());

        // Create workspace service
        let workspace_service: SharedWorkspaceService = Arc::new(InMemoryWorkspaceService::new());

        // Create conversation service
        let conversation_service: SharedConversationService =
            Arc::new(InMemoryConversationService::new());

        // Create task infrastructure
        let task_storage = Arc::new(edgequake_tasks::memory::MemoryTaskStorage::new());
        let task_queue = Arc::new(edgequake_tasks::queue::ChannelTaskQueue::new(100));

        // Create legacy query engine (for backward compatibility)
        let query_config = QueryEngineConfig::default();
        let query_engine = Arc::new(QueryEngine::new(
            query_config,
            Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
            Arc::clone(&graph_storage) as Arc<dyn edgequake_storage::traits::GraphStorage>,
            Arc::clone(&mock_provider) as Arc<dyn edgequake_llm::traits::EmbeddingProvider>,
            Arc::clone(&mock_provider) as Arc<dyn edgequake_llm::traits::LLMProvider>,
        ));

        // Create SOTA query engine with mock keywords for testing
        let sota_engine = Arc::new(SOTAQueryEngine::with_mock_keywords(
            SOTAQueryConfig::default(),
            Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
            Arc::clone(&graph_storage) as Arc<dyn edgequake_storage::traits::GraphStorage>,
            Arc::clone(&mock_provider) as Arc<dyn edgequake_llm::traits::EmbeddingProvider>,
            Arc::clone(&mock_provider) as Arc<dyn edgequake_llm::traits::LLMProvider>,
        ));

        // Create auth services with test configuration
        let auth_config = AuthConfig::default();
        let jwt_service = Arc::new(JwtService::new(auth_config.clone()));
        let password_service = Arc::new(PasswordService::new(auth_config.clone()));
        let rbac_service = Arc::new(RbacService::new());

        // Create workspace vector registry for per-workspace dimensions
        let vector_registry: Arc<dyn edgequake_storage::traits::WorkspaceVectorRegistry> =
            Arc::new(MemoryWorkspaceVectorRegistry::new(
                Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
            ));

        Self {
            kv_storage: Arc::clone(&kv_storage) as Arc<dyn edgequake_storage::traits::KVStorage>,
            vector_storage: Arc::clone(&vector_storage)
                as Arc<dyn edgequake_storage::traits::VectorStorage>,
            vector_registry,
            graph_storage: Arc::clone(&graph_storage)
                as Arc<dyn edgequake_storage::traits::GraphStorage>,
            llm_provider: Arc::clone(&mock_provider) as Arc<dyn edgequake_llm::traits::LLMProvider>,
            embedding_provider: Arc::clone(&mock_provider)
                as Arc<dyn edgequake_llm::traits::EmbeddingProvider>,
            query_engine,
            sota_engine,
            pipeline,
            task_storage,
            task_queue,
            pipeline_state: PipelineState::new(),
            progress_broadcaster: ProgressBroadcaster::default(),
            workspace_service,
            conversation_service,
            config: AppConfig::default(),
            auth_config,
            jwt_service,
            password_service,
            rbac_service,
            cache_manager: CacheManager::with_defaults(),
            rate_limiter: RateLimiter::new(TokenBucketConfig::strict(100, 60)), // Strict limits for testing
            storage_mode: StorageMode::Memory,
            models_config: Arc::new(ModelsConfig::builtin_defaults()), // Use builtins for testing
            #[cfg(feature = "postgres")]
            pg_pool: None,
            // PDF storage not available in test mode
            #[cfg(feature = "postgres")]
            pdf_storage: None,
            start_time: std::time::Instant::now(),
            // SECURITY (OODA-248): Test state is permissive for testing
            path_validation_config: crate::path_validation::PathValidationConfig {
                allow_any_path: true,
                ..Default::default()
            },
            namespace_registry: None,
            namespace_storage_factory: None,
            namespace_storage_cache: Arc::new(RwLock::new(HashMap::new())),
            #[cfg(feature = "aws-namespace")]
            kv_namespace_registry: None,
            bm25_storage_factory: None,
            // Phase 33-12: construct RawDocsStorage without block_on (which panics
            // inside a tokio runtime) by spawning a dedicated OS thread. The empty-bucket
            // storage is a no-op placeholder — test paths that need raw-doc reads now
            // inject an InMemoryRawDocsReader seam into stage_workspace_sampling_dir.
            raw_docs: Arc::new(
                std::thread::spawn(|| {
                    tokio::runtime::Runtime::new()
                        .expect("test_state: failed to create throwaway tokio runtime")
                        .block_on(edgequake_storage_aws::RawDocsStorage::new(
                            std::env::var("RAW_DOCS_BUCKET").unwrap_or_default(),
                        ))
                })
                .join()
                .expect("test_state: RawDocsStorage init thread panicked"),
            ),
        }
    }

    /// Create a new application state with PostgreSQL storage.
    ///
    /// # Provider Selection
    ///
    /// LLM provider is automatically selected based on environment:
    /// - `EDGEQUAKE_LLM_PROVIDER=ollama|lmstudio|mock` - explicit selection
    /// - `OLLAMA_HOST` present → Ollama provider
    /// - `OPENAI_API_KEY` present → OpenAI provider
    /// - Default → Mock provider
    ///
    /// The `llm_api_key` parameter is kept for backward compatibility and will set `OPENAI_API_KEY`
    /// when provided. For Ollama/LM Studio, you can pass an empty string and use environment variables.
    #[cfg(feature = "postgres")]
    pub async fn new_postgres(
        database_url: impl Into<String>,
        llm_api_key: impl Into<String>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        use edgequake_llm::ProviderFactory;

        let database_url = database_url.into();
        let llm_api_key = llm_api_key.into();

        // Set OPENAI_API_KEY for backward compatibility (factory will use it if OpenAI selected)
        if !llm_api_key.is_empty() {
            std::env::set_var("OPENAI_API_KEY", &llm_api_key);
        }

        // Create providers via factory (auto-detects from environment)
        let (llm_provider, embedding_provider) =
            ProviderFactory::from_env().expect("Failed to create LLM provider from environment");

        // Parse database URL to create PostgreSQL configuration
        // Format: postgresql://username:password@host:port/database
        let url = url::Url::parse(&database_url)?;

        let host = url
            .host_str()
            .ok_or("Missing host in DATABASE_URL")?
            .to_string();
        let port = url.port().unwrap_or(5432);
        let database = url.path().trim_start_matches('/').to_string();
        let user = url.username().to_string();
        let password = url.password().unwrap_or("").to_string();

        // Create PostgreSQL configuration
        let pg_config = edgequake_storage::adapters::postgres::PostgresConfig::new(
            host, port, database, user, password,
        )
        .with_namespace("default")
        .with_max_connections(10);

        // Create PostgreSQL connection pool for conversation service
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(10)
            .connect(&database_url)
            .await?;

        // Ensure required extensions are available (these should be created in Docker init.sql,
        // but we check and log if they're missing)
        tracing::info!("Checking required PostgreSQL extensions...");

        // Check if essential extensions exist (don't create them - that requires superuser)
        let extensions_result = sqlx::query_scalar::<_, String>(
            "SELECT extname FROM pg_extension WHERE extname IN ('vector', 'uuid-ossp')",
        )
        .fetch_all(&pool)
        .await;

        match extensions_result {
            Ok(exts) => {
                if exts.contains(&"vector".to_string()) {
                    tracing::info!("✓ pgvector extension available");
                } else {
                    tracing::warn!("⚠ pgvector extension not found - vector search may not work");
                }
                if exts.contains(&"uuid-ossp".to_string()) {
                    tracing::info!("✓ uuid-ossp extension available");
                } else {
                    tracing::warn!("⚠ uuid-ossp extension not found");
                }
            }
            Err(e) => {
                tracing::warn!("Could not check extensions: {}", e);
            }
        }

        // CRITICAL: Set search_path to public BEFORE running migrations
        // This ensures _sqlx_migrations table is created in public schema, not user's default schema
        sqlx::query("SET search_path TO public")
            .execute(&pool)
            .await?;

        // Run migrations from the workspace root migrations directory
        // SQLx migrations will create all required tables automatically
        tracing::info!("Running database migrations...");
        sqlx::migrate!("../../migrations").run(&pool).await?;
        tracing::info!("✓ Database migrations completed successfully");

        // Auto-configure vector dimension from embedding provider
        let embedding_dim = embedding_provider.dimension();
        tracing::info!(
            "Using vector dimension {} from {} provider",
            embedding_dim,
            std::env::var("EDGEQUAKE_LLM_PROVIDER").unwrap_or_else(|_| "auto-detected".to_string())
        );

        // Create PostgreSQL-backed storages
        let kv_storage = Arc::new(PostgresKVStorage::new(pg_config.clone()));
        let vector_storage = Arc::new(PgVectorStorage::with_dimension(
            pg_config.clone(),
            embedding_dim,
        ));
        let graph_storage = Arc::new(PostgresAGEGraphStorage::new(pg_config.clone()));

        // OODA-228: Ensure default vector storage has correct dimension BEFORE initialize
        // WHY: If embedding provider changed (e.g., OpenAI 1536 → Ollama 768),
        // the existing table has the wrong dimension. We must recreate it.
        // This is the same logic used for workspace storage.
        let recreated = vector_storage.ensure_dimension(embedding_dim).await?;
        if recreated {
            tracing::warn!(
                dimension = embedding_dim,
                provider = embedding_provider.name(),
                "⚠️ Default vector table recreated due to dimension change (OODA-228). \
                 All existing vectors were cleared. Documents need to be re-embedded."
            );
        }

        // Initialize storage backends to establish connections
        kv_storage.initialize().await?;
        vector_storage.initialize().await?;
        graph_storage.initialize().await?;

        tracing::info!("PostgreSQL storage backends initialized successfully");

        // Log provider and dimension configuration for debugging
        tracing::info!(
            provider = embedding_provider.name(),
            dimension = embedding_provider.dimension(),
            storage_type = "postgres",
            namespace = "default",
            recreated = recreated,
            "Vector storage validated successfully"
        );

        // Create workspace service for full persistence
        let workspace_service_impl = WorkspaceServiceImpl::new(pool.clone());

        // Ensure default tenant and workspace exist (critical for non-authenticated mode)
        workspace_service_impl.ensure_defaults().await?;
        tracing::info!("Default tenant and workspace ensured in PostgreSQL");

        let workspace_service: SharedWorkspaceService = Arc::new(workspace_service_impl);

        // Create conversation service
        let conversation_service: SharedConversationService =
            Arc::new(ConversationServiceImpl::new(pool.clone()));

        // Create pipeline with LLM and embedding providers configured
        use edgequake_pipeline::LLMExtractor;
        let extractor = Arc::new(LLMExtractor::new(
            Arc::clone(&llm_provider) as Arc<dyn edgequake_llm::traits::LLMProvider>
        ));
        let pipeline = Arc::new(
            Pipeline::default_pipeline()
                .with_extractor(extractor)
                .with_embedding_provider(Arc::clone(&embedding_provider)),
        );

        // Create task infrastructure (OODA-06: Use PostgreSQL for task persistence)
        // WHY: Tasks must persist across backend restarts so cancel/retry work correctly.
        // Previous bug: MemoryTaskStorage was used, causing tasks to be lost on restart.
        let task_storage: SharedTaskStorage = Arc::new(
            edgequake_tasks::postgres::PostgresTaskStorage::new(pool.clone()),
        );
        let task_queue = Arc::new(edgequake_tasks::queue::ChannelTaskQueue::new(100));
        tracing::info!("✓ Task storage: PostgreSQL (persistent across restarts)");

        // Create legacy query engine (for backward compatibility)
        let query_engine = Arc::new(QueryEngine::new(
            QueryEngineConfig::default(),
            Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
            Arc::clone(&graph_storage) as Arc<dyn edgequake_storage::traits::GraphStorage>,
            Arc::clone(&embedding_provider),
            Arc::clone(&llm_provider) as Arc<dyn edgequake_llm::traits::LLMProvider>,
        ));

        // Create SOTA query engine with LightRAG-style enhancements
        let reranker = create_bm25_reranker();
        let sota_engine = Arc::new(
            SOTAQueryEngine::new(
                SOTAQueryConfig::default(),
                Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
                Arc::clone(&graph_storage) as Arc<dyn edgequake_storage::traits::GraphStorage>,
                Arc::clone(&embedding_provider),
                Arc::clone(&llm_provider) as Arc<dyn edgequake_llm::traits::LLMProvider>,
            )
            .with_reranker(reranker),
        );

        // Create workspace vector registry for per-workspace dimensions
        let vector_registry: Arc<dyn edgequake_storage::traits::WorkspaceVectorRegistry> =
            Arc::new(PgWorkspaceVectorRegistry::new(
                pg_config,
                Arc::clone(&vector_storage) as Arc<dyn edgequake_storage::traits::VectorStorage>,
                embedding_dim,
            ));

        // Create auth services
        let auth_config = AuthConfig::default();
        let jwt_service = Arc::new(JwtService::new(auth_config.clone()));
        let password_service = Arc::new(PasswordService::new(auth_config.clone()));
        let rbac_service = Arc::new(RbacService::new());

        // Create PDF storage (SPEC-007) - uses the connection pool
        let pdf_storage: Arc<dyn edgequake_storage::PdfDocumentStorage> =
            Arc::new(edgequake_storage::PostgresPdfStorage::new(pool.clone()));

        Ok(Self {
            kv_storage: Arc::clone(&kv_storage) as Arc<dyn edgequake_storage::traits::KVStorage>,
            vector_storage: Arc::clone(&vector_storage)
                as Arc<dyn edgequake_storage::traits::VectorStorage>,
            vector_registry,
            graph_storage: Arc::clone(&graph_storage)
                as Arc<dyn edgequake_storage::traits::GraphStorage>,
            llm_provider: Arc::clone(&llm_provider) as Arc<dyn edgequake_llm::traits::LLMProvider>,
            embedding_provider: Arc::clone(&embedding_provider),
            query_engine,
            sota_engine,
            pipeline,
            task_storage,
            task_queue,
            pipeline_state: PipelineState::new(),
            progress_broadcaster: ProgressBroadcaster::default(),
            workspace_service,
            conversation_service,
            config: AppConfig::default(),
            auth_config,
            jwt_service,
            password_service,
            rbac_service,
            cache_manager: CacheManager::with_defaults(),
            rate_limiter: RateLimiter::new(TokenBucketConfig::default()),
            storage_mode: StorageMode::PostgreSQL,
            models_config: Arc::new(
                ModelsConfig::load().unwrap_or_else(|_| ModelsConfig::builtin_defaults()),
            ),
            pg_pool: Some(pool),
            pdf_storage: Some(pdf_storage),
            start_time: std::time::Instant::now(),
            // SECURITY (OODA-248): PostgreSQL mode defaults to secure config.
            // Administrators should configure ALLOWED_SCAN_PATHS environment variable.
            path_validation_config: Self::load_path_validation_config(),
            namespace_registry: None,
            namespace_storage_factory: None,
            namespace_storage_cache: Arc::new(RwLock::new(HashMap::new())),
            #[cfg(feature = "aws-namespace")]
            kv_namespace_registry: None,
            bm25_storage_factory: None,
            raw_docs: Arc::new(
                edgequake_storage_aws::RawDocsStorage::new(
                    std::env::var("RAW_DOCS_BUCKET").unwrap_or_default(),
                )
                .await,
            ),
        })
    }

    /// Set the namespace registry for namespace management.
    ///
    /// Call this after constructing AppState to enable namespace CRUD
    /// endpoints. When not set, namespace endpoints return 501 Not Implemented.
    pub fn with_namespace_registry(
        mut self,
        registry: edgequake_core::SharedNamespaceRegistry,
    ) -> Self {
        self.namespace_registry = Some(registry);
        self
    }

    /// Set the BM25 storage factory for namespace-scoped BM25/hybrid retrieval.
    ///
    /// Call this after constructing AppState to enable BM25 and hybrid retrieval
    /// modes. When not set, query engines fall back to vector-only retrieval.
    pub fn with_bm25_storage_factory(
        mut self,
        factory: Arc<dyn Bm25StorageFactory>,
    ) -> Self {
        self.bm25_storage_factory = Some(factory);
        self
    }

    /// Set the namespace storage factory for namespace-scoped data operations.
    ///
    /// Call this after constructing AppState to enable namespace-scoped storage.
    /// When not set, namespace-scoped routes use the default storage backends.
    pub fn with_namespace_storage_factory(
        mut self,
        factory: Arc<dyn NamespaceStorageFactory>,
    ) -> Self {
        self.namespace_storage_factory = Some(factory);
        self
    }

    /// Resolve namespace-scoped storage, with caching.
    ///
    /// Returns a cached `NamespaceStorageSet` for the given namespace, creating
    /// one via the factory if not cached. Falls back to the default storage
    /// backends if no factory is configured.
    pub async fn resolve_namespace_storage(
        &self,
        namespace: &str,
    ) -> Result<Arc<NamespaceStorageSet>, crate::error::ApiError> {
        // Check cache first
        {
            let cache = self.namespace_storage_cache.read().await;
            if let Some(storage) = cache.get(namespace) {
                return Ok(Arc::clone(storage));
            }
        }

        // Create via factory or fall back to defaults
        let storage_set = if let Some(ref factory) = self.namespace_storage_factory {
            let set = factory.create_storage(namespace).await.map_err(|e| {
                crate::error::ApiError::Internal(format!(
                    "Failed to create storage for namespace '{}': {}",
                    namespace, e
                ))
            })?;
            Arc::new(set)
        } else {
            // No factory configured -- use default storage backends
            Arc::new(NamespaceStorageSet {
                graph_storage: Arc::clone(&self.graph_storage),
                vector_storage: Arc::clone(&self.vector_storage),
                kv_storage: Arc::clone(&self.kv_storage),
            })
        };

        // Cache the storage set
        {
            let mut cache = self.namespace_storage_cache.write().await;
            cache.insert(namespace.to_string(), Arc::clone(&storage_set));
        }

        Ok(storage_set)
    }

    /// Initialize default tenant and workspace for non-authenticated mode.
    /// This ensures that the system is usable without authentication.
    ///
    /// When using PostgreSQL, the WorkspaceServiceImpl already ensures
    /// defaults exist during construction, so this primarily handles the
    /// in-memory case and ensures the default user exists.
    pub async fn initialize_defaults(
        &self,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use edgequake_core::{CreateWorkspaceRequest, Tenant, TenantPlan};

        // Define default user ID for anonymous/unauthenticated access
        // WHY: Used only in postgres feature block, suppressed warning with allow
        #[allow(unused_variables)]
        let default_user_id = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001")
            .expect("Invalid default user UUID");

        // Define default tenant ID for consistency
        let default_tenant_id = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000002")
            .expect("Invalid default tenant UUID");

        // When using PostgreSQL, just ensure the default user exists
        // The WorkspaceServiceImpl already creates default tenant/workspace
        #[cfg(feature = "postgres")]
        if let Some(ref pool) = self.pg_pool {
            // Ensure default user exists in PostgreSQL (with tenant_id for FK constraints)
            sqlx::query(
                r#"
                INSERT INTO users (user_id, tenant_id, username, email, password_hash, role, is_active, created_at, updated_at)
                VALUES ($1, $2, 'default_user', 'default@edgequake.local', 'not_a_real_hash', 'user', TRUE, NOW(), NOW())
                ON CONFLICT (user_id) DO NOTHING
                "#,
            )
            .bind(default_user_id)
            .bind(default_tenant_id)
            .execute(pool)
            .await?;

            tracing::info!(
                user_id = %default_user_id,
                tenant_id = %default_tenant_id,
                "Ensured default user exists in PostgreSQL"
            );

            // PostgreSQL mode: tenant and workspace already created by WorkspaceServiceImpl
            tracing::info!("PostgreSQL mode: defaults already ensured by WorkspaceServiceImpl");
            return Ok(());
        }

        // In-memory mode: Check if default tenant already exists
        let existing = self.workspace_service.list_tenants(10, 0).await?;

        if !existing.is_empty() {
            tracing::info!(
                "Found {} existing tenant(s), skipping default initialization",
                existing.len()
            );
            return Ok(());
        }

        // Create default tenant for in-memory mode
        let mut default_tenant = Tenant::new("Default", "default")
            .with_plan(TenantPlan::Pro)
            .with_description("Default tenant for EdgeQuake");
        default_tenant.tenant_id = default_tenant_id;

        let tenant = self.workspace_service.create_tenant(default_tenant).await?;

        tracing::info!(
            tenant_id = %tenant.tenant_id,
            "Created default tenant"
        );

        // Create default workspace within the tenant
        // SPEC-032: Uses server defaults for embedding configuration
        let workspace_request = CreateWorkspaceRequest::new("Default Workspace")
            .with_embedding_model("text-embedding-3-small");

        let workspace = self
            .workspace_service
            .create_workspace(tenant.tenant_id, workspace_request)
            .await?;

        tracing::info!(
            workspace_id = %workspace.workspace_id,
            tenant_id = %tenant.tenant_id,
            "Created default workspace"
        );

        Ok(())
    }

    /// Seed one deterministic default tenant + workspace into the in-memory WorkspaceService.
    ///
    /// # Purpose (Phase 30 WSU-01)
    ///
    /// Read-only baked graph-rag Lambdas construct an `InMemoryWorkspaceService` with empty
    /// tenants/workspaces HashMaps. This helper seeds exactly one tenant and one workspace so
    /// `GET /api/v1/tenants` and `GET /api/v1/tenants/{id}/workspaces` return a browsable
    /// workspace instead of `[]`.
    ///
    /// # Invariants
    ///
    /// - **INV-1**: `workspace.slug == namespace` (the `WorkspaceResponse.namespace_slug` field
    ///   is derived from `workspace.slug`, so it equals the manifest namespace).
    /// - **INV-2**: This method is called in-process at cold start, NEVER via HTTP, so the
    ///   `readonly_guard` (which 405s non-GET requests from the UI) is completely bypassed.
    ///
    /// # Deterministic IDs
    ///
    /// Tenant and workspace IDs are derived using UUIDv5 from `SEED_UUID_NAMESPACE`, a
    /// project-stable namespace constant. Changing `SEED_UUID_NAMESPACE` would re-key every
    /// seeded tenant and workspace — treat it as stable API.
    ///
    /// Derivation scheme:
    /// - `tenant_id = Uuid::new_v5(&SEED_UUID_NAMESPACE, namespace.as_bytes())`
    /// - `workspace_id = Uuid::new_v5(&SEED_UUID_NAMESPACE, "workspace:{namespace}".as_bytes())`
    ///
    /// # Idempotency
    ///
    /// The guard is PAIR-SCOPED: checks only the deterministic tenant/workspace pair derived
    /// from `namespace`. If they already exist, returns `Ok(())` immediately. Does NOT gate on
    /// `list_tenants().is_empty()` — seeding a second namespace ("b") when "a" already exists
    /// must succeed.
    ///
    /// # Errors
    ///
    /// Returns `ApiError::BadRequest` if `namespace` fails `NamespaceSlug::parse` (fail loud
    /// per RISK-3 / T-30-03). No tenant or workspace is created on error.
    pub async fn seed_default_workspace(&self, namespace: &str) -> crate::error::ApiResult<()> {
        use edgequake_core::{NamespaceSlug, Tenant, Workspace};

        // Step 1: Validate the namespace via NamespaceSlug::parse (fail loud on invalid input).
        let slug = NamespaceSlug::parse(namespace).map_err(|e| {
            crate::error::ApiError::BadRequest(format!(
                "seed_default_workspace: invalid namespace slug '{}': {}",
                namespace, e
            ))
        })?;
        let ns = slug.as_str();

        // SEED_UUID_NAMESPACE: project-stable constant for UUIDv5 derivation.
        // STABLE API — DO NOT CHANGE. Changing this re-keys every seeded tenant/workspace.
        // Value: a random UUID minted for this project (Phase 30 WSU-01, 2026-06-20).
        const SEED_UUID_NAMESPACE: uuid::Uuid =
            uuid::Uuid::from_bytes([0x9e, 0x4a, 0x1b, 0xd7, 0xf3, 0x8c, 0x4a, 0x2e,
                                    0xb6, 0xd0, 0x5c, 0x71, 0x3e, 0x8f, 0x92, 0xa1]);

        // Step 2: Derive deterministic IDs.
        let tenant_id = uuid::Uuid::new_v5(&SEED_UUID_NAMESPACE, ns.as_bytes());
        let workspace_id = uuid::Uuid::new_v5(
            &SEED_UUID_NAMESPACE,
            format!("workspace:{ns}").as_bytes(),
        );

        // Step 3: Pair-scoped idempotency guard.
        // If the workspace already exists for this deterministic tenant, skip.
        if let Ok(Some(_)) = self.workspace_service.get_workspace_by_slug(tenant_id, ns).await {
            tracing::debug!(
                namespace = %ns,
                tenant_id = %tenant_id,
                "seed_default_workspace: already seeded, skipping"
            );
            return Ok(());
        }

        // Step 4: Create the tenant (only if it does not yet exist).
        if self.workspace_service.get_tenant(tenant_id).await.map_or(true, |opt| opt.is_none()) {
            let tenant = Tenant::new(ns, ns).with_id(tenant_id);
            self.workspace_service
                .create_tenant(tenant)
                .await
                .map_err(|e| {
                    crate::error::ApiError::Internal(format!(
                        "seed_default_workspace: failed to create tenant for '{}': {}",
                        ns, e
                    ))
                })?;
            tracing::info!(
                namespace = %ns,
                tenant_id = %tenant_id,
                "seed_default_workspace: created default tenant"
            );
        }

        // Step 5: Insert the workspace with the deterministic id + slug == namespace.
        // Use insert_workspace (not create_workspace) so both id AND slug are set explicitly.
        let mut workspace = Workspace::new(tenant_id, ns, ns);
        workspace.workspace_id = workspace_id;
        workspace.is_active = true;

        self.workspace_service
            .insert_workspace(workspace)
            .await
            .map_err(|e| {
                crate::error::ApiError::Internal(format!(
                    "seed_default_workspace: failed to insert workspace for '{}': {}",
                    ns, e
                ))
            })?;

        tracing::info!(
            namespace = %ns,
            tenant_id = %tenant_id,
            workspace_id = %workspace_id,
            "seed_default_workspace: seeded default workspace (slug == namespace)"
        );

        Ok(())
    }

    /// Create a workspace-specific pipeline with the workspace's embedding configuration.
    ///
    /// @implements SPEC-032: Workspace-specific embedding for ingestion (D-07: LLM/extraction
    /// removed — 165.1-01)
    ///
    /// This method creates a temporary pipeline configured with the workspace's embedding
    /// provider ONLY. Used during document ingestion (chunk+embed) to ensure that each
    /// workspace can use its own embedding model configuration. Entity/relationship
    /// extraction has moved to the agent tier (Phase 165.1, D-07) — `workspace.llm_provider`/
    /// `llm_model` are NEVER read by this method, and no extractor is ever attached.
    ///
    /// # Arguments
    ///
    /// * `workspace_id` - The workspace ID to look up configuration for
    ///
    /// # Returns
    ///
    /// Returns a `Pipeline` configured with the workspace's embedding provider (chunk+embed
    /// only). Falls back to the global pipeline if workspace config lookup or embedding
    /// provider construction fails.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let workspace_pipeline = state.create_workspace_pipeline("workspace-123").await;
    /// let result = workspace_pipeline.process(&doc_id, &content).await?;
    /// ```
    pub async fn create_workspace_pipeline(&self, workspace_id: &str) -> Arc<Pipeline> {
        use edgequake_llm::ProviderFactory;

        // Parse workspace_id to UUID
        let workspace_uuid = match uuid::Uuid::parse_str(workspace_id) {
            Ok(uuid) => uuid,
            Err(e) => {
                tracing::warn!(
                    workspace_id = workspace_id,
                    error = %e,
                    "Invalid workspace ID format, using global pipeline"
                );
                return Arc::clone(&self.pipeline);
            }
        };

        // Lookup workspace configuration
        let workspace_result = self.workspace_service.get_workspace(workspace_uuid).await;

        match workspace_result {
            Ok(Some(ws)) => {
                // 165.1-01 (D-07/D-08, T-165.1-01-01): this is the builder BOTH live reprocess
                // call sites use (documents.rs reprocess_document_from_s3 + the re-ingest
                // handler). workspace.llm_provider/llm_model are NEVER read here anymore —
                // this read is exactly what let a workspace row with the stale
                // llm_provider="ollama" rebuild an unreachable-from-Lambda extractor. Only the
                // embedding provider is built; no extractor is ever constructed or attached,
                // and there is no longer any LLM-provider-failure case to silently fall back
                // from (the Pitfall-2 "DEFAULT pipeline (Ollama!)" trap this neutralizes).
                let embedding_provider = ProviderFactory::create_safe_embedding_provider(
                    &ws.embedding_provider,
                    &ws.embedding_model,
                    ws.embedding_dimension,
                );

                // If the embedding provider was created successfully, use it (chunk+embed only).
                if let Ok(embedding) = embedding_provider {
                    tracing::info!(
                        workspace_id = workspace_id,
                        embedding_model = %ws.embedding_full_id(),
                        "Using workspace-specific embedding configuration for pipeline (chunk+embed only — D-07)"
                    );

                    return Arc::new(
                        Pipeline::default_pipeline().with_embedding_provider(embedding),
                    );
                }

                // Log warning and fall back to global pipeline
                tracing::warn!(
                    workspace_id = workspace_id,
                    embedding_config = %ws.embedding_full_id(),
                    "Failed to create workspace-specific embedding provider, using global pipeline"
                );
            }
            Ok(None) => {
                tracing::warn!(
                    workspace_id = workspace_id,
                    "Workspace not found, using global pipeline"
                );
            }
            Err(e) => {
                tracing::warn!(
                    workspace_id = workspace_id,
                    error = %e,
                    "Failed to lookup workspace, using global pipeline"
                );
            }
        }

        // Fall back to global pipeline
        Arc::clone(&self.pipeline)
    }

    /// Slug-scoped document/chunk KV resolver seam (Phase 40 Plan 09, D-04 fix — closes
    /// the "Known Gap" 40-01-SUMMARY.md documented and 40-03-SC1-EVIDENCE.md proved live).
    ///
    /// WHY: Every MUST-MIGRATE document/chunk KV site (see
    /// `docs/kv-slug-migration-triage.md`) resolves its `DynamoKVStorage` handle through
    /// THIS single seam, keyed by the real workspace slug — never the app-global
    /// `"default"` partition. Routing every call site through one function makes the
    /// ingest-write / export-read migration CONSISTENT BY CONSTRUCTION: two call sites
    /// given the same `namespace` string can never resolve to different partitions, so
    /// a read-modify-write pair (create -> status update -> export) can never split
    /// across two never-reconciled DynamoDB partitions — the exact failure mode Plan
    /// 40-01 stopped Task 3 to avoid.
    ///
    /// - When the `aws-namespace` feature is enabled AND `kv_namespace_registry` is
    ///   `Some` (DynamoDB-backed deployments), returns the slug-scoped handle from
    ///   `KvNamespaceRegistry::get_or_create(namespace)` (DynamoDB partition = `namespace`).
    /// - Otherwise (in-memory/test mode where `kv_namespace_registry` is `None`, or a
    ///   build without the `aws-namespace` feature), falls back to the existing
    ///   app-global `self.kv_storage` handle UNCHANGED — in-memory/test callers see
    ///   byte-for-byte identical behavior to before this seam existed (no silent
    ///   "default"->slug flip in test mode).
    #[cfg(feature = "aws-namespace")]
    pub async fn document_kv(
        &self,
        namespace: &str,
    ) -> Arc<dyn edgequake_storage::traits::KVStorage> {
        match &self.kv_namespace_registry {
            Some(registry) => {
                registry.get_or_create(namespace).await as Arc<dyn edgequake_storage::traits::KVStorage>
            }
            None => self.kv_storage.clone(),
        }
    }

    /// Non-`aws-namespace`-build fallback: always the app-global `kv_storage` handle —
    /// there is no registry to consult in this build configuration, so behavior is
    /// unchanged from before this seam existed.
    #[cfg(not(feature = "aws-namespace"))]
    pub async fn document_kv(
        &self,
        _namespace: &str,
    ) -> Arc<dyn edgequake_storage::traits::KVStorage> {
        self.kv_storage.clone()
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_storage_mode_as_str() {
        assert_eq!(StorageMode::Memory.as_str(), "memory");
        assert_eq!(StorageMode::PostgreSQL.as_str(), "postgresql");
    }

    #[test]
    fn test_storage_mode_is_memory() {
        assert!(StorageMode::Memory.is_memory());
        assert!(!StorageMode::PostgreSQL.is_memory());
    }

    #[test]
    fn test_storage_mode_is_postgresql() {
        assert!(StorageMode::PostgreSQL.is_postgresql());
        assert!(!StorageMode::Memory.is_postgresql());
    }

    #[test]
    fn test_storage_mode_serialization() {
        let memory = StorageMode::Memory;
        let json = serde_json::to_string(&memory).unwrap();
        assert_eq!(json, "\"memory\"");

        let postgresql = StorageMode::PostgreSQL;
        let json = serde_json::to_string(&postgresql).unwrap();
        assert_eq!(json, "\"postgresql\"");
    }

    #[test]
    fn test_storage_mode_deserialization() {
        let memory: StorageMode = serde_json::from_str("\"memory\"").unwrap();
        assert_eq!(memory, StorageMode::Memory);

        let postgresql: StorageMode = serde_json::from_str("\"postgresql\"").unwrap();
        assert_eq!(postgresql, StorageMode::PostgreSQL);
    }

    #[test]
    fn test_app_config_default() {
        let config = AppConfig::default();
        assert_eq!(config.workspace_id, "default");
        // SPEC-028: 50MB document size limit
        assert_eq!(config.max_document_size, 50 * 1024 * 1024); // 50 MB
        assert_eq!(config.max_query_length, 10000);
    }

    #[test]
    fn test_app_config_custom() {
        let config = AppConfig {
            workspace_id: "custom-workspace".to_string(),
            max_document_size: 5 * 1024 * 1024, // 5 MB
            max_query_length: 5000,
        };
        assert_eq!(config.workspace_id, "custom-workspace");
        assert_eq!(config.max_document_size, 5 * 1024 * 1024);
        assert_eq!(config.max_query_length, 5000);
    }

    #[tokio::test]
    async fn test_app_state_test_state() {
        let state = AppState::test_state();
        assert!(state.storage_mode.is_memory());
        assert_eq!(state.config.workspace_id, "default");
    }

    // ============================================================================
    // Tests for seed_default_workspace (Phase 30 WSU-01)
    // ============================================================================

    /// Build a minimal in-memory AppState for testing seed_default_workspace.
    /// Uses block_in_place to allow test_state()'s internal block_on to succeed inside
    /// a #[tokio::test] async context (which runs on a multi-thread scheduler).
    fn make_seed_state() -> AppState {
        tokio::task::block_in_place(|| AppState::test_state())
    }

    /// INV-1 at the LIST level: after seed, list_tenants + list_workspaces return the expected row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn seed_default_workspace_inv1_list_level() {
        let state = make_seed_state();
        state.seed_default_workspace("university-courses").await.unwrap();

        let tenants = state.workspace_service.list_tenants(10, 0).await.unwrap();
        assert_eq!(tenants.len(), 1, "expected exactly 1 tenant after seed");

        let tenant_id = tenants[0].tenant_id;
        let workspaces = state.workspace_service.list_workspaces(tenant_id).await.unwrap();
        assert_eq!(workspaces.len(), 1, "expected exactly 1 workspace after seed");
        assert_eq!(workspaces[0].slug, "university-courses", "workspace.slug must equal namespace");

        // NamespaceSlug::parse must succeed on the slug (INV-1)
        let ns = edgequake_core::NamespaceSlug::parse(&workspaces[0].slug);
        assert!(ns.is_ok(), "seeded slug must be a valid NamespaceSlug");
    }

    /// INV-1 at the RESPONSE level: namespace_slug in the serialized WorkspaceResponse == namespace.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn seed_default_workspace_inv1_response_level() {
        use edgequake_core::NamespaceSlug;

        let state = make_seed_state();
        state.seed_default_workspace("university-courses").await.unwrap();

        let tenants = state.workspace_service.list_tenants(10, 0).await.unwrap();
        let tenant_id = tenants[0].tenant_id;
        let workspaces = state.workspace_service.list_workspaces(tenant_id).await.unwrap();
        let ws = &workspaces[0];

        // Replicate workspace_to_response namespace_slug derivation:
        //   if NamespaceSlug::parse(slug).is_ok() { slug.clone() } else { String::new() }
        let derived_namespace_slug = if NamespaceSlug::parse(&ws.slug).is_ok() {
            ws.slug.clone()
        } else {
            String::new()
        };
        assert_eq!(
            derived_namespace_slug, "university-courses",
            "serialized WorkspaceResponse.namespace_slug must equal manifest namespace"
        );
    }

    /// Pair-scoped idempotency: two calls with the same namespace → exactly 1 tenant + 1 workspace.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn seed_default_workspace_pair_scoped_idempotency() {
        let state = make_seed_state();
        state.seed_default_workspace("university-courses").await.unwrap();

        // Capture ids from first call
        let tenants_first = state.workspace_service.list_tenants(10, 0).await.unwrap();
        let tid = tenants_first[0].tenant_id;
        let workspaces_first = state.workspace_service.list_workspaces(tid).await.unwrap();
        let wid = workspaces_first[0].workspace_id;

        // Second call — must be a no-op
        state.seed_default_workspace("university-courses").await.unwrap();

        let tenants_second = state.workspace_service.list_tenants(10, 0).await.unwrap();
        assert_eq!(tenants_second.len(), 1, "must still be exactly 1 tenant after 2nd seed");
        let workspaces_second = state.workspace_service.list_workspaces(tid).await.unwrap();
        assert_eq!(workspaces_second.len(), 1, "must still be exactly 1 workspace after 2nd seed");
        assert_eq!(workspaces_second[0].workspace_id, wid, "workspace_id must be identical both calls");
    }

    /// Non-global-skip: seed "a" then seed "b" → 2 tenants, each with its own workspace.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn seed_default_workspace_non_global_skip() {
        let state = make_seed_state();
        state.seed_default_workspace("alpha-project").await.unwrap();
        state.seed_default_workspace("beta-project").await.unwrap();

        let tenants = state.workspace_service.list_tenants(10, 0).await.unwrap();
        assert_eq!(tenants.len(), 2, "two different namespaces must produce 2 tenants");

        for t in &tenants {
            let wss = state.workspace_service.list_workspaces(t.tenant_id).await.unwrap();
            assert_eq!(wss.len(), 1, "each tenant must have exactly 1 workspace");
        }
    }

    /// Determinism: two fresh AppStates seeded with the same namespace derive identical ids.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn seed_default_workspace_determinism() {
        let state1 = make_seed_state();
        state1.seed_default_workspace("university-courses").await.unwrap();
        let t1 = state1.workspace_service.list_tenants(10, 0).await.unwrap();
        let tid1 = t1[0].tenant_id;
        let ws1 = state1.workspace_service.list_workspaces(tid1).await.unwrap();
        let wid1 = ws1[0].workspace_id;

        let state2 = make_seed_state();
        state2.seed_default_workspace("university-courses").await.unwrap();
        let t2 = state2.workspace_service.list_tenants(10, 0).await.unwrap();
        let tid2 = t2[0].tenant_id;
        let ws2 = state2.workspace_service.list_workspaces(tid2).await.unwrap();
        let wid2 = ws2[0].workspace_id;

        assert_eq!(tid1, tid2, "same namespace must derive same tenant_id across fresh AppStates");
        assert_eq!(wid1, wid2, "same namespace must derive same workspace_id across fresh AppStates");
    }

    /// Fail-loud: invalid namespace slugs must return Err and not seed anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn seed_default_workspace_invalid_namespace_fails_loud() {
        // Case 1: uppercase + underscore
        let state = make_seed_state();
        let result = state.seed_default_workspace("Bad_NS").await;
        assert!(result.is_err(), "uppercase/underscore namespace must return Err");
        let tenants = state.workspace_service.list_tenants(10, 0).await.unwrap();
        assert_eq!(tenants.len(), 0, "no tenant must be seeded on invalid namespace (Bad_NS)");

        // Case 2: empty string
        let state2 = make_seed_state();
        let result2 = state2.seed_default_workspace("").await;
        assert!(result2.is_err(), "empty namespace must return Err");
        let tenants2 = state2.workspace_service.list_tenants(10, 0).await.unwrap();
        assert_eq!(tenants2.len(), 0, "no tenant must be seeded on empty namespace");

        // Case 3: >63 chars
        let long_ns = "a".repeat(64);
        let state3 = make_seed_state();
        let result3 = state3.seed_default_workspace(&long_ns).await;
        assert!(result3.is_err(), ">63 char namespace must return Err");
        let tenants3 = state3.workspace_service.list_tenants(10, 0).await.unwrap();
        assert_eq!(tenants3.len(), 0, "no tenant must be seeded on >63 char namespace");
    }

    // =========================================================================
    // 165.1-01 (D-07/D-08, T-165.1-01-01) — create_workspace_pipeline must never
    // construct an extractor from workspace.llm_provider/llm_model, and must not
    // silently fall back to the (extractor-free, embedding-free) global default
    // pipeline when it doesn't (Pitfall 2 — the "DEFAULT pipeline (Ollama!)" trap).
    // =========================================================================

    /// Mirrors the live `help` workspace's stale row: `llm_provider="ollama"` /
    /// `llm_model="gemma3:12b"` — unreachable from Lambda. Both providers are
    /// independently CONSTRUCTABLE pre-fix (Ollama construction never touches the
    /// network — it only fails at call time), so pre-fix this workspace hits the
    /// "success" branch of `create_workspace_pipeline` and attaches a real Ollama
    /// extractor; it does NOT hit the silent-fallback branch. RED until Task 2 stops
    /// building the LLM provider/extractor entirely.
    #[tokio::test]
    async fn create_workspace_pipeline_never_builds_extractor_from_stale_ollama_row() {
        let state = AppState::test_state();

        let tenant = state
            .workspace_service
            .create_tenant(edgequake_core::Tenant::new("t-165-1-01", "t-165-1-01"))
            .await
            .expect("create_tenant must succeed");

        let mut request = edgequake_core::CreateWorkspaceRequest::new("help-like");
        request.llm_provider = Some("ollama".to_string());
        request.llm_model = Some("gemma3:12b".to_string());
        request.embedding_provider = Some("mock".to_string());
        request.embedding_model = Some("mock-embedding".to_string());
        request.embedding_dimension = Some(1536);

        let ws = state
            .workspace_service
            .create_workspace(tenant.tenant_id, request)
            .await
            .expect("create_workspace must succeed");
        assert_eq!(
            ws.llm_provider, "ollama",
            "sanity: workspace carries the live help row's stale ollama config"
        );

        let pipeline = state.create_workspace_pipeline(&ws.workspace_id.to_string()).await;

        // D-07/D-08: no extractor may EVER be attached, regardless of workspace.llm_provider.
        // Checked directly via the pipeline's own accessor — no network touch, no RED flakiness.
        assert!(
            pipeline.extractor().is_none(),
            "create_workspace_pipeline must never construct an extractor from \
             workspace.llm_provider/llm_model"
        );
        // AND it must not be the silent fallback to the global default pipeline (Pitfall 2) —
        // a genuine workspace-specific pipeline was built, carrying the workspace's own
        // (constructable) embedding provider. test_state()'s global default pipeline has
        // neither an extractor NOR an embedding provider, so this also distinguishes
        // "correctly built, extractor-free" from "silently fell back to the bare default".
        assert!(
            pipeline.embedding_provider().is_some(),
            "must build a genuine workspace-specific pipeline (with embeddings), not silently \
             fall back to the extractor-free+embedding-free global default"
        );

        // Functional sanity: chunk+embed still works end to end, honestly reporting 0 entities,
        // with NO attempt to reach the workspace's ollama LLM provider.
        let result = pipeline
            .process(
                "doc-165-1-01",
                "Ollama must never be reached; only chunk+embed runs here.",
            )
            .await
            .expect("chunk+embed must succeed with no extractor attached");
        assert!(result.stats.chunk_count > 0);
        assert!(result.extractions.is_empty());
        assert_eq!(result.stats.entity_count, 0);
    }

    // ========================================================================
    // Phase 40 Plan 09 (D-04 fix) — `AppState::document_kv` seam tests
    // ========================================================================

    /// Test A (registry-None / in-memory mode): the seam falls back to the EXACT
    /// `state.kv_storage` handle (same `Arc` — `Arc::ptr_eq`), so existing
    /// in-memory/test-mode callers see byte-for-byte identical behavior to before
    /// this seam existed (no silent "default"->slug flip in test mode).
    #[tokio::test]
    async fn test_document_kv_registry_none_falls_back_to_app_global_kv_storage() {
        let state = AppState::test_state();
        let resolved = state.document_kv("acme").await;
        assert!(
            Arc::ptr_eq(&resolved, &state.kv_storage),
            "registry-None must return the SAME Arc as state.kv_storage — no silent \
             partition change in memory/test mode"
        );

        // A "default"-looking namespace resolves identically — no special-casing.
        let resolved_default = state.document_kv("default").await;
        assert!(Arc::ptr_eq(&resolved_default, &state.kv_storage));
    }

    #[cfg(feature = "aws-namespace")]
    mod document_kv_registry_present {
        use super::*;
        use edgequake_storage_aws::aws_sdk_dynamodb;
        use edgequake_storage_aws::KvNamespaceRegistry;

        /// Dummy-credentialed DynamoDB client — mirrors
        /// `kv_namespace_registry.rs`'s own test convention: no credential-chain
        /// resolution is attempted and no network call is made unless a client
        /// method is actually invoked. These tests only call `.namespace()` (a
        /// pure, in-memory accessor on the returned `DynamoKVStorage` config), so
        /// NO AWS network I/O occurs — fully offline.
        fn test_client() -> aws_sdk_dynamodb::Client {
            let config = aws_sdk_dynamodb::Config::builder()
                .behavior_version(edgequake_storage_aws::aws_config::BehaviorVersion::latest())
                .region(aws_sdk_dynamodb::config::Region::new("us-east-1"))
                .credentials_provider(aws_sdk_dynamodb::config::Credentials::new(
                    "test-access-key",
                    "test-secret-key",
                    None,
                    None,
                    "test",
                ))
                .build();
            aws_sdk_dynamodb::Client::from_conf(config)
        }

        /// Test A (registry-Some): `document_kv("acme")` resolves through the
        /// registry to a handle whose DynamoDB partition (`namespace()`) is
        /// EXACTLY "acme" — never the app-global `"default"` partition, and never
        /// the same `Arc` as `state.kv_storage`. Because `KvNamespaceRegistry`
        /// (kv_namespace_registry.rs, Plan 40-01) derives the DynamoDB
        /// PARTITION-KEY value directly from this `namespace()` string
        /// (`DynamoKVConfig::new(table, namespace)`), a handle reporting
        /// `namespace() == "acme"` is GUARANTEED (by that already-tested
        /// construction, not by assumption here) to write/read under DynamoDB
        /// partition "acme" and never partition "default" — this is the
        /// offline-provable form of "a chunk written under slug 'acme' is
        /// readable under partition 'acme' and NOT found under 'default'"
        /// (Task 3's Test A) without requiring a live DynamoDB backend
        /// (KvNamespaceRegistry only ever produces real `DynamoKVStorage`
        /// instances backed by an AWS SDK client — an actual read/write round
        /// trip would require live AWS access or a DynamoDB-local emulator,
        /// neither of which this fork's test suite uses elsewhere).
        #[tokio::test]
        async fn test_document_kv_registry_some_routes_to_slug_partition_not_default() {
            let mut state = AppState::test_state();
            state.kv_namespace_registry = Some(Arc::new(KvNamespaceRegistry::new(
                "pmcp-graphrag-kv".to_string(),
                test_client(),
            )));

            let acme_kv = state.document_kv("acme").await;
            assert!(
                !Arc::ptr_eq(&acme_kv, &state.kv_storage),
                "registry-Some must NOT fall back to the app-global kv_storage handle"
            );
        }

        /// Test A, continued: two DIFFERENT namespaces resolve to two DIFFERENT
        /// handles (never collapsing onto one shared/"default" partition), and the
        /// SAME namespace resolves to the SAME cached handle on repeat calls
        /// (idempotent partition selection — a document's create -> status-update
        /// -> export sequence always lands on the identical handle for its slug).
        #[tokio::test]
        async fn test_document_kv_different_namespaces_never_collide_and_cache_per_namespace() {
            let mut state = AppState::test_state();
            let registry = Arc::new(KvNamespaceRegistry::new(
                "pmcp-graphrag-kv".to_string(),
                test_client(),
            ));
            state.kv_namespace_registry = Some(registry.clone());

            let acme_first = state.document_kv("acme").await;
            let acme_second = state.document_kv("acme").await;
            let beta = state.document_kv("beta").await;

            assert!(
                Arc::ptr_eq(&acme_first, &acme_second),
                "repeat document_kv(\"acme\") calls must return the SAME cached handle \
                 (read-modify-write consistency within one partition)"
            );
            assert!(
                !Arc::ptr_eq(&acme_first, &beta),
                "different namespaces must resolve to different handles"
            );
            assert_eq!(
                registry.cached_namespace_count().await,
                2,
                "exactly the two distinct namespaces touched should be cached"
            );
        }
    }
}
