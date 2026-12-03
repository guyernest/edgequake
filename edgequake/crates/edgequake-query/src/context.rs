//! Query context building and management.
//!
//! ## Implements
//!
//! - **FEAT0116**: Query context data structure
//! - **FEAT0117**: Context token counting
//! - **FEAT0118**: Context truncation tracking
//!
//! ## Use Cases
//!
//! - **UC2230**: System builds context from retrieved items
//! - **UC2231**: System tracks token usage for budget enforcement
//! - **UC2232**: System marks context as truncated when budget exceeded
//!
//! ## Enforces
//!
//! - **BR0115**: Token count must be updated on each addition
//! - **BR0116**: Truncation flag must be set when content removed

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// =============================================================================
// Retrieval-correctness markers (phase 221, D-11 / D-12 / D-13)
// =============================================================================

/// Metadata key: array of `{leg, kind, reason}` entries, one per retrieval leg
/// that fell back (D-13). Absent when no leg fell back (never an empty array).
pub const METADATA_FALLBACK: &str = "fallback";

/// Metadata key: `{code, reason}` set when the truncated context holds no
/// entity, relationship or chunk and answer generation was skipped (D-11).
pub const METADATA_NO_RELEVANT_CONTEXT: &str = "no_relevant_context";

/// Metadata key: `{source, intent?, remapped_from?}` saying how the query mode
/// was chosen (221, D-05, D-06, D-07). `source` is `request`, `adaptive` or
/// `default`; `intent` is present for `adaptive` only; `remapped_from` is
/// present only when the mode first chosen was unavailable on this index and
/// another mode ran in its place.
pub const METADATA_MODE_SELECTION: &str = "mode_selection";

/// Metadata key (internal): `true` when some search returned a tenant-eligible
/// candidate before the score filter. Lets the no-evidence gate tell "nothing
/// to search" from "nothing scored high enough".
pub const METADATA_CANDIDATES_SEEN: &str = "candidates_seen";

/// Fallback kind: the leg fell through to the naive chunk search.
pub const FALLBACK_KIND_CHUNK_SEARCH: &str = "chunk_search";
/// Fallback kind: a BM25 request fell back to vector search (no BM25 storage).
pub const FALLBACK_KIND_VECTOR_SEARCH: &str = "vector_search";

/// Fallback reason: the index holds no tenant-visible entity vector.
pub const REASON_NO_ENTITY_VECTORS: &str = "no_entity_vectors";
/// Fallback reason: entity vectors exist but none scored at or above `min_score`.
pub const REASON_NO_ENTITY_AT_OR_ABOVE_MIN_SCORE: &str = "no_entity_at_or_above_min_score";
/// Fallback reason: entity vectors matched but none resolved to a graph node.
pub const REASON_ENTITY_HITS_WITHOUT_GRAPH_NODES: &str = "entity_hits_without_graph_nodes";
/// Fallback reason: the index holds no tenant-visible relationship vector.
pub const REASON_NO_RELATIONSHIP_VECTORS: &str = "no_relationship_vectors";
/// Fallback reason: relationship vectors exist but none scored at or above `min_score`.
pub const REASON_NO_RELATIONSHIP_AT_OR_ABOVE_MIN_SCORE: &str =
    "no_relationship_at_or_above_min_score";
/// Fallback reason: BM25 retrieval was requested but no BM25 storage is configured.
pub const REASON_NO_BM25_STORAGE: &str = "no_bm25_storage";

/// No-evidence code: no search returned a tenant-eligible candidate of the
/// types the mode reads.
pub const NO_EVIDENCE_NO_CANDIDATES: &str = "no_candidates";
/// No-evidence code: candidates existed but none scored at or above `min_score`.
pub const NO_EVIDENCE_BELOW_MIN_SCORE: &str = "no_evidence_at_or_above_min_score";
/// No-evidence code: evidence was retrieved but the token budget removed all of it.
pub const NO_EVIDENCE_CONTEXT_BUDGET_EXHAUSTED: &str = "context_budget_exhausted";

/// The one fixed answer the engine returns when nothing relevant was found (D-12).
pub const NO_RELEVANT_CONTEXT_ANSWER: &str =
    "No relevant information was found in this knowledge base.";

