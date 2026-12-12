use std::collections::HashMap;

pub fn estimate_tokens(text: &str) -> usize {
    let mut ascii = 0usize;
    let mut cjk = 0usize;
    let mut other = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else if ('\u{4E00}'..='\u{9FFF}').contains(&ch)
            || ('\u{3400}'..='\u{4DBF}').contains(&ch)
            || ('\u{3040}'..='\u{30FF}').contains(&ch)
            || ('\u{AC00}'..='\u{D7AF}').contains(&ch)
        {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    ((0.28 * ascii as f64) + (1.5 * cjk as f64) + (0.5 * other as f64)).ceil() as usize
}

pub fn compress_paths(paths: &[String]) -> (Option<String>, Vec<String>) {
    if paths.len() < 3 {
        return (None, paths.to_vec());
    }
    let normalized: Vec<String> = paths.iter().map(|p| p.replace('\\', "/")).collect();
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
    candidates.sort_by_key(|(dir, count)| std::cmp::Reverse(count * dir.len()));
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
}
