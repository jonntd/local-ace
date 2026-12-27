pub mod call_path;
pub mod impact;
pub mod pagerank;
pub mod report;
pub mod scip_import;

/// Normalize a user- or git-supplied relative path to forward slashes without leading `./`.
pub fn normalize_rel_path(raw: &str) -> String {
    let s = raw.trim().replace('\\', "/");
    s.strip_prefix("./").unwrap_or(&s).to_string()
}