/// Context assembled for answering a query.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryContext {
    /// Retrieved chunks with their relevance scores.
    pub chunks: Vec<RetrievedChunk>,

    /// Retrieved entities from the knowledge graph.
    pub entities: Vec<RetrievedEntity>,

    /// Retrieved relationships.
    pub relationships: Vec<RetrievedRelationship>,

    /// Total token count of the context.
    pub token_count: usize,

    /// Whether the context was truncated.
    pub is_truncated: bool,

    /// Retrieval metadata.
    pub metadata: HashMap<String, serde_json::Value>,
}

impl QueryContext {
    /// Create a new empty query context.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a retrieved chunk.
    pub fn add_chunk(&mut self, chunk: RetrievedChunk) {
        self.token_count += chunk.token_count;
        self.chunks.push(chunk);
    }

    /// Add a retrieved entity.
    pub fn add_entity(&mut self, entity: RetrievedEntity) {
        self.entities.push(entity);
    }

    /// Add a retrieved relationship.
    pub fn add_relationship(&mut self, rel: RetrievedRelationship) {
        self.relationships.push(rel);
    }

    /// Build a text representation for LLM context.
    pub fn to_context_string(&self) -> String {
        let mut parts = Vec::new();

        if !self.entities.is_empty() {
            parts.push("### Knowledge Graph Data (Entities)\n\n".to_string());
            for entity in &self.entities {
                let degree_info = if entity.degree > 0 {
                    format!(" [connections: {}]", entity.degree)
                } else {
                    String::new()
                };
                parts.push(format!(
                    "- **{}** ({}){}: {}\n",
                    entity.name, entity.entity_type, degree_info, entity.description
                ));
            }
            parts.push("\n".to_string());
        }

        if !self.relationships.is_empty() {
            parts.push("### Knowledge Graph Data (Relationships)\n\n".to_string());
            for rel in &self.relationships {
                if rel.description.is_empty() {
                    parts.push(format!(
                        "- {} --[{}]--> {}\n",
                        rel.source, rel.relation_type, rel.target
                    ));
                } else {
                    parts.push(format!(
                        "- {} --[{}]--> {}: {}\n",
                        rel.source, rel.relation_type, rel.target, rel.description
                    ));
                }
            }
            parts.push("\n".to_string());
        }

        if !self.chunks.is_empty() {
            parts.push("### Document Chunks\n\n".to_string());
            for (i, chunk) in self.chunks.iter().enumerate() {
                let ref_id = i + 1;
                parts.push(format!(
                    "[{}] (score: {:.3})\n{}\n\n",
                    ref_id, chunk.score, chunk.content
                ));
            }
        }

        parts.join("")
    }

