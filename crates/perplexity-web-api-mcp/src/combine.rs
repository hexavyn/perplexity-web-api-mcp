//! AST-based markdown citation rewriter.
//!
//! # Strategy
//!
//! 1. Parse the answer markdown with **comrak** (footnotes + tables enabled).
//! 2. Walk every `Text` node looking for non-standard citation patterns like `[1]`,
//!    `[24][1][5]`, or `[24] [1][5]`.
//! 3. Split matched text into alternating plain-text and `FootnoteReference` AST nodes so the
//!    output uses proper `[^N]` syntax instead of raw bracket substitution.
//! 4. Append `FootnoteDefinition` block nodes (one per unique citation id) at the document
//!    root, ordered by id ascending.
//! 5. Render the modified AST back to CommonMark.
//!
//! # Trade-offs
//!
//! * Only plain `Text` nodes are rewritten — content inside code spans, code blocks, existing
//!   footnote references, and links is left untouched because comrak already represents those
//!   as non-`Text` node types.
//! * A regex is used *only* to locate citation runs inside individual text strings; the actual
//!   markdown output is produced by the AST renderer, which avoids bracket-escaping issues
//!   that naive string replacement would cause.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

use comrak::arena_tree::NodeEdge;
use comrak::nodes::{
    Ast, AstNode, LineColumn, Node, NodeFootnoteDefinition, NodeFootnoteReference, NodeLink,
    NodeValue,
};
use comrak::{format_commonmark, parse_document, Arena, Options};
use perplexity_web_api::SearchWebResult;
use regex::Regex;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Combine an optional answer string with web results into a single markdown
/// document that uses standard footnote references and definitions.
///
/// Returns `None` when the answer is absent or blank.
pub fn combine_answer_and_web_results(
    answer: Option<&str>,
    web_results: &[SearchWebResult],
) -> Option<String> {
    let answer = answer?.trim();
    if answer.is_empty() {
        return None;
    }

    let arena = Arena::new();
    let options = comrak_options();

    let root = parse_document(&arena, answer, &options);

    strip_existing_footnotes(root);

    let used_ids = rewrite_citations(root, &arena, web_results.len());

    // Build contiguous 1-based remapping: smallest original id → 1, next → 2, etc.
    let remap: HashMap<usize, usize> =
        used_ids.iter().enumerate().map(|(i, &orig)| (orig, i + 1)).collect();

    // Rewrite footnote reference nodes to use the new contiguous ids.
    renumber_footnote_references(root, &remap);

    let ref_counts = count_footnote_references(root);
    append_footnote_definitions(root, &arena, &remap, web_results, &ref_counts);

    let mut output = String::new();
    format_commonmark(root, &options, &mut output).ok()?;

    // Trim trailing whitespace that comrak may add.
    let trimmed = output.trim_end().to_string();
    Some(trimmed)
}

// ---------------------------------------------------------------------------
// Comrak options
// ---------------------------------------------------------------------------

fn comrak_options<'c>() -> Options<'c> {
    let mut opts = Options::default();
    opts.extension.footnotes = true;
    opts.extension.table = true;
    // Preserve raw content as-is; don't add hard breaks for newlines.
    opts.render.width = 0;
    opts
}

// ---------------------------------------------------------------------------
// Strip pre-existing footnotes
// ---------------------------------------------------------------------------

/// Remove all pre-existing `FootnoteReference` and `FootnoteDefinition` nodes
/// from the AST. This ensures a clean slate before `rewrite_citations` runs.
///
/// Uses `traverse()` with `NodeEdge::End`: by the time `End(node)` is yielded
/// the iterator has already captured the next pointer, so `detach()` is safe
/// without collecting nodes into a temporary `Vec` first.
fn strip_existing_footnotes(root: Node<'_>) {
    root.traverse()
        .filter_map(|edge| match edge {
            NodeEdge::End(n) => Some(n),
            _ => None,
        })
        .filter(|n| {
            matches!(
                n.data.borrow().value,
                NodeValue::FootnoteDefinition(_) | NodeValue::FootnoteReference(_)
            )
        })
        .for_each(|node| node.detach());
}

