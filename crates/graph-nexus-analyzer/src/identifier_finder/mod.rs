//! Multi-language identifier-occurrence finder used by `gnx rename`'s
//! Stage 2 verification pass. Dispatches by file extension to a per-
//! language module that walks the tree-sitter AST and emits byte-ranges
//! for every identifier whose text matches the target symbol.
//!
//! Supported languages mirror the 14×9 matrix coverage: Python,
//! TypeScript/TSX, JavaScript, Rust, Java, Kotlin, C#, Go, PHP, Ruby,
//! Swift, C, C++, Dart. Files outside the supported set return an empty
//! vec and the caller treats that as "skip this file".

pub mod c;
pub mod c_sharp;
pub mod cpp;
pub mod dart;
mod generic;
pub mod go;
pub mod java;
pub mod javascript;
pub mod kotlin;
pub mod php;
pub mod python;
pub mod ruby;
pub mod rust;
pub mod swift;
pub mod typescript;

use generic::{collect_whole_word_hits, find_in_comments};
use graph_nexus_core::analyzer::types::IdentifierRange;

/// Dispatch identifier-occurrence scan to the matching per-language
/// implementation based on `path`'s file extension. Returns an empty
/// vec for unsupported languages — callers treat that as "skip file".
pub fn find_identifier_occurrences(
    path: &str,
    source: &[u8],
    target_name: &str,
) -> Vec<IdentifierRange> {
    let ext = ext_of(path);
    match ext.as_str() {
        "py" | "pyi" => python::find_identifier_occurrences(source, target_name),
        "ts" => typescript::find_identifier_occurrences(source, target_name),
        "tsx" => typescript::find_identifier_occurrences_tsx(source, target_name),
        "js" | "jsx" | "mjs" | "cjs" => {
            javascript::find_identifier_occurrences(source, target_name)
        }
        "rs" => rust::find_identifier_occurrences(source, target_name),
        "java" => java::find_identifier_occurrences(source, target_name),
        "kt" | "kts" => kotlin::find_identifier_occurrences(source, target_name),
        "cs" => c_sharp::find_identifier_occurrences(source, target_name),
        "go" => go::find_identifier_occurrences(source, target_name),
        "php" => php::find_identifier_occurrences(source, target_name),
        "rb" => ruby::find_identifier_occurrences(source, target_name),
        "swift" => swift::find_identifier_occurrences(source, target_name),
        "c" | "h" => c::find_identifier_occurrences(source, target_name),
        "cpp" | "hpp" | "cc" | "hh" | "cxx" | "hxx" => {
            cpp::find_identifier_occurrences(source, target_name)
        }
        "dart" => dart::find_identifier_occurrences(source, target_name),
        _ => Vec::new(),
    }
}

/// Lowercase extension extracted from the final `.`-segment of `path`.
/// Empty for paths with no extension. We use this instead of
/// `std::path::Path::extension()` because the input is a string path
/// (relative to repo root) and we want exact case-insensitive matching
/// across OSes.
fn ext_of(path: &str) -> String {
    path.rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default()
}

/// Dispatch comment-occurrence scan based on `path`'s file extension.
/// Returns byte ranges of whole-word matches of `target_name` inside
/// AST comment nodes (line + block comments). Used by `gnx rename
/// --comment`. Unsupported languages emit `Vec::new()`.
pub fn find_comment_occurrences(
    path: &str,
    source: &[u8],
    target_name: &str,
) -> Vec<IdentifierRange> {
    let ext = ext_of(path);
    let (language, kinds): (tree_sitter::Language, &[&str]) = match ext.as_str() {
        "py" | "pyi" => (tree_sitter_python::LANGUAGE.into(), &["comment"]),
        "ts" => (tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(), &["comment"]),
        "tsx" => (tree_sitter_typescript::LANGUAGE_TSX.into(), &["comment"]),
        "js" | "jsx" | "mjs" | "cjs" => (tree_sitter_javascript::LANGUAGE.into(), &["comment"]),
        "rs" => (
            tree_sitter_rust::LANGUAGE.into(),
            &["line_comment", "block_comment"],
        ),
        "java" => (tree_sitter_java::LANGUAGE.into(), &["line_comment", "block_comment"]),
        "kt" | "kts" => (
            tree_sitter_kotlin::LANGUAGE.into(),
            &["line_comment", "multiline_comment"],
        ),
        "cs" => (tree_sitter_c_sharp::LANGUAGE.into(), &["comment"]),
        "go" => (tree_sitter_go::LANGUAGE.into(), &["comment"]),
        "php" => (tree_sitter_php::LANGUAGE_PHP.into(), &["comment"]),
        "rb" => (tree_sitter_ruby::LANGUAGE.into(), &["comment"]),
        "swift" => (tree_sitter_swift::LANGUAGE.into(), &["comment", "multiline_comment"]),
        "c" | "h" => (tree_sitter_c::LANGUAGE.into(), &["comment"]),
        "cpp" | "hpp" | "cc" | "hh" | "cxx" | "hxx" => (
            tree_sitter_cpp::LANGUAGE.into(),
            &["comment"],
        ),
        "dart" => (
            tree_sitter_dart::LANGUAGE.into(),
            &["comment", "documentation_comment"],
        ),
        _ => return Vec::new(),
    };
    find_in_comments(source, target_name, &language, kinds)
}

/// Whole-word scan for `target_name` across the raw bytes of a
/// markdown file. Used by `gnx rename --reference` — Markdown isn't
/// AST-dispatched (no tree-sitter parse) so this is a pure byte-level
/// substring scan with identifier-boundary checks
/// (`[A-Za-z0-9_]` on both sides means "not a hit").
///
/// Caller is responsible for filtering by extension (`.md` / `.markdown`).
pub fn find_markdown_occurrences(source: &[u8], target_name: &str) -> Vec<IdentifierRange> {
    let mut out = Vec::new();
    collect_whole_word_hits(source, 0, 0, target_name.as_bytes(), &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_unknown_extension_returns_empty() {
        let hits = find_identifier_occurrences("README.md", b"# foo\n", "foo");
        assert!(hits.is_empty());
    }

    #[test]
    fn dispatch_no_extension_returns_empty() {
        let hits = find_identifier_occurrences("Makefile", b"foo:\n", "foo");
        assert!(hits.is_empty());
    }

    #[test]
    fn dispatch_python_routes_to_python_finder() {
        let hits = find_identifier_occurrences("a.py", b"def foo(): pass\nfoo()\n", "foo");
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn dispatch_rust_routes_to_rust_finder() {
        let hits =
            find_identifier_occurrences("a.rs", b"fn foo() {}\nfn main() { foo(); }\n", "foo");
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn dispatch_extension_is_case_insensitive() {
        let hits = find_identifier_occurrences("A.PY", b"def foo(): pass\nfoo()\n", "foo");
        assert_eq!(hits.len(), 2);
    }
}
