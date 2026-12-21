use ace_core::compression::{compress_paths, estimate_tokens};
use ace_core::model::SearchHit;
use std::collections::HashMap;

/// Footer appended to every packed reply so the caller knows the next move.
const PEEK_FOOTER: &str =
    "Next: call ace_symbol_outline(symbol_ids=[...]) to read exact source bodies, or re-run with detail=\"full\".\n";

pub fn format_peek(
    hits: &[SearchHit],
    mode_label: &str,
    max_tokens: usize,
    enable_compression: bool,
    staleness_banner: Option<&str>,
) -> String {
    let mut out = String::new();
    if let Some(banner) = staleness_banner {
        out.push_str(banner);
        out.push('\n');
    }
    let paths: Vec<String> = hits.iter().map(|h| h.rel_path.clone()).collect();
    let (dir_header, comp_paths) = if enable_compression {
        compress_paths(&paths)
    } else {
        (None, paths)
    };

    // Reserve the cost of the wrapper we append *after* packing, instead of guessing at
    // it. The old hardcoded `+40` was smaller than the header plus the footer (~44 tok),
    // so a reply advertised as "<=600 tokens" could land at 605.
    //
    // The header prints `used`, which the budget check keeps at or below `max_tokens`,
    // so probing with `max_tokens` gives an upper bound on its digit count.
    let header_probe = format!(
        "@mode: {} | hits: {} (showing {}, ~{} tok)\n",
        mode_label,
        hits.len(),
        hits.len(),
        max_tokens
    );
    let mut lines = Vec::new();
    let mut used =
        estimate_tokens(&out) + estimate_tokens(&header_probe) + estimate_tokens(PEEK_FOOTER);
    if let Some(ref dh) = dir_header {
        used += estimate_tokens(dh);
    }

    for (idx, (h, cp)) in hits.iter().zip(comp_paths.iter()).enumerate() {
        let id_tag = h
            .symbol_id
            .map(|id| format!("id:{} ", id))
            .unwrap_or_default();
        let first_line = h
            .content
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        let snippet: String = first_line.chars().take(90).collect();
        let entry = format!(
            "[{}] {}{}:{}-{} {} score={:.3} [{}]\n    \"{}\"",
            idx + 1,
            id_tag,
            cp,
            h.start_line,
            h.end_line,
            h.symbol_name,
            h.score,
            h.sources.join(","),
            snippet
        );
        let cost = estimate_tokens(&entry);
        // Always emit the first entry: an empty reply tells the caller nothing and
        // costs them a retry.
        if !lines.is_empty() && used + cost > max_tokens {
            break;
        }
        used += cost;
        lines.push(entry);
    }

    out.push_str(&format!(
        "@mode: {} | hits: {} (showing {}, ~{} tok)\n",
        mode_label,
        hits.len(),
        lines.len(),
        used
    ));
    if let Some(dh) = dir_header {
        out.push_str(&dh);
        out.push('\n');
    }
    for l in lines {
        out.push_str(&l);
        out.push('\n');
    }
    out.push_str(PEEK_FOOTER);
    out
}

