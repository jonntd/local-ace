use regex::Regex;
use std::sync::OnceLock;

struct SecretPatterns {
    pem: Regex,
    known_tokens: Regex,
    kv_secret: Regex,
}

fn patterns() -> &'static SecretPatterns {
    static PATTERNS: OnceLock<SecretPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| SecretPatterns {
        pem: Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----").unwrap(),
        known_tokens: Regex::new(r"\b(AKIA[0-9A-Z]{16}|sk-[A-Za-z0-9_-]{20,}|ghp_[A-Za-z0-9]{36}|gho_[A-Za-z0-9]{36}|xox[baprs]-[A-Za-z0-9-]{10,}|AIza[0-9A-Za-z_-]{35})\b").unwrap(),
        kv_secret: Regex::new(r#"(?i)(api_key|secret|password|passwd|token|private_key)\s*[:=]\s*["']([^"'\s]{16,})["']"#).unwrap(),
    })
}

fn shannon_entropy(s: &str) -> f64 {
    let mut counts = [0usize; 256];
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return 0.0;
    }
    for &b in bytes {
        counts[b as usize] += 1;
    }
    let len = bytes.len() as f64;
    let mut entropy = 0.0;
    for &c in &counts {
        if c > 0 {
            let p = c as f64 / len;
            entropy -= p * p.log2();
        }
    }
    entropy
}

pub fn sanitize_for_remote(input: &str) -> String {
    let p = patterns();
    let step1 = p.pem.replace_all(input, "<REDACTED_PRIVATE_KEY>");
    let step2 = p.known_tokens.replace_all(&step1, "<REDACTED_SECRET>");
    let step3 = p.kv_secret.replace_all(&step2, |caps: &regex::Captures| {
        let key = &caps[1];
        let val = &caps[2];
        if shannon_entropy(val) > 3.6 {
            format!("{}=\"<REDACTED_SECRET>\"", key)
        } else {
            caps[0].to_string()
        }
    });
    step3.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redacts_secrets() {
        let raw = "const key = \"sk-proj-abc1234567890XYZ987654321\"; let aws = \"AKIAIOSFODNN7EXAMPLE\";";
        let clean = sanitize_for_remote(raw);
        assert!(!clean.contains("sk-proj-"));
        assert!(!clean.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(clean.contains("<REDACTED_SECRET>"));
    }
}
