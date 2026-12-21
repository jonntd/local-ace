use regex::Regex;
use std::sync::OnceLock;

struct SecretPatterns {
    pem: Option<Regex>,
    known_tokens: Option<Regex>,
    kv_secret: Option<Regex>,
}

fn patterns() -> &'static SecretPatterns {
    static PATTERNS: OnceLock<SecretPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| SecretPatterns {
        // Redact through the matching END marker when present, or to end-of-input when a
        // private key is truncated or split across chunks.
        pem: Regex::new(
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:.*?-----END [A-Z0-9 ]*PRIVATE KEY-----|.*)",
        )
        .ok(),
        known_tokens: Regex::new(
            r"\b((?:AKIA|ASIA)[0-9A-Z]{16}|sk-[A-Za-z0-9_-]{20,}|gh[pousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{22,}|glpat-[A-Za-z0-9_-]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|AIza[0-9A-Za-z_-]{35})\b",
        )
        .ok(),
        // Allow an optional closing quote around keys (JSON/YAML/TOML) and spaces inside
        // quoted secret values; entropy filtering below still screens out low-entropy text.
        kv_secret: Regex::new(
            r#"(?i)(api_key|secret|password|passwd|token|private_key)["']?\s*[:=]\s*["']([^"']{16,})["']"#,
        )
        .ok(),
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
    let step1 = match &p.pem {
        Some(re) => re.replace_all(input, "<REDACTED_PRIVATE_KEY>").into_owned(),
        None => input.to_string(),
    };
    let step2 = match &p.known_tokens {
        Some(re) => re.replace_all(&step1, "<REDACTED_SECRET>").into_owned(),
        None => step1,
    };
    let step3 = match &p.kv_secret {
        Some(re) => re
            .replace_all(&step2, |caps: &regex::Captures| {
                let key = &caps[1];
                let val = &caps[2];
                if shannon_entropy(val) > 3.6 {
                    format!("{}=\"<REDACTED_SECRET>\"", key)
                } else {
                    caps[0].to_string()
                }
            })
            .into_owned(),
        None => step2,
    };
    step3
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

    #[test]
    fn test_redacts_quoted_json_keys_and_spaced_secrets() {
        let raw = r#"{"api_key": "AbCdEfGhIjKlMnOpQrSt1234", "password": "Tr0ub4dor & 3!! xY9z"}"#;
        let clean = sanitize_for_remote(raw);
        assert!(!clean.contains("AbCdEfGhIjKlMnOpQrSt1234"), "got: {clean}");
        assert!(!clean.contains("Tr0ub4dor"), "got: {clean}");
        assert!(clean.contains("<REDACTED_SECRET>"));
    }

    #[test]
    fn test_redacts_truncated_pem_and_preserves_trailing_code_on_closed_pem() {
        let truncated = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA1234567890";
        let clean_trunc = sanitize_for_remote(truncated);
        assert_eq!(clean_trunc, "<REDACTED_PRIVATE_KEY>");

        let closed =
            "-----BEGIN RSA PRIVATE KEY-----\nMIIE\n-----END RSA PRIVATE KEY-----\nfn ok() {}";
        let clean_closed = sanitize_for_remote(closed);
        assert_eq!(clean_closed, "<REDACTED_PRIVATE_KEY>\nfn ok() {}");
    }
}
