/// The single definition of "this character is CJK" for the whole workspace.
///
/// Three call sites need the answer and they used to disagree: the tokenizer
/// (`parse/tokenizer.rs`), the token estimator (`compression.rs`), and the two query-shape
/// heuristics in `retrieval/pipeline.rs`. The first two covered four ranges; the pipeline
/// ones covered only `4E00..=9FFF`. A Japanese or Korean query therefore had `has_cjk=false`
/// when the pipeline picked its RRF weights and decided whether to split clauses, while the
/// same query was tokenized and budgeted as CJK one call later. One query, two answers.
///
/// The ranges are the same four the tokenizer already shipped with; this module only makes
/// them the one place that can drift.
#[inline]
pub fn is_cjk(ch: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&ch)       // CJK Unified Ideographs
        || ('\u{3400}'..='\u{4DBF}').contains(&ch) // CJK Extension A
        || ('\u{3040}'..='\u{30FF}').contains(&ch) // Hiragana + Katakana
        || ('\u{AC00}'..='\u{D7AF}').contains(&ch) // Hangul syllables
}

/// True when any character in `text` is CJK. Used by the query-shape heuristics, which care
/// about the whole query rather than a single character.
#[inline]
pub fn contains_cjk(text: &str) -> bool {
    text.chars().any(is_cjk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_four_ranges_the_tokenizer_always_used() {
        assert!(is_cjk('中'), "CJK Unified Ideographs");
        assert!(is_cjk('\u{3400}'), "CJK Extension A");
        assert!(is_cjk('あ'), "Hiragana");
        assert!(is_cjk('ア'), "Katakana");
        assert!(is_cjk('한'), "Hangul");
    }

    #[test]
    fn test_ascii_and_punctuation_are_not_cjk() {
        assert!(!is_cjk('a'));
        assert!(!is_cjk('_'));
        assert!(
            !is_cjk('，'),
            "fullwidth comma is punctuation, not a CJK ideograph"
        );
    }

    /// The bug this module fixes: the pipeline used to answer `false` here, so a Japanese or
    /// Korean question was weighted as if it were an ASCII one while still being tokenized
    /// and budgeted as CJK.
    #[test]
    fn test_a_japanese_query_is_cjk_everywhere() {
        assert!(contains_cjk("トークナイザー"));
        assert!(contains_cjk("한국어"));
        assert!(!contains_cjk("tokenize the input"));
    }
}
