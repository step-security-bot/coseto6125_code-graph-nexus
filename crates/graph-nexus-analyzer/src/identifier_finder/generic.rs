//! Generic identifier-occurrence walker shared by every per-language
//! finder in this module. Per-language files plug in their tree-sitter
//! `Language` and the set of node kinds that count as "an identifier"
//! whose text should be checked against the target name.
//!
//! Each per-language file is a thin wrapper that calls this helper — the
//! walk logic itself is identical across grammars.

use graph_nexus_core::analyzer::types::IdentifierRange;
use tree_sitter::{Node, Parser};

/// Parse `source` with `language`, walk every node, and emit a byte-range
/// for every node whose `kind()` is in `id_kinds` AND whose UTF-8 text
/// equals `target`. Returns an empty vec on parse failure (defensive —
/// the caller treats "no hits" as "skip file").
pub fn find_by_kinds(
    source: &[u8],
    target: &str,
    language: &tree_sitter::Language,
    id_kinds: &[&str],
) -> Vec<IdentifierRange> {
    find_in_tree(source, target, language, id_kinds, &[])
}

/// As [`find_by_kinds`], but never recurses into nodes whose `kind()` is
/// in `skip_subtree_kinds`. Used by languages where a wrapper node
/// (e.g. PHP `variable_name` around `$foo`'s inner `name`) would
/// otherwise produce false matches.
pub fn find_in_tree(
    source: &[u8],
    target: &str,
    language: &tree_sitter::Language,
    id_kinds: &[&str],
    skip_subtree_kinds: &[&str],
) -> Vec<IdentifierRange> {
    let mut parser = Parser::new();
    if parser.set_language(language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    walk(
        tree.root_node(),
        source,
        target,
        id_kinds,
        skip_subtree_kinds,
        &mut out,
    );
    out
}

fn walk(
    node: Node<'_>,
    source: &[u8],
    target: &str,
    id_kinds: &[&str],
    skip_subtree_kinds: &[&str],
    out: &mut Vec<IdentifierRange>,
) {
    let kind = node.kind();
    if skip_subtree_kinds.contains(&kind) {
        return;
    }
    if id_kinds.contains(&kind) {
        if let Ok(text) = node.utf8_text(source) {
            if text == target {
                let start = node.start_position();
                out.push(IdentifierRange {
                    start_byte: node.start_byte(),
                    end_byte: node.end_byte(),
                    row: start.row,
                    col: start.column,
                });
            }
        }
    }
    let mut c = node.walk();
    for child in node.children(&mut c) {
        walk(child, source, target, id_kinds, skip_subtree_kinds, out);
    }
}

/// Parse `source` with `language` and emit a byte-range for every
/// whole-word occurrence of `target` inside any node whose kind is in
/// `comment_kinds`. "Whole-word" means the character on each side of
/// the match (in the comment's own text) is not an identifier
/// character (`[A-Za-z0-9_]`).
///
/// Comments that don't contain the target are skipped; comments that
/// contain it but as part of a longer word (e.g. `// barfoo` when
/// renaming `foo`) emit no hit.
pub fn find_in_comments(
    source: &[u8],
    target: &str,
    language: &tree_sitter::Language,
    comment_kinds: &[&str],
) -> Vec<IdentifierRange> {
    let mut parser = Parser::new();
    if parser.set_language(language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    walk_comments(tree.root_node(), source, target.as_bytes(), comment_kinds, &mut out);
    out
}

fn walk_comments(
    node: Node<'_>,
    source: &[u8],
    needle: &[u8],
    comment_kinds: &[&str],
    out: &mut Vec<IdentifierRange>,
) {
    let kind = node.kind();
    if comment_kinds.contains(&kind) {
        let start_byte = node.start_byte();
        let end_byte = node.end_byte();
        if let Some(slice) = source.get(start_byte..end_byte) {
            collect_whole_word_hits(slice, start_byte, node.start_position().row, needle, out);
        }
        // Comments don't have meaningful identifier children — skip recursion.
        return;
    }
    let mut c = node.walk();
    for child in node.children(&mut c) {
        walk_comments(child, source, needle, comment_kinds, out);
    }
}

/// Scan `slice` (a comment's bytes) for whole-word occurrences of
/// `needle` and push `IdentifierRange`s whose byte offsets are
/// expressed in the source-file coordinate system (so the rename's
/// later descending-offset splice works without translation).
pub(super) fn collect_whole_word_hits(
    slice: &[u8],
    abs_start: usize,
    abs_row_start: usize,
    needle: &[u8],
    out: &mut Vec<IdentifierRange>,
) {
    if needle.is_empty() || slice.len() < needle.len() {
        return;
    }
    let mut row_within = 0usize;
    let mut last_nl_off = 0usize;
    let mut i = 0usize;
    while i + needle.len() <= slice.len() {
        if slice[i] == b'\n' {
            row_within += 1;
            last_nl_off = i + 1;
            i += 1;
            continue;
        }
        if slice[i..i + needle.len()] == *needle {
            let before_ok = i == 0 || !is_word_byte(slice[i - 1]);
            let after_idx = i + needle.len();
            let after_ok = after_idx >= slice.len() || !is_word_byte(slice[after_idx]);
            if before_ok && after_ok {
                out.push(IdentifierRange {
                    start_byte: abs_start + i,
                    end_byte: abs_start + i + needle.len(),
                    row: abs_row_start + row_within,
                    col: i - last_nl_off,
                });
                i += needle.len();
                continue;
            }
        }
        i += 1;
    }
}

#[inline]
fn is_word_byte(b: u8) -> bool {
    // Treat any non-ASCII byte (lead byte ≥ 0xC0 or continuation byte
    // 0x80..=0xBF) as a word byte so non-ASCII letters (CJK, accented,
    // RTL scripts) form a boundary with adjacent ASCII identifiers.
    // Without this guard, `中foo` would match `foo` as a whole word
    // because the trailing byte of `中` (0xAD) is not ASCII
    // alphanumeric — false positive on every non-English doc / comment.
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_word_hits_skip_match_adjacent_to_cjk() {
        // Without the non-ASCII guard in `is_word_byte`, `中foo` would
        // emit a hit because `is_ascii_alphanumeric(0xAD)` is false.
        let mut out = Vec::new();
        collect_whole_word_hits("中foo".as_bytes(), 0, 0, b"foo", &mut out);
        assert!(
            out.is_empty(),
            "non-ASCII letter (中) must form a word boundary; got {:?}",
            out
        );
    }

    #[test]
    fn whole_word_hits_match_pure_ascii_boundaries() {
        let mut out = Vec::new();
        collect_whole_word_hits(b" foo ", 0, 0, b"foo", &mut out);
        assert_eq!(out.len(), 1, "ASCII whitespace boundary must match");
        assert_eq!(out[0].start_byte, 1);
        assert_eq!(out[0].end_byte, 4);
    }

    #[test]
    fn whole_word_hits_skip_substring_in_longer_identifier() {
        let mut out = Vec::new();
        collect_whole_word_hits(b"barfoo", 0, 0, b"foo", &mut out);
        assert!(
            out.is_empty(),
            "substring inside an identifier must not match; got {:?}",
            out
        );
    }
}