pub fn format_full(
    hits: &[SearchHit],
    mode_label: &str,
    max_tokens: usize,
    max_chunks_per_file: usize,
    enable_compression: bool,
    staleness_banner: Option<&str>,
) -> String {
    let mut out = String::new();
    if let Some(banner) = staleness_banner {
        out.push_str(banner);
        out.push('\n');
    }
    // PRD §7.2: overlapping or near-adjacent blocks from the same file are merged into one
    // interval. Two chunks of the same function used to be printed twice, paying for the
    // shared lines twice and making the caller stitch the pieces back together.
    let blocks = merge_blocks(hits, MERGE_GAP_LINES);
    let paths: Vec<String> = blocks.iter().map(|b| b.rel_path.clone()).collect();
    let (dir_header, comp_paths) = if enable_compression {
        compress_paths(&paths)
    } else {
        (None, paths)
    };

    let mut per_file: HashMap<String, usize> = HashMap::new();
    let mut packed_blocks = Vec::new();
    let mut overflow_peek = Vec::new();
    // The "More Matches" index is part of the reply, so its cost belongs in the budget.
    // It used to be appended after the fact -- up to five uncounted lines, which is how
    // a reply could sail past `max_tokens` while claiming to respect it. Blocks now pack
    // against `max_tokens - OVERFLOW_RESERVE_TOKENS`, and the index spends the reserve.
    let header_probe = format!(
        "@mode: {} | packed: {} blocks / {} chunks (~{} / {} tok) | omitted: {}\n",
        mode_label,
        blocks.len(),
        blocks.len(),
        max_tokens,
        max_tokens,
        hits.len()
    );
    let block_budget = max_tokens.saturating_sub(OVERFLOW_RESERVE_TOKENS);
    let mut used = estimate_tokens(&out) + estimate_tokens(&header_probe);
    let mut packed_chunks = 0usize;
    if let Some(ref dh) = dir_header {
        used += estimate_tokens(dh);
    }

    for (idx, (b, cp)) in blocks.iter().zip(comp_paths.iter()).enumerate() {
        let count = per_file.entry(b.rel_path.clone()).or_insert(0);
        if *count >= max_chunks_per_file {
            continue;
        }
        let heading = format!(
            "\n=== [{}] {}:{}-{} ({}, score={:.3}) ===\n",
            idx + 1,
            cp,
            b.start_line,
            b.end_line,
            b.symbol_name,
            b.score
        );
        let whole = format!("{}{}\n", heading, b.content);
        let cost = estimate_tokens(&whole);

        if used + cost > block_budget {
            if !packed_blocks.is_empty() {
                if overflow_peek.len() < MAX_OVERFLOW_LINES {
                    overflow_peek.push(format!(
                        "[{}] {}:{}-{} {} (score={:.3})",
                        idx + 1,
                        cp,
                        b.start_line,
                        b.end_line,
                        b.symbol_name,
                        b.score
                    ));
                }
                continue;
            }
            // The first block is always emitted -- an empty reply is worse than a cut
            // one -- but its *body* still has to fit. A single 40-line function can cost more
            // than the whole budget, and emitting it whole used to overrun the promise
            // by 50+ tokens with no way for the caller to know. The heading is the one
            // unconditional part: it is what makes the reply identifiable, and dropping it
            // would leave the caller holding lines of source with no file or line number.
            // So `budget == 0` yields the heading alone, which is the floor of this function.
            let trimmed = fit_first_block(&heading, &b.content, block_budget.saturating_sub(used));
            *count += 1;
            used += estimate_tokens(&trimmed);
            // `b.members`, not 1: the block may have been merged from several chunks, and the
            // header's "packed: N blocks / M chunks" line under-reported every merge.
            packed_chunks += b.members;
            packed_blocks.push(trimmed);
            continue;
        }

        *count += 1;
        used += cost;
        packed_chunks += b.members;
        packed_blocks.push(whole);
    }

    // Build the overflow index before the header so the printed token count covers it.
    let mut overflow_section = String::new();
    if !overflow_peek.is_empty() {
        let mut section = String::from("\n=== More Matches (peek) ===\n");
        let mut overflow_used = used + estimate_tokens(&section);
        let mut listed = 0usize;
        for line in overflow_peek {
            let cost = estimate_tokens(&line) + 1;
            if overflow_used + cost > max_tokens {
                break;
            }
            overflow_used += cost;
            section.push_str(&line);
            section.push('\n');
            listed += 1;
        }
        // Count entries, not lines. The heading alone contributes two lines to `lines()`
        // (the leading `\n` reads as an empty first line), so the old `count() > 1` test was
        // true even when every entry had been rejected by the budget -- and the reply grew an
        // empty "More Matches" section that claimed to list something.
        if listed > 0 {
            overflow_section = section;
        }
    }
    let total_used = used + estimate_tokens(&overflow_section);

    out.push_str(&format!(
        "@mode: {} | packed: {} blocks / {} chunks (~{} / {} tok) | omitted: {}\n",
        mode_label,
        packed_blocks.len(),
        packed_chunks,
        total_used,
        max_tokens,
        hits.len().saturating_sub(packed_chunks)
    ));
    if let Some(dh) = dir_header {
        out.push_str(&dh);
        out.push('\n');
    }
    for b in packed_blocks {
        out.push_str(&b);
    }
    out.push_str(&overflow_section);
    out
}

/// Room held back from block packing so the overflow index has somewhere to live.
const OVERFLOW_RESERVE_TOKENS: usize = 120;

/// How many omitted matches the index may list.
const MAX_OVERFLOW_LINES: usize = 5;

