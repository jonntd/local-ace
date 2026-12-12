use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolRecord {
    pub id: i64,
    pub file_id: i64,
    pub rel_path: String,
    pub parent_symbol_id: Option<i64>,
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub signature: String,
    pub visibility: String,
    pub start_line: u32,
    pub end_line: u32,
    pub start_byte: usize,
    pub end_byte: usize,
    pub arity: Option<u32>,
    pub scip_symbol: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkRecord {
    pub id: i64,
    pub file_id: i64,
    pub primary_symbol_id: Option<i64>,
    pub rel_path: String,
    pub symbol_name: String,
    pub start_line: u32,
    pub end_line: u32,
    pub start_byte: usize,
    pub end_byte: usize,
    pub non_ws_chars: usize,
    pub content: String,
    pub pretokenized: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeRecord {
    pub src_file_path: String,
    pub src_symbol_name: Option<String>,
    pub dst_file_path: Option<String>,
    pub dst_symbol_name: String,
    pub edge_kind: String,
    pub call_line: u32,
    pub confidence: f32,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitDecisionRecord {
    pub commit_hash: String,
    pub author_time: i64,
    pub decision_type: String,
    pub subject: String,
    pub rel_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub chunk_id: i64,
    pub file_id: i64,
    pub symbol_id: Option<i64>,
    pub rel_path: String,
    pub symbol_name: String,
    pub signature: String,
    pub start_line: u32,
    pub end_line: u32,
    pub content: String,
    pub score: f64,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStats {
    pub workspace_root: String,
    pub storage_tier: String,
    pub total_files: usize,
    pub total_symbols: usize,
    pub total_chunks: usize,
    pub cached_embeddings: usize,
    pub total_edges: usize,
    pub scip_edges: usize,
    /// Edges whose target symbol was identified.
    pub edges_resolved: usize,
    /// Calls with no receiver (`foo()`) -- a local function, an enum variant, or an
    /// associated function. These are the calls that *can* resolve inside the workspace.
    pub edges_bare: usize,
    /// Bare calls for which a symbol with that name exists somewhere in the workspace.
    ///
    /// This is the honest denominator: `Ok(..)` and `Some(..)` have no definition here and
    /// never will, and counting them as misses says nothing about the graph. Measured
    /// against this denominator the cascade resolves every bare call that could resolve.
    pub edges_bare_resolvable: usize,
    pub edges_bare_resolved: usize,
    /// Calls with a receiver (`x.foo()`). Most are `std` or external-crate methods with no
    /// definition here; the ones on workspace types are what the type level is for.
    pub edges_method: usize,
    pub edges_method_resolved: usize,
    pub git_decisions: usize,
    pub embedding_provider: String,
    pub dirty_files: usize,
    /// Chunks still queued for embedding. Non-zero after an interrupted run; drained on the
    /// next `index` or `sync_now`.
    pub outbox_pending: usize,
}