    /// Check if the context is empty.
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty() && self.entities.is_empty() && self.relationships.is_empty()
    }

    /// Record that retrieval leg `leg` fell back (D-13).
    ///
    /// Appends `{"leg", "kind", "reason"}` to the JSON array under
    /// [`METADATA_FALLBACK`], creating the array only on the first entry, and
    /// skips an entry identical to one already recorded so a merged context
    /// never repeats a leg's entry.
    pub fn record_fallback(&mut self, leg: &str, kind: &str, reason: &str) {
        let entry = serde_json::json!({ "leg": leg, "kind": kind, "reason": reason });
        let slot = self
            .metadata
            .entry(METADATA_FALLBACK.to_string())
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        if let serde_json::Value::Array(entries) = slot {
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
    }

    /// The recorded fallback entries, in the order the legs were recorded.
    pub fn fallback_entries(&self) -> Vec<serde_json::Value> {
        match self.metadata.get(METADATA_FALLBACK) {
            Some(serde_json::Value::Array(entries)) => entries.clone(),
            _ => Vec::new(),
        }
    }

    /// Note that some search returned a tenant-eligible candidate (before the
    /// score filter). Internal marker read by the no-evidence gate.
    pub fn note_candidates_seen(&mut self) {
        self.metadata.insert(
            METADATA_CANDIDATES_SEEN.to_string(),
            serde_json::Value::Bool(true),
        );
    }

    /// Whether any search returned a tenant-eligible candidate.
    pub fn candidates_seen(&self) -> bool {
        self.metadata
            .get(METADATA_CANDIDATES_SEEN)
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// Carry another context's markers into this one (used by every merge).
    ///
    /// Appends the other context's fallback entries through
    /// [`QueryContext::record_fallback`] in their order, ORs
    /// `candidates_seen`, and copies any other metadata key this context lacks.
    pub fn merge_markers_from(&mut self, other: &QueryContext) {
        for entry in other.fallback_entries() {
            let field = |k: &str| entry.get(k).and_then(|v| v.as_str()).unwrap_or("");
            self.record_fallback(field("leg"), field("kind"), field("reason"));
        }
        if other.candidates_seen() {
            self.note_candidates_seen();
        }
        for (key, value) in &other.metadata {
            if key == METADATA_FALLBACK || key == METADATA_CANDIDATES_SEEN {
                continue;
            }
            self.metadata
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }

    /// Mark that the context holds nothing relevant and generation is skipped (D-11).
    pub fn mark_no_relevant_context(&mut self, code: &str, reason: &str) {
        self.metadata.insert(
            METADATA_NO_RELEVANT_CONTEXT.to_string(),
            serde_json::json!({ "code": code, "reason": reason }),
        );
    }

    /// The reason carried by the no-relevant-context marker, if set.
    pub fn no_relevant_context_reason(&self) -> Option<&str> {
        self.metadata
            .get(METADATA_NO_RELEVANT_CONTEXT)
            .and_then(|v| v.get("reason"))
            .and_then(|v| v.as_str())
    }

    /// The code carried by the no-relevant-context marker, if set.
    pub fn no_relevant_context_code(&self) -> Option<&str> {
        self.metadata
            .get(METADATA_NO_RELEVANT_CONTEXT)
            .and_then(|v| v.get("code"))
            .and_then(|v| v.as_str())
    }
}

/// A retrieved text chunk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievedChunk {
    /// Chunk identifier.
    pub id: String,

    /// Chunk content.
    pub content: String,

    /// Relevance score.
    pub score: f32,

    /// Source document ID.
    pub document_id: Option<String>,

    /// Token count.
    pub token_count: usize,

    /// Start line number in the document.
    pub start_line: Option<usize>,

    /// End line number in the document.
    pub end_line: Option<usize>,

    /// Chunk index in the document.
    pub chunk_index: Option<usize>,
}

impl RetrievedChunk {
    /// Create a new retrieved chunk.
    pub fn new(id: impl Into<String>, content: impl Into<String>, score: f32) -> Self {
        let content = content.into();
        let token_count = (content.len() as f32 / 4.0).ceil() as usize;
        Self {
            id: id.into(),
            content,
            score,
            document_id: None,
            token_count,
            start_line: None,
            end_line: None,
            chunk_index: None,
        }
    }

    /// Set the document ID.
    pub fn with_document_id(mut self, doc_id: impl Into<String>) -> Self {
        self.document_id = Some(doc_id.into());
        self
    }

    /// Set line numbers.
    pub fn with_lines(mut self, start: usize, end: usize) -> Self {
        self.start_line = Some(start);
        self.end_line = Some(end);
        self
    }

    /// Set chunk index.
    pub fn with_chunk_index(mut self, index: usize) -> Self {
        self.chunk_index = Some(index);
        self
    }
}

/// A retrieved entity from the knowledge graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievedEntity {
    /// Entity name.
    pub name: String,

    /// Entity type.
    pub entity_type: String,

    /// Entity description.
    pub description: String,

    /// Relevance score.
    pub score: f32,

    /// Number of connections in the graph.
    pub degree: usize,

    /// Source chunk IDs where this entity was mentioned (for citations).
    #[serde(default)]
    pub source_chunk_ids: Vec<String>,

    /// Source document ID.
    #[serde(default)]
    pub source_document_id: Option<String>,

    /// Original file path of the source document.
    #[serde(default)]
    pub source_file_path: Option<String>,
}

impl RetrievedEntity {
    /// Create a new retrieved entity.
    pub fn new(
        name: impl Into<String>,
        entity_type: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            entity_type: entity_type.into(),
            description: description.into(),
            score: 0.0,
            degree: 0,
            source_chunk_ids: Vec::new(),
            source_document_id: None,
            source_file_path: None,
        }
    }

    /// Set the score.
    pub fn with_score(mut self, score: f32) -> Self {
        self.score = score;
        self
    }

    /// Set the degree.
    pub fn with_degree(mut self, degree: usize) -> Self {
        self.degree = degree;
        self
    }

    /// Set source chunk IDs.
    pub fn with_source_chunk_ids(mut self, chunk_ids: Vec<String>) -> Self {
        self.source_chunk_ids = chunk_ids;
        self
    }

    /// Set source document ID.
    pub fn with_source_document_id(mut self, doc_id: impl Into<String>) -> Self {
        self.source_document_id = Some(doc_id.into());
        self
    }

    /// Set source file path.
    pub fn with_source_file_path(mut self, file_path: impl Into<String>) -> Self {
        self.source_file_path = Some(file_path.into());
        self
    }
}