/// Emits as many whole lines of `content` as fit in `budget`, then says how many were cut.
///
/// Used only for the first block of a `full` reply, where the alternative is an empty
/// answer. Whole lines, never mid-line: a truncated expression is worse than a missing one.
fn fit_first_block(heading: &str, content: &str, budget: usize) -> String {
    let mut out = String::from(heading);
    let mut used = estimate_tokens(heading);
    let total = content.lines().count();
    let mut kept = 0usize;
    for line in content.lines() {
        let cost = estimate_tokens(line) + 1;
        if used + cost > budget {
            break;
        }
        used += cost;
        out.push_str(line);
        out.push('\n');
        kept += 1;
    }
    if kept < total {
        let marker = format!(
            "... ({} of {} lines; raise max_tokens to read the rest)\n",
            kept, total
        );
        // The marker itself is part of the budget; drop it rather than overrun.
        if used + estimate_tokens(&marker) <= budget {
            out.push_str(&marker);
        }
    }
    out
}

/// Blocks closer than this many lines are treated as one interval (PRD §7.2).
const MERGE_GAP_LINES: u32 = 5;

/// One output block: either a single hit or several merged same-file hits.
struct MergedBlock {
    rel_path: String,
    start_line: u32,
    end_line: u32,
    symbol_name: String,
    score: f64,
    content: String,
    members: usize,
    /// Rank of the best-scoring member in the original hit order, used to keep output order.
    rank: usize,
}

/// Merge same-file hits whose line ranges overlap or sit within `max_gap` lines of each
/// other, then restore the original relevance order.
fn merge_blocks(hits: &[SearchHit], max_gap: u32) -> Vec<MergedBlock> {
    let mut by_file: HashMap<i64, Vec<usize>> = HashMap::new();
    for (i, h) in hits.iter().enumerate() {
        by_file.entry(h.file_id).or_default().push(i);
    }

    let mut out: Vec<MergedBlock> = Vec::new();
    for (_, mut idxs) in by_file {
        idxs.sort_by_key(|&i| (hits[i].start_line, hits[i].end_line));
        let mut lines: std::collections::BTreeMap<u32, String> = std::collections::BTreeMap::new();
        let mut current: Option<MergedBlock> = None;

        for i in idxs {
            let h = &hits[i];
            let extends = current
                .as_ref()
                .map(|b| h.start_line <= b.end_line.saturating_add(max_gap))
                .unwrap_or(false);
            match current.as_mut() {
                Some(b) if extends => {
                    b.end_line = b.end_line.max(h.end_line);
                    b.score = b.score.max(h.score);
                    b.rank = b.rank.min(i);
                    b.members += 1;
                    if b.symbol_name.is_empty() {
                        b.symbol_name = h.symbol_name.clone();
                    }
                }
                _ => {
                    if let Some(done) = current.take() {
                        out.push(finish_block(done, std::mem::take(&mut lines)));
                    }
                    current = Some(MergedBlock {
                        rel_path: h.rel_path.clone(),
                        start_line: h.start_line,
                        end_line: h.end_line,
                        symbol_name: h.symbol_name.clone(),
                        score: h.score,
                        content: String::new(),
                        members: 1,
                        rank: i,
                    });
                }
            }
            collect_lines(&mut lines, h);
        }
        if let Some(done) = current.take() {
            out.push(finish_block(done, std::mem::take(&mut lines)));
        }
    }

    out.sort_by_key(|b| b.rank);
    out
}

/// Line-addressed so overlapping chunks contribute each line exactly once.
fn collect_lines(acc: &mut std::collections::BTreeMap<u32, String>, h: &SearchHit) {
    for (offset, line) in h.content.lines().enumerate() {
        acc.entry(h.start_line.saturating_add(offset as u32))
            .or_insert_with(|| line.to_string());
    }
}

