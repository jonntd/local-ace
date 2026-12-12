pub fn tokenize_code_and_cjk(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut ascii_buf = String::new();
    let mut cjk_buf: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        let lower_full = buf.to_ascii_lowercase();
        if lower_full.len() >= 2 {
            out.push(lower_full);
        }
        for part in buf.split('_').filter(|s| !s.is_empty()) {
            let mut cur = String::new();
            let chars: Vec<char> = part.chars().collect();
            for i in 0..chars.len() {
                let c = chars[i];
                let prev_lower = i > 0 && chars[i - 1].is_ascii_lowercase();
                let next_lower = i + 1 < chars.len() && chars[i + 1].is_ascii_lowercase();
                if i > 0 && c.is_ascii_uppercase() && (prev_lower || next_lower) && !cur.is_empty() {
                    let sub = cur.to_ascii_lowercase();
                    if sub.len() >= 2 {
                        out.push(sub);
                    }
                    cur.clear();
                }
                cur.push(c);
            }
            let sub = cur.to_ascii_lowercase();
            if sub.len() >= 2 {
                out.push(sub);
            }
        }
        buf.clear();
    };

    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        for &c in buf.iter() {
            out.push(c.to_string());
        }
        for w in buf.windows(2) {
            let mut s = String::with_capacity(6);
            s.push(w[0]);
            s.push(w[1]);
            out.push(s);
        }
        buf.clear();
    };

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk_buf, &mut tokens);
            ascii_buf.push(ch);
        } else if is_cjk(ch) {
            flush_ascii(&mut ascii_buf, &mut tokens);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut tokens);
            flush_cjk(&mut cjk_buf, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_buf, &mut tokens);
    flush_cjk(&mut cjk_buf, &mut tokens);
    tokens
}

pub fn pretokenize_text(input: &str) -> String {
    tokenize_code_and_cjk(input).join(" ")
}

pub fn build_safe_fts5_query(query: &str) -> String {
    let mut terms = tokenize_code_and_cjk(query);
    terms.sort();
    terms.dedup();
    terms
        .into_iter()
        .take(24)
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

#[inline]
fn is_cjk(ch: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&ch)
        || ('\u{3400}'..='\u{4DBF}').contains(&ch)
        || ('\u{3040}'..='\u{30FF}').contains(&ch)
        || ('\u{AC00}'..='\u{D7AF}').contains(&ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_camel_and_cjk_tokenization() {
        let toks = tokenize_code_and_cjk("parseHTTPRequest 鉴权回调");
        assert!(toks.contains(&"http".to_string()));
        assert!(toks.contains(&"request".to_string()));
        assert!(toks.contains(&"鉴权".to_string()));
        assert!(toks.contains(&"回调".to_string()));
    }
}