// ---------------------------------------------------------------------------
// Citation regexes — compiled once at first use
// ---------------------------------------------------------------------------

/// Matches the *trailing* run of one or more non-standard citations at the
/// end of a Text node, such as `[24]`, `[24][1][5]`, or `[24] [1][5]`.
///
/// Only the contiguous sequence of `[N]` tokens (optionally whitespace-
/// separated) that ends at the very end of the string is matched.
static RUN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\[\d+\]\s*)+$").unwrap());

/// Matches a single `[N]` token inside a citation run.
static SINGLE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[(\d+)\]").unwrap());

// ---------------------------------------------------------------------------
// AST rewriting
// ---------------------------------------------------------------------------

/// Walk the AST and rewrite `Text` nodes that contain citation runs.
/// Returns the set of citation ids that were referenced (1-based).
///
/// Uses `traverse()` + `NodeEdge::End` so `insert_before` / `detach` are safe
/// mid-iteration. Inside the `gen` block, `captures_at` advances through the
/// citation run position-by-position; each `Captures` is dropped before the
/// `yield`, so no borrow of `text` ever crosses a yield point and no
/// intermediate `Vec` is needed.
fn rewrite_citations<'a>(
    root: Node<'a>,
    arena: &'a Arena<'a>,
    web_result_count: usize,
) -> BTreeSet<usize> {
    root.traverse()
        .filter_map(|edge| match edge {
            NodeEdge::End(n) => Some(n),
            _ => None,
        })
        .filter_map(|node| match &node.data.borrow().value {
            NodeValue::Text(t) => Some((node, t.clone())),
            _ => None,
        })
        .filter_map(|(node, text)| {
            let start = RUN_RE.find(&text)?.start();
            Some((node, text, start))
        })
        .flat_map(|(node, text, start)| gen move {
            if start > 0 {
                node.insert_before(make_text_node(arena, &text[..start]));
            }
            // Advance through the citation run via `captures_at` so that each
            // `Captures` guard is dropped before the yield — no borrow of
            // `text` crosses a yield point, so no intermediate Vec is needed.
            let mut pos = start;
            while let Some(cap) = SINGLE_RE.captures_at(&text, pos) {
                let m = cap.get(0).unwrap();
                let (mstart, mend) = (m.start(), m.end());
                let id = cap[1]
                    .parse::<usize>()
                    .ok()
                    .filter(|&id| id > 0 && id <= web_result_count);
                pos = mend;
                node.insert_before(
                    id.map(|i| make_footnote_ref_node(arena, i))
                        .unwrap_or_else(|| make_text_node(arena, &text[mstart..mend])),
                );
                if let Some(id) = id {
                    yield id;
                }
            }
            node.detach();
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Footnote definitions
// ---------------------------------------------------------------------------

/// Count how many `FootnoteReference` nodes exist for each footnote name
/// (after renumbering).  Used to populate `total_references` on definitions.
fn count_footnote_references(root: Node<'_>) -> HashMap<String, u32> {
    root.descendants()
        .filter_map(|node| match &node.data.borrow().value {
            NodeValue::FootnoteReference(fnref) => Some(fnref.name.clone()),
            _ => None,
        })
        .fold(HashMap::new(), |mut counts, name| {
            *counts.entry(name).or_insert(0) += 1;
            counts
        })
}

/// Rewrite all `FootnoteReference` nodes in the AST so their names use the
/// new contiguous ids from `remap`.
fn renumber_footnote_references(root: Node<'_>, remap: &HashMap<usize, usize>) {
    root.descendants().for_each(|node| {
        if let NodeValue::FootnoteReference(ref mut fnref) = node.data.borrow_mut().value
            && let Some(&new_id) =
                fnref.name.parse::<usize>().ok().and_then(|orig| remap.get(&orig))
        {
            fnref.name = new_id.to_string();
        }
    });
}

/// Append `FootnoteDefinition` block nodes at the end of the document root.
///
/// `remap` maps original citation id → new contiguous id. We iterate in
/// ascending order of new id (which mirrors ascending original id because
/// the remap was built from a `BTreeSet`). Each definition looks up
/// `web_results[original_id - 1]` but labels itself with the new id.
fn append_footnote_definitions<'a>(
    root: Node<'a>,
    arena: &'a Arena<'a>,
    remap: &HashMap<usize, usize>,
    web_results: &[SearchWebResult],
    ref_counts: &HashMap<String, u32>,
) {
    let mut pairs: Vec<_> = remap.iter().map(|(&orig, &new)| (new, orig)).collect();
    pairs.sort_unstable();

    pairs
        .into_iter()
        .filter_map(|(new_id, orig_id)| {
            web_results.get(orig_id - 1).map(|result| (new_id, result))
        })
        .map(|(new_id, result)| build_footnote_def(arena, new_id, result, ref_counts))
        .for_each(|def_node| root.append(def_node));
}

fn build_footnote_def<'a>(
    arena: &'a Arena<'a>,
    new_id: usize,
    result: &SearchWebResult,
    ref_counts: &HashMap<String, u32>,
) -> Node<'a> {
    let name = new_id.to_string();
    let def_node = make_ast_node(
        arena,
        NodeValue::FootnoteDefinition(NodeFootnoteDefinition {
            total_references: *ref_counts.get(&name).unwrap_or(&1),
            name,
        }),
    );

    let para_node = make_ast_node(arena, NodeValue::Paragraph);
    let title = if result.name.trim().is_empty() { &result.url } else { &result.name };
    let link_node = make_ast_node(
        arena,
        NodeValue::Link(Box::new(NodeLink { url: result.url.clone(), title: String::new() })),
    );
    link_node.append(make_text_node(arena, title));

    let snippet = result.snippet.trim();
    [link_node]
        .into_iter()
        .chain((!snippet.is_empty()).then(|| make_text_node(arena, &format!(" - {snippet}"))))
        .for_each(|n| para_node.append(n));

    def_node.append(para_node);
    def_node
}