fn finish_block(
    mut block: MergedBlock,
    lines: std::collections::BTreeMap<u32, String>,
) -> MergedBlock {
    if let (Some(first), Some(last)) = (lines.keys().next(), lines.keys().next_back()) {
        block.start_line = *first;
        block.end_line = *last;
    }
    // A merge can span a hole: two chunks whose ranges sit within `MERGE_GAP_LINES` but
    // do not touch (the lines between belong to no hit). `join("\n")` used to splice the
    // neighbours together, so the block read as contiguous source with up to five lines
    // silently missing while its header claimed the full range. Mark the hole: the
    // caller can fetch the real lines by id, but cannot detect a fabrication.
    let mut content = String::new();
    let mut prev: Option<u32> = None;
    for (no, line) in &lines {
        if let Some(p) = prev {
            if *no > p + 1 {
                content.push_str(&format!(
                    "... (lines {}-{} elided between merged chunks) ...\n",
                    p + 1,
                    no - 1
                ));
            }
        }
        content.push_str(line);
        content.push('\n');
        prev = Some(*no);
    }
    block.content = content.trim_end_matches('\n').to_string();
    block
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(file: i64, start: u32, end: u32, body: &str, score: f64) -> SearchHit {
        SearchHit {
            chunk_id: start as i64,
            file_id: file,
            symbol_id: Some(start as i64),
            rel_path: format!("src/f{}.rs", file),
            symbol_name: format!("s{}", start),
            start_line: start,
            end_line: end,
            content: body.to_string(),
            score,
            sources: vec!["lex".into()],
        }
    }

    #[test]
    fn test_overlapping_chunks_merge_and_dedupe_lines() {
        // Lines 1-3 and 2-4 of the same file: the merged block must contain 1..=4 once.
        let hits = vec![
            hit(1, 1, 3, "l1\nl2\nl3", 0.9),
            hit(1, 2, 4, "l2\nl3\nl4", 0.8),
        ];
        let blocks = merge_blocks(&hits, MERGE_GAP_LINES);
        assert_eq!(blocks.len(), 1);
        assert_eq!((blocks[0].start_line, blocks[0].end_line), (1, 4));
        assert_eq!(blocks[0].members, 2);
        assert_eq!(blocks[0].content, "l1\nl2\nl3\nl4");
        assert_eq!(blocks[0].score, 0.9, "merged block keeps the best score");
    }

    #[test]
    fn test_near_adjacent_chunks_merge_but_distant_ones_do_not() {
        let close = vec![hit(1, 1, 2, "a\nb", 0.5), hit(1, 7, 8, "g\nh", 0.4)];
        assert_eq!(
            merge_blocks(&close, MERGE_GAP_LINES).len(),
            1,
            "gap of 4 lines merges"
        );

        let far = vec![hit(1, 1, 2, "a\nb", 0.5), hit(1, 9, 10, "i\nj", 0.4)];
        assert_eq!(
            merge_blocks(&far, MERGE_GAP_LINES).len(),
            2,
            "gap of 6 lines does not"
        );
    }

    /// A merge can span un-indexed lines: chunks 1-2 and 7-8 merge into one block whose
    /// header claims the range 1-8, but lines 3-6 belong to neither chunk. The old
    /// `join("\n")` spliced `b` straight onto `g`, presenting a contiguous-looking
    /// fabrication of the file while claiming the full range.
    #[test]
    fn test_a_merged_block_marks_the_lines_it_skipped() {
        let hits = vec![hit(1, 1, 2, "a\nb", 0.5), hit(1, 7, 8, "g\nh", 0.4)];
        let blocks = merge_blocks(&hits, MERGE_GAP_LINES);
        assert_eq!(blocks.len(), 1);
        assert_eq!((blocks[0].start_line, blocks[0].end_line), (1, 8));
        assert_eq!(
            blocks[0].content,
            "a\nb\n... (lines 3-6 elided between merged chunks) ...\ng\nh"
        );

        let out = format_full(&hits, "hybrid", 4_000, 3, false, None);
        assert!(
            out.contains("elided between merged chunks"),
            "the rendered reply must mark the hole: {out}"
        );
    }

    #[test]
    fn test_merge_keeps_relevance_order_across_files() {
        let hits = vec![
            hit(2, 10, 11, "x", 0.9),
            hit(1, 1, 2, "a\nb", 0.8),
            hit(1, 3, 4, "c\nd", 0.7),
        ];
        let blocks = merge_blocks(&hits, MERGE_GAP_LINES);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].rel_path, "src/f2.rs", "best hit stays first");
        assert_eq!(blocks[1].members, 2);
    }

    #[test]
    fn test_format_full_reports_blocks_and_chunks() {
        let hits = vec![
            hit(1, 1, 3, "l1\nl2\nl3", 0.9),
            hit(1, 2, 4, "l2\nl3\nl4", 0.8),
        ];
        let out = format_full(&hits, "hybrid", 4_000, 3, false, None);
        assert!(out.contains("packed: 1 blocks / 2 chunks"), "got: {}", out);
        assert_eq!(out.matches("=== [1]").count(), 1);
    }

    /// Enough hits, each with enough body, to blow through any sane budget.
    fn oversized_hits(n: usize) -> Vec<SearchHit> {
        (0..n)
            .map(|i| {
                let body: String = (0..40)
                    .map(|l| {
                        format!(
                            "    let value_{} = compute_something_expensive(arg_{});",
                            l, i
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                hit(i as i64 + 1, 1, 40, &body, 0.9 - (i as f64 * 0.01))
            })
            .collect()
    }

    #[test]
    fn test_peek_never_exceeds_its_token_budget() {
        // The tool description and the Grep hook both promise "<=600 tokens". This is
        // the assertion behind that promise; the old hardcoded header/footer allowance
        // was ~4 tokens short of the real wrapper, which is enough to break it.
        let hits = oversized_hits(40);
        let out = format_peek(&hits, "hybrid", 600, true, None);
        assert!(
            estimate_tokens(&out) <= 600,
            "peek reply is {} tokens, budget is 600",
            estimate_tokens(&out)
        );
        assert!(
            out.contains("hits: 40"),
            "the reply must say how much it truncated"
        );
    }

    #[test]
    fn test_full_never_exceeds_its_token_budget() {
        // The overflow index is part of the reply and used to be appended uncounted.
        let hits = oversized_hits(40);
        let out = format_full(&hits, "hybrid", 600, 3, true, None);
        assert!(
            estimate_tokens(&out) <= 600,
            "full reply is {} tokens, budget is 600",
            estimate_tokens(&out)
        );
    }

    #[test]
    fn test_budget_holds_even_with_a_staleness_banner() {
        let hits = oversized_hits(20);
        let banner = "! index may be stale: 3 files changed since last sync";
        for out in [
            format_peek(&hits, "hybrid", 600, true, Some(banner)),
            format_full(&hits, "hybrid", 600, 3, true, Some(banner)),
        ] {
            assert!(
                estimate_tokens(&out) <= 600,
                "banner must be paid for out of the budget, got {}",
                estimate_tokens(&out)
            );
            assert!(out.starts_with('!'), "the banner must stay first");
        }
    }

    #[test]
    fn test_a_tiny_budget_still_returns_one_result() {
        // Never answer with nothing: an empty reply costs the caller a retry and tells
        // them less than one over-budget line would.
        let hits = oversized_hits(5);
        let out = format_peek(&hits, "hybrid", 10, true, None);
        assert!(out.contains("[1]"), "got: {}", out);
    }
    /// The trimmed-first-block branch counted the block as one chunk while the normal branch
    /// counted `b.members`, so any reply whose first block was cut under-reported how many
    /// chunks it was actually showing.
    #[test]
    fn test_a_trimmed_first_block_still_counts_all_of_its_members() {
        let hits = vec![
            hit(1, 1, 2, &"x".repeat(400), 0.9),
            hit(1, 2, 3, &"y".repeat(400), 0.8),
        ];
        let merged = merge_blocks(&hits, MERGE_GAP_LINES);
        assert_eq!(merged.len(), 1, "the fixture must merge into one block");
        assert_eq!(merged[0].members, 2);

        // 200 tokens leaves 80 for blocks after the 120-token reserve, which is less than this
        // block costs -- so it takes the `fit_first_block` path.
        let text = format_full(&hits, "hybrid", 200, 4, false, None);
        assert!(
            text.contains("1 blocks / 2 chunks"),
            "a trimmed block must still report both members: {text}"
        );
    }

    /// The heading counts as two lines on its own (the leading `\n` reads as an empty first
    /// line), so the old `section.lines().count() > 1` guard was true even when every entry had
    /// been rejected -- and the reply grew a "More Matches" section that listed nothing.
    #[test]
    fn test_an_overflow_heading_is_omitted_when_no_entry_fits() {
        // Different files, so `merge_blocks` keeps them as two blocks and the second one has
        // somewhere to overflow to.
        let hits = vec![
            hit(1, 1, 2, "fn a() {}", 1.0),
            hit(2, 1, 2, "fn b() {}", 0.9),
        ];
        // A budget below `OVERFLOW_RESERVE_TOKENS` leaves the first block as a heading only and
        // no room at all for the overflow index.
        let out = format_full(&hits, "hybrid", 10, 3, false, None);
        assert!(
            !out.contains("More Matches"),
            "an empty overflow index must not print its heading:\n{out}"
        );
    }
}