/// A retrieved relationship.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievedRelationship {
    /// Source entity.
    pub source: String,

    /// Target entity.
    pub target: String,

    /// Relationship type.
    pub relation_type: String,

    /// Relationship description.
    pub description: String,

    /// Relevance score.
    pub score: f32,

    /// Source chunk ID where this relationship was extracted (for citations).
    #[serde(default)]
    pub source_chunk_id: Option<String>,

    /// Source document ID.
    #[serde(default)]
    pub source_document_id: Option<String>,

    /// Original file path of the source document.
    #[serde(default)]
    pub source_file_path: Option<String>,
}

impl RetrievedRelationship {
    /// Create a new retrieved relationship.
    pub fn new(
        source: impl Into<String>,
        target: impl Into<String>,
        relation_type: impl Into<String>,
    ) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            relation_type: relation_type.into(),
            description: String::new(),
            score: 0.0,
            source_chunk_id: None,
            source_document_id: None,
            source_file_path: None,
        }
    }

    /// Set the description.
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = desc.into();
        self
    }

    /// Set the score.
    pub fn with_score(mut self, score: f32) -> Self {
        self.score = score;
        self
    }

    /// Set source chunk ID.
    pub fn with_source_chunk_id(mut self, chunk_id: impl Into<String>) -> Self {
        self.source_chunk_id = Some(chunk_id.into());
        self
    }

    /// Set source document ID.
    pub fn with_source_document_id(mut self, doc_id: impl Into<String>) -> Self {
        self.source_document_id = Some(doc_id.into());
        self
    }

    /// Set source file path.
    pub fn with_source_file_path(mut self, file_path: impl Into<String>) -> Self {
        self.source_file_path = Some(file_path.into());
        self
    }
}

/// Context retrieved from storage.
#[derive(Debug, Clone, Default)]
pub struct RetrievedContext {
    /// Vector search results.
    pub vector_results: Vec<(String, f32)>,

    /// Graph entities.
    pub graph_entities: Vec<String>,

    /// Graph relationships.
    pub graph_edges: Vec<(String, String, String)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_query_context_building() {
        let mut ctx = QueryContext::new();

        ctx.add_chunk(RetrievedChunk::new("c1", "Hello world", 0.9));
        ctx.add_entity(RetrievedEntity::new("Alice", "PERSON", "A person"));
        ctx.add_relationship(RetrievedRelationship::new("Alice", "Bob", "KNOWS"));

        assert!(!ctx.is_empty());
        assert_eq!(ctx.chunks.len(), 1);
        assert_eq!(ctx.entities.len(), 1);
        assert_eq!(ctx.relationships.len(), 1);
    }

    #[test]
    fn test_context_to_string() {
        let mut ctx = QueryContext::new();
        ctx.add_chunk(RetrievedChunk::new("c1", "Test content", 0.85));
        ctx.add_entity(RetrievedEntity::new("Test", "CONCEPT", "A test concept"));

        let s = ctx.to_context_string();

        assert!(s.contains("Document Chunks"));
        assert!(s.contains("Test content"));
        assert!(s.contains("Knowledge Graph Data (Entities)"));
    }

    #[test]
    fn test_retrieved_chunk_builder() {
        let chunk = RetrievedChunk::new("id", "content", 0.95).with_document_id("doc-1");

        assert_eq!(chunk.document_id, Some("doc-1".to_string()));
        assert_eq!(chunk.score, 0.95);
    }

    #[test]
    fn test_retrieved_entity_source_tracking() {
        let entity = RetrievedEntity::new("Sarah Chen", "PERSON", "Lead researcher")
            .with_source_chunk_ids(vec!["chunk-001".to_string(), "chunk-002".to_string()])
            .with_source_document_id("doc-abc123")
            .with_source_file_path("/documents/research.pdf");

        assert_eq!(entity.source_chunk_ids.len(), 2);
        assert!(entity.source_chunk_ids.contains(&"chunk-001".to_string()));
        assert!(entity.source_chunk_ids.contains(&"chunk-002".to_string()));
        assert_eq!(entity.source_document_id, Some("doc-abc123".to_string()));
        assert_eq!(
            entity.source_file_path,
            Some("/documents/research.pdf".to_string())
        );
    }