// ---------------------------------------------------------------------------
// Node helpers
// ---------------------------------------------------------------------------

fn make_ast_node<'a>(arena: &'a Arena<'a>, value: NodeValue) -> Node<'a> {
    arena.alloc(AstNode::new(RefCell::new(Ast::new(value, LineColumn { line: 0, column: 0 }))))
}

fn make_text_node<'a>(arena: &'a Arena<'a>, text: &str) -> Node<'a> {
    make_ast_node(arena, NodeValue::Text(Cow::Owned(text.to_string())))
}

fn make_footnote_ref_node<'a>(arena: &'a Arena<'a>, id: usize) -> Node<'a> {
    make_ast_node(
        arena,
        NodeValue::FootnoteReference(Box::new(NodeFootnoteReference {
            name: id.to_string(),
            texts: Vec::new(),
            ref_num: 0,
            ix: 0,
        })),
    )
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: create a web result.
    fn web_result(name: &str, url: &str, snippet: &str) -> SearchWebResult {
        SearchWebResult {
            name: name.to_string(),
            url: url.to_string(),
            snippet: snippet.to_string(),
        }
    }

    /// Helper: build a set of web results covering ids 1..=count.
    fn web_results(count: usize) -> Vec<SearchWebResult> {
        (1..=count)
            .map(|i| {
                web_result(
                    &format!("Title {i}"),
                    &format!("https://example.com/{i}"),
                    &format!("Snippet {i}"),
                )
            })
            .collect()
    }

    fn combine(answer: &str, results: &[SearchWebResult]) -> Option<String> {
        combine_answer_and_web_results(Some(answer), results)
    }

    // 1. Single citation
    #[test]
    fn single_citation() {
        let md = combine("Hello world[1]", &web_results(3)).unwrap();
        assert!(md.contains("[^1]"), "should contain footnote ref: {md}");
        assert!(md.contains("[Title 1](https://example.com/1)"), "should contain link: {md}");
        assert!(md.contains("Snippet 1"), "should contain snippet: {md}");
        assert_eq!(md.matches("[^1]:").count(), 1, "exactly 1 definition: {md}");
        assert!(!md.contains("[^2]"), "no [^2]: {md}");
        assert!(!md.contains("[^3]"), "no [^3]: {md}");
    }

    // 2. Consecutive citations without spaces Original IDs {1, 5, 24} → contiguous {1, 2, 3}
    #[test]
    fn consecutive_no_spaces() {
        let md = combine("hello[24][1][5]", &web_results(25)).unwrap();
        // 1→1, 5→2, 24→3
        assert!(md.contains("[^3]"), "24 should map to 3: md={md}");
        assert!(md.contains("[^1]"), "1 should map to 1: md={md}");
        assert!(md.contains("[^2]"), "5 should map to 2: md={md}");
        assert!(!md.contains("[^24]"), "original 24 should not appear: md={md}");
        assert!(!md.contains("[^5]"), "original 5 should not appear: md={md}");
        assert_eq!(md.matches("[^1]:").count(), 1, "def count 1: {md}");
        assert_eq!(md.matches("[^2]:").count(), 1, "def count 2: {md}");
        assert_eq!(md.matches("[^3]:").count(), 1, "def count 3: {md}");
        assert!(!md.contains("[^4]"), "no [^4]: {md}");
    }

    // 3. Consecutive citations with spaces Same remapping as above: {1, 5, 24} → {1, 2, 3}
    #[test]
    fn consecutive_with_spaces() {
        let md = combine("hello [24] [1][5]", &web_results(25)).unwrap();
        assert!(md.contains("[^3]"), "24→3: md={md}");
        assert!(md.contains("[^1]"), "1→1: md={md}");
        assert!(md.contains("[^2]"), "5→2: md={md}");
    }

    // 4. Citations before punctuation — trailing `.` means `[1]` is NOT at tail → no rewrite
    #[test]
    fn citation_before_punctuation() {
        let md = combine("fact[1].", &web_results(3)).unwrap();
        // [1] is followed by `.`, so it is not part of a trailing citation run.
        assert!(!md.contains("[^1]"), "should not rewrite non-trailing citation: md={md}");
    }

    // 5. Citations in table cells Original IDs {3, 18, 23} → contiguous {1, 2, 3}
    #[test]
    fn citations_in_table() {
        let input = "| col | value [18] [23][3] |\n| --- | --- |\n| a | b |";
        let md = combine(input, &web_results(25)).unwrap();
        // 3→1, 18→2, 23→3
        assert!(md.contains("[^2]"), "18→2: md={md}");
        assert!(md.contains("[^3]"), "23→3: md={md}");
        assert!(md.contains("[^1]"), "3→1: md={md}");
        assert_eq!(md.matches("[^1]:").count(), 1, "def count 1: {md}");
        assert_eq!(md.matches("[^2]:").count(), 1, "def count 2: {md}");
        assert_eq!(md.matches("[^3]:").count(), 1, "def count 3: {md}");
    }

    // 6. Repeated citations with deduped definitions — only trailing `[2]` is rewritten
    #[test]
    fn deduped_definitions() {
        let md = combine("A[1] and B[1] and C[2]", &web_results(3)).unwrap();
        // Only trailing [2] is at the tail of the text node → rewritten.
        // [1] occurrences are not trailing → stay literal.
        assert!(md.contains("[^1]"), "2 should remap to 1: md={md}");
        assert!(!md.contains("[^2]"), "original 2 should not appear as footnote: md={md}");
        // used_ids={2}, remap 2→1. Only one definition.
        let count = md.matches("[^1]:").count();
        assert_eq!(count, 1, "should have exactly one definition: {md}");
        assert!(md.contains("[Title 2](https://example.com/2)"), "def→Title 2: md={md}");
        // Body still contains literal [1] (the non-trailing ones).
        // Comrak may escape brackets as \[1\] in the rendered output.
        assert!(
            md.contains("[1]") || md.contains("\\[1\\]"),
            "body should still contain literal [1]: md={md}"
        );
    }

    // 7. Skip inline code
    #[test]
    fn skip_inline_code() {
        let md = combine("see `[24][1][5]` here", &web_results(25)).unwrap();
        // The code span should remain literal.
        assert!(md.contains("`[24][1][5]`"), "inline code should be preserved: {md}");
        // No footnote definitions should be generated.
        assert!(!md.contains("[^24]"), "should not rewrite inside code: {md}");
        assert!(!md.contains("[^"), "0 footnote references: {md}");
        // No footnote definition lines
        let def_lines = md.lines().filter(|l| l.contains("[^") && l.contains("]:")).count();
        assert_eq!(def_lines, 0, "0 footnote definitions: {md}");
    }

    // 8. Skip fenced code blocks
    #[test]
    fn skip_fenced_code() {
        let md = combine("```\n[1][2][3]\n```", &web_results(5)).unwrap();
        assert!(!md.contains("[^1]"), "should not rewrite inside fenced code: {md}");
        assert!(!md.contains("[^"), "0 footnote references: {md}");
        let def_lines = md.lines().filter(|l| l.contains("[^") && l.contains("]:")).count();
        assert_eq!(def_lines, 0, "0 footnote definitions: {md}");
    }

    // 9. Skip link definitions
    #[test]
    fn skip_link_definition() {
        // Link definitions like `[1]: https://example.com` are parsed as
        // link reference definitions, not as Text nodes, so they should
        // not be rewritten.
        let md = combine("text\n\n[1]: https://example.com", &web_results(3)).unwrap();
        // The reference definition is consumed by comrak's parser and won't
        // appear as a citation.
        assert!(!md.contains("[^1]:"), "should not create footnote for link def: {md}");
    }

    // 10. Strip existing standard footnotes
    #[test]
    fn strip_existing_standard_footnotes() {
        let md =
            combine("Hello[^1] and world[2]\n\n[^1]: Existing definition.", &web_results(3))
                .unwrap();
        // Old definition must be gone.
        assert!(!md.contains("Existing definition"), "old def should be removed: md={md}");
        // [2] is rewritten, remap 2→1.
        assert_eq!(md.matches("[^1]:").count(), 1, "exactly 1 definition: {md}");
        assert!(
            md.contains("[Title 2](https://example.com/2)"),
            "definition should link to Title 2: md={md}"
        );
        // Body text preserved.
        assert!(md.contains("Hello"), "body text Hello preserved: md={md}");
        assert!(md.contains("world"), "body text world preserved: md={md}");
    }

    // 11. Strip existing footnotes — multiple
    #[test]
    fn strip_existing_footnotes_multiple() {
        let md =
            combine("A[^1] B[^2] C[3]\n\n[^1]: Def1\n\n[^2]: Def2", &web_results(5)).unwrap();
        assert!(!md.contains("Def1"), "old def1 should be removed: md={md}");
        assert!(!md.contains("Def2"), "old def2 should be removed: md={md}");
        // [3] → [^1] (remap 3→1)
        assert!(md.contains("[^1]"), "3 should remap to 1: md={md}");
        assert_eq!(md.matches("[^1]:").count(), 1, "exactly 1 definition: {md}");
        assert!(
            md.contains("[Title 3](https://example.com/3)"),
            "definition should link to Title 3: md={md}"
        );
    }

    // Out-of-range citation ids — kept as literal text
    #[test]
    fn out_of_range() {
        let md = combine("hello[999]", &web_results(3)).unwrap();
        // [999] exceeds web_results.len(), so it must stay as literal text.
        // Comrak may escape brackets as \[999\] in the rendered output.
        assert!(
            md.contains("[999]") || md.contains("\\[999\\]"),
            "out-of-range should be kept literal: md={md}"
        );
        assert!(!md.contains("[^"), "no footnote reference should be emitted: {md}");
    }

    // 12. Empty snippet
    #[test]
    fn empty_snippet() {
        let results = vec![web_result("Title", "https://example.com/1", "")];
        let md = combine("hello[1]", &results).unwrap();
        assert!(md.contains("[Title](https://example.com/1)"), "md={md}");
        assert!(!md.contains(" - "), "should omit snippet separator: {md}");
        assert_eq!(md.matches("[^1]:").count(), 1, "exactly 1 definition: {md}");
    }

    // 13. Empty title fallback to URL
    #[test]
    fn empty_title_fallback() {
        let results = vec![web_result("", "https://example.com/1", "Snippet")];
        let md = combine("hello[1]", &results).unwrap();
        // Comrak may render a link with text==url as an autolink <URL>.
        assert!(md.contains("https://example.com/1"), "should use URL as link text: {md}");
        assert!(md.contains("- Snippet"), "should contain snippet: {md}");
    }

    // 14. answer == None
    #[test]
    fn answer_none() {
        let result = combine_answer_and_web_results(None, &web_results(3));
        assert!(result.is_none());
    }

    // 15. Blank answer
    #[test]
    fn blank_answer() {
        let result = combine("   ", &web_results(3));
        assert!(result.is_none());
    }

    // 16. Mixed document with paragraphs, tables, and citations Trailing `.` prevents rewrite
    //     in paragraphs; table cells have citations at tail so they get rewritten.
    #[test]
    fn mixed_document() {
        let input = "\
Paragraph one[1].

| Header | Data |
| --- | --- |
| cell[2] | value[3] |

Paragraph two[1][2].";

        let md = combine(input, &web_results(5)).unwrap();
        // Paragraph citations end with `.` → NOT rewritten.
        // Table cell citations `[2]` and `[3]` ARE at tail → rewritten.
        // used_ids={2,3}, remap 2→1, 3→2.
        assert!(md.contains("[^1]"), "2→1: md={md}");
        assert!(md.contains("[^2]"), "3→2: md={md}");
        assert!(!md.contains("[^3]"), "no original 3 footnote: md={md}");
        assert!(md.contains("[Title 2](https://example.com/2)"), "md={md}");
        assert!(md.contains("[Title 3](https://example.com/3)"), "md={md}");
        assert_eq!(md.matches("[^1]:").count(), 1, "def count 1: {md}");
        assert_eq!(md.matches("[^2]:").count(), 1, "def count 2: {md}");
    }

    // 17. Non-contiguous IDs are renumbered to contiguous sequence Only trailing `[7]` is
    //     rewritten; `[3]` stays literal.
    #[test]
    fn non_contiguous_ids_renumbered() {
        let results = web_results(10);
        let md = combine("A[3] and B[7]", &results).unwrap();
        // Only trailing [7] is at tail → used_ids={7}, remap 7→1.
        assert!(md.contains("[^1]"), "7 should map to 1: md={md}");
        assert!(!md.contains("[^2]"), "no second footnote: md={md}");
        assert!(!md.contains("[^7]"), "original 7 should not appear: md={md}");
        // [^1] definition should link to web_results[6] (Title 7)
        assert!(md.contains("[Title 7](https://example.com/7)"), "def 1→Title 7: md={md}");
    }

    // 18. Repeated non-contiguous ID maps to the same new ID Only trailing `[5]` is rewritten;
    //     first `[5]` stays literal.
    #[test]
    fn repeated_non_contiguous_id() {
        let results = web_results(10);
        let md = combine("A[5] and B[5]", &results).unwrap();
        // Only trailing [5] at tail → used_ids={5}, remap 5→1.
        // Output: "A[5] and B" + footnote ref [^1]
        assert!(md.contains("[^1]"), "5 should map to 1: md={md}");
        assert!(!md.contains("[^5]"), "original 5 should not appear: md={md}");
        // Only one footnote definition should be emitted.
        let def_count = md.matches("[^1]:").count();
        assert_eq!(def_count, 1, "should have exactly one definition: md={md}");
        assert!(md.contains("[Title 5](https://example.com/5)"), "def→Title 5: md={md}");
    }

    // 19. Mixed/descending order: inline references use correct new IDs, definitions ordered
    //     by new ID (ascending original).
    #[test]
    fn mixed_descending_order_renumbered() {
        let results = web_results(10);
        // Source text has [5][2][8] — original IDs {2, 5, 8} → {2→1, 5→2, 8→3}
        let md = combine("info[5][2][8]", &results).unwrap();

        // Inline references: [5]→[^2], [2]→[^1], [8]→[^3]
        assert!(md.contains("[^2]"), "5→2: md={md}");
        assert!(md.contains("[^1]"), "2→1: md={md}");
        assert!(md.contains("[^3]"), "8→3: md={md}");
        assert!(!md.contains("[^5]"), "original 5 should not appear: md={md}");
        assert!(!md.contains("[^8]"), "original 8 should not appear: md={md}");

        // Definitions should map correctly:
        // [^1] → web_results[1] = Title 2
        assert!(md.contains("[Title 2](https://example.com/2)"), "md={md}");
        // [^2] → web_results[4] = Title 5
        assert!(md.contains("[Title 5](https://example.com/5)"), "md={md}");
        // [^3] → web_results[7] = Title 8
        assert!(md.contains("[Title 8](https://example.com/8)"), "md={md}");
        assert_eq!(md.matches("[^1]:").count(), 1, "def count 1: {md}");
        assert_eq!(md.matches("[^2]:").count(), 1, "def count 2: {md}");
        assert_eq!(md.matches("[^3]:").count(), 1, "def count 3: {md}");
    }

    // 20. No citations — passthrough
    #[test]
    fn no_citations_passthrough() {
        let md = combine("Just plain text, no citations.", &web_results(3)).unwrap();
        assert!(!md.contains("[^"), "no footnote refs: {md}");
        let def_lines = md.lines().filter(|l| l.contains("[^") && l.contains("]:")).count();
        assert_eq!(def_lines, 0, "no footnote definitions: {md}");
        assert!(md.contains("Just plain text, no citations."), "body preserved: {md}");
    }

    // 21. Zero ID stays literal
    #[test]
    fn zero_id_literal() {
        let md = combine("hello[0]", &web_results(3)).unwrap();
        assert!(!md.contains("[^"), "no footnote refs: {md}");
    }

    // 23. Overflowing citation id is preserved as literal text (fix #4)
    #[test]
    fn overflow_id_literal() {
        // 99999999999999999999 overflows usize on all supported platforms.
        let md = combine("hello[99999999999999999999]", &web_results(3)).unwrap();
        // Must not produce a footnote reference.
        assert!(!md.contains("[^"), "no footnote ref for overflow id: {md}");
        // The token must be kept as literal text (possibly bracket-escaped by comrak).
        assert!(
            md.contains("[99999999999999999999]") || md.contains("\\[99999999999999999999\\]"),
            "overflow id should be kept literal: {md}"
        );
    }

    // 24. total_references reflects the actual number of in-text references (fix #3) Two
    //     separate paragraphs both end with [1] → two FootnoteReference nodes pointing at the
    //     same definition; total_references must be 2.
    #[test]
    fn total_references_multi_paragraph() {
        // "Para one[1]\n\nPara two[1]": both paragraphs have a trailing [1].
        // Both are rewritten → two FootnoteReference nodes for new id 1.
        let md = combine("Para one[1]\n\nPara two[1]", &web_results(3)).unwrap();

        // CommonMark output: both inline [^1] refs present, exactly one definition.
        assert_eq!(
            md.matches("[^1]").count() - md.matches("[^1]:").count(),
            2,
            "two inline [^1] refs in CommonMark: {md}"
        );
        assert_eq!(md.matches("[^1]:").count(), 1, "exactly one definition: {md}");

        // ↩ back-links only appear in HTML output, not CommonMark. Re-parse the
        // emitted CommonMark and render as HTML to verify comrak emits two back-links,
        // which confirms we correctly produced two inline footnote references.
        let arena = Arena::new();
        let opts = comrak_options();
        let root = parse_document(&arena, &md, &opts);
        let mut html = String::new();
        comrak::format_html(root, &opts, &mut html).unwrap();
        let back_links = html.chars().filter(|&c| c == '↩').count();
        assert_eq!(back_links, 2, "HTML should have 2 ↩ back-links: {html}");
    }

    // 22. Citation inside link preserved, trailing citation rewritten
    #[test]
    fn citation_inside_link_preserved() {
        let md =
            combine("see [click here](https://example.com) and[1]", &web_results(3)).unwrap();
        assert!(
            md.contains("[click here](https://example.com)"),
            "link should be intact: md={md}"
        );
        assert!(md.contains("[^1]"), "trailing [1] should be rewritten: md={md}");
        assert_eq!(md.matches("[^1]:").count(), 1, "1 definition: {md}");
        assert!(
            md.contains("[Title 1](https://example.com/1)"),
            "definition links to Title 1: md={md}"
        );
    }
}
