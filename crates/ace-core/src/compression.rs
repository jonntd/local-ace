use std::collections::HashMap;

use crate::text::is_cjk;

pub fn estimate_tokens(text: &str) -> usize {
    let mut ascii = 0usize;
    let mut cjk = 0usize;
    let mut other = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else if is_cjk(ch) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    ((0.28 * ascii as f64) + (1.5 * cjk as f64) + (0.5 * other as f64)).ceil() as usize
}

pub fn compress_paths(paths: &[String]) -> (Option<String>, Vec<String>) {
    // Normalise before the early return, not after: the caller prints these paths, and the
    // separator used to depend on the hit count -- two hits kept the platform's `\`, three
    // hits got `/`. Same reply, two different spellings of the same path.
    let normalized: Vec<String> = paths.iter().map(|p| p.replace('\\', "/")).collect();
    if paths.len() < 3 {
        return (None, normalized);
    }
    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    for p in &normalized {
        if let Some(idx) = p.rfind('/') {
            let dir = &p[..=idx];
            if dir.len() > 8 {
                *dir_counts.entry(dir.to_string()).or_insert(0) += 1;
            }
        }
    }
    let mut candidates: Vec<(String, usize)> = dir_counts
        .into_iter()
        .filter(|(_, count)| *count >= 2)
        .collect();
    // Break score ties on the directory name: candidates come from a `HashMap`, whose
    // iteration order is randomised per process, so equal scores otherwise swap aliases
    // and can keep a different eight after `truncate`.
    candidates.sort_by(|a, b| {
        (b.1 * b.0.len())
            .cmp(&(a.1 * a.0.len()))
            .then_with(|| a.0.cmp(&b.0))
    });
    candidates.truncate(8);
    if candidates.is_empty() {
        return (None, normalized);
    }
    let mut dict: Vec<(String, String)> = candidates
        .into_iter()
        .enumerate()
        .map(|(i, (dir, _))| (format!("${}", i + 1), dir))
        .collect();
    let header = format!(
        "@dirs: {}",
        dict.iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("  ")
    );
    dict.sort_by_key(|(_, dir)| std::cmp::Reverse(dir.len()));
    let compressed = normalized
        .into_iter()
        .map(|p| {
            for (alias, dir) in &dict {
                if let Some(rest) = p.strip_prefix(dir.as_str()) {
                    return format!("{}{}", alias, rest);
                }
            }
            p
        })
        .collect();
    (Some(header), compressed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compress_paths_reduces_length() {
        let paths = vec![
            "crates/ace-engine/src/retrieval/pipeline.rs".to_string(),
            "crates/ace-engine/src/retrieval/packer.rs".to_string(),
            "crates/ace-engine/src/storage/sqlite.rs".to_string(),
            "crates/ace-engine/src/storage/simd.rs".to_string(),
        ];
        let (header, out) = compress_paths(&paths);
        assert!(header.is_some());
        assert_eq!(out[0], "$1pipeline.rs");
        assert_eq!(out[2], "$2sqlite.rs");
    }

    #[test]
    fn test_estimate_tokens_mixed() {
        let tok = estimate_tokens("fn hello_world() {} // 你好世界");
        assert!((10..=20).contains(&tok));
    }

    /// Directories that score the same (`count * len`) are common, and candidates came
    /// from a `HashMap`, so equal scores were ordered by its random iteration state:
    /// the same query could print `$1=d1/` in one process and `$1=d2/` in the next, and
    /// `truncate(8)` could keep a different eight. Ties must break on the directory name.
    #[test]
    fn test_equal_scoring_directories_get_a_deterministic_alias_order() {
        let dirs = [
            "directory_1",
            "directory_2",
            "directory_3",
            "directory_4",
            "directory_5",
            "directory_6",
            "directory_7",
            "directory_8",
            "directory_9",
        ];
        let paths: Vec<String> = dirs
            .iter()
            .flat_map(|d| [format!("{d}/a.rs"), format!("{d}/b.rs")])
            .collect();
        let (header, _) = compress_paths(&paths);
        let header = header.expect("paired directories earn a dictionary");
        let expected = format!(
            "@dirs: {}",
            dirs.iter()
                .take(8)
                .enumerate()
                .map(|(i, d)| format!("${}={}/", i + 1, d))
                .collect::<Vec<_>>()
                .join("  ")
        );
        assert_eq!(header, expected);
    }

    /// Windows paths reached the caller with `\` in a two-hit reply and `/` in a three-hit one,
    /// because only the compressing branch normalised. The separator must not depend on how
    /// many hits happened to come back.
    #[test]
    fn test_a_short_reply_normalises_paths_the_same_way_a_long_one_does() {
        let short = vec![r"src\a.rs".to_string(), r"src\b.rs".to_string()];
        let (header, out) = compress_paths(&short);
        assert!(header.is_none(), "two paths are not worth a dictionary");
        assert_eq!(out, vec!["src/a.rs".to_string(), "src/b.rs".to_string()]);

        let long = vec![
            r"crates\engine\src\a.rs".to_string(),
            r"crates\engine\src\b.rs".to_string(),
            r"crates\engine\src\c.rs".to_string(),
        ];
        let (header, out) = compress_paths(&long);
        assert!(header.is_some());
        assert!(out.iter().all(|p| !p.contains('\\')), "got {out:?}");
    }
}