    #[test]
    fn test_retrieved_relationship_source_tracking() {
        let rel = RetrievedRelationship::new("Alice", "Bob", "KNOWS")
            .with_source_chunk_id("chunk-005")
            .with_source_document_id("doc-xyz789")
            .with_source_file_path("/documents/team.md");

        assert_eq!(rel.source_chunk_id, Some("chunk-005".to_string()));
        assert_eq!(rel.source_document_id, Some("doc-xyz789".to_string()));
        assert_eq!(rel.source_file_path, Some("/documents/team.md".to_string()));
    }

    #[test]
    fn record_fallback_creates_the_array_on_first_entry_only() {
        let mut ctx = QueryContext::new();
        assert!(!ctx.metadata.contains_key(METADATA_FALLBACK));
        assert!(ctx.fallback_entries().is_empty());

        ctx.record_fallback(
            "local",
            FALLBACK_KIND_CHUNK_SEARCH,
            REASON_NO_ENTITY_VECTORS,
        );
        assert_eq!(
            ctx.fallback_entries(),
            vec![serde_json::json!({
                "leg": "local",
                "kind": "chunk_search",
                "reason": "no_entity_vectors"
            })]
        );
    }

    #[test]
    fn record_fallback_skips_an_identical_entry() {
        let mut ctx = QueryContext::new();
        ctx.record_fallback(
            "local",
            FALLBACK_KIND_CHUNK_SEARCH,
            REASON_NO_ENTITY_VECTORS,
        );
        ctx.record_fallback(
            "local",
            FALLBACK_KIND_CHUNK_SEARCH,
            REASON_NO_ENTITY_VECTORS,
        );
        assert_eq!(ctx.fallback_entries().len(), 1);

        // Same leg, different reason is a different entry.
        ctx.record_fallback(
            "local",
            FALLBACK_KIND_CHUNK_SEARCH,
            REASON_NO_ENTITY_AT_OR_ABOVE_MIN_SCORE,
        );
        assert_eq!(ctx.fallback_entries().len(), 2);
    }

    #[test]
    fn merge_markers_keeps_leg_order_and_does_not_repeat_entries() {
        let mut local = QueryContext::new();
        local.record_fallback(
            "local",
            FALLBACK_KIND_CHUNK_SEARCH,
            REASON_NO_ENTITY_VECTORS,
        );
        let mut global = QueryContext::new();
        global.record_fallback(
            "global",
            FALLBACK_KIND_CHUNK_SEARCH,
            REASON_NO_RELATIONSHIP_VECTORS,
        );
        global.note_candidates_seen();

        let mut merged = QueryContext::new();
        merged.merge_markers_from(&local);
        merged.merge_markers_from(&global);
        merged.merge_markers_from(&local); // a second merge repeats nothing

        let legs: Vec<String> = merged
            .fallback_entries()
            .iter()
            .map(|e| e["leg"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(legs, vec!["local", "global"]);
        assert!(merged.candidates_seen());
    }

    #[test]
    fn merge_markers_copies_only_missing_foreign_keys() {
        let mut other = QueryContext::new();
        other
            .metadata
            .insert("custom".to_string(), serde_json::json!("theirs"));
        let mut ctx = QueryContext::new();
        ctx.metadata
            .insert("custom".to_string(), serde_json::json!("mine"));
        ctx.merge_markers_from(&other);
        assert_eq!(ctx.metadata["custom"], serde_json::json!("mine"));

        let mut empty = QueryContext::new();
        empty.merge_markers_from(&other);
        assert_eq!(empty.metadata["custom"], serde_json::json!("theirs"));
        // No leg fell back: no `fallback` key at all.
        assert!(!empty.metadata.contains_key(METADATA_FALLBACK));
    }

    #[test]
    fn no_relevant_context_marker_round_trips_code_and_reason() {
        let mut ctx = QueryContext::new();
        assert_eq!(ctx.no_relevant_context_code(), None);
        assert_eq!(ctx.no_relevant_context_reason(), None);

        ctx.mark_no_relevant_context(NO_EVIDENCE_BELOW_MIN_SCORE, "nothing above 0.1");
        assert_eq!(
            ctx.no_relevant_context_code(),
            Some("no_evidence_at_or_above_min_score")
        );
        assert_eq!(ctx.no_relevant_context_reason(), Some("nothing above 0.1"));
    }

    #[test]
    fn candidates_seen_defaults_to_false() {
        let mut ctx = QueryContext::new();
        assert!(!ctx.candidates_seen());
        ctx.note_candidates_seen();
        assert!(ctx.candidates_seen());
    }
}
