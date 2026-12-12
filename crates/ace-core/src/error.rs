use thiserror::Error;

#[derive(Debug, Error)]
pub enum AceError {
    #[error("[ERR_FORBIDDEN_ROOT] Refusing to index forbidden or unmarked root directory: {0}")]
    ForbiddenRoot(String),

    #[error("[ERR_PATH_TRAVERSAL] Path escapes workspace root: {0}")]
    PathTraversal(String),

    #[error("[ERR_REGEX_INVALID] Invalid regex pattern: {0}")]
    RegexInvalid(String),

    #[error("[ERR_SYMBOL_NOT_FOUND] Symbol not found: {0}")]
    SymbolNotFound(String),

    #[error("[ERR_INDEX_BUILDING] Initial index is still building ({0}); retry shortly or use mode=\"lexical\"")]
    IndexBuilding(String),

    #[error("[ERR_STORAGE] Storage error: {0}")]
    Storage(String),

    #[error("[ERR_IO] IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("[ERR_INTERNAL] {0}")]
    Internal(String),
}

pub type AceResult<T> = Result<T, AceError>;
