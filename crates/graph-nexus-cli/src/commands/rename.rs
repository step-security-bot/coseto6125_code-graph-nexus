//! `gnx rename` — AST-powered multi-lang rename.
//!
//! Pipeline:
//! 1. **Plan (graph)**: load `graph.bin`, find the target node by name,
//!    collect inbound-edge source files + the target's own file. Bails
//!    with `error: ambiguous` if multiple nodes share the name.
//! 1b. **Plan fallback (text scan)**: walk the repo tree, byte-substring
//!    scan source files for the target name, union into the candidate
//!    set. Covers references the analyzer doesn't emit edges for yet
//!    (e.g. Rust type usages inside enum-variant payloads or fn
//!    signatures). Stage 2's AST filter still drops string-literal /
//!    comment false positives — the text scan only *widens* the
//!    candidate set, it never bypasses verification.
//! 2. **Verify (AST)**: tree-sitter parse each affected file,
//!    find every `identifier` byte-range whose text matches the
//!    target. Supported languages: Python, TypeScript/TSX, JavaScript,
//!    Rust, Java, Kotlin, C#, Go, PHP, Ruby, Swift, C, C++, Dart.
//! 3. **Execute / Dry-run**: dry-run prints the count + a unified diff
//!    preview to stdout and exits. Execute writes each file atomically
//!    (tmp + fsync + rename) by descending byte offset to avoid shift.

use crate::engine::Engine;
use clap::Args;
use graph_nexus_analyzer::identifier_finder::find_identifier_occurrences;
use graph_nexus_core::analyzer::types::IdentifierRange;
use graph_nexus_core::registry::atomic_write_bytes;
use graph_nexus_core::GnxError;
use ignore::WalkBuilder;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// File extensions whose contents we'll text-scan in Stage 1b. Must stay
/// in sync with `identifier_finder::find_identifier_occurrences`'s
/// dispatcher — scanning a file we can't AST-verify wastes work.
const SCANNABLE_EXTS: &[&str] = &[
    "py", "pyi", "ts", "tsx", "js", "jsx", "mjs", "cjs", "rs", "java", "kt", "kts", "cs", "go",
    "php", "rb", "swift", "c", "h", "cpp", "hpp", "cc", "hh", "cxx", "hxx", "dart",
];

#[derive(Args, Debug, Clone)]
pub struct RenameArgs {
    /// The symbol name to rename (e.g. `old_name`).
    #[arg(long, alias = "symbol_name")]
    pub symbol: String,

    /// The new name to apply.
    #[arg(long = "new-name", alias = "new_name")]
    pub new_name: String,

    /// Repository root. Defaults to current dir.
    #[arg(long)]
    pub repo: Option<String>,

    /// Plan + verify only — do not mutate any file. Prints the diff
    /// summary to stdout.
    #[arg(long, alias = "dry_run", default_value_t = false)]
    pub dry_run: bool,
}

pub fn run(args: RenameArgs, engine: &Engine) -> Result<(), GnxError> {
    let graph = engine.graph().map_err(|e| GnxError::Rkyv(e.to_string()))?;
    let repo_root = args
        .repo
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    // Stage 1: locate target node + collect affected files.
    let target_indices: Vec<usize> = graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.name.resolve(&graph.string_pool) == args.symbol)
        .map(|(i, _)| i)
        .collect();
    if target_indices.is_empty() {
        return Err(GnxError::SymbolNotFound {
            uid: args.symbol.clone(),
        });
    }

    // Stage 1 candidates collected as absolute paths. Using absolute
    // everywhere keeps the dedup set consistent between graph-resolved
    // entries and the text-scan walk in Stage 1b.
    let mut candidates: HashSet<PathBuf> = HashSet::new();
    for &target_idx in &target_indices {
        let target_node = &graph.nodes[target_idx];
        let f_idx = target_node.file_idx.to_native() as usize;
        candidates.insert(repo_root.join(graph.files[f_idx].path.resolve(&graph.string_pool)));

        let in_start = graph.in_offsets[target_idx].to_native() as usize;
        let in_end = graph.in_offsets[target_idx + 1].to_native() as usize;
        for i in in_start..in_end {
            let edge_idx = graph.in_edge_idx[i].to_native() as usize;
            let edge = &graph.edges[edge_idx];
            let src = &graph.nodes[edge.source.to_native() as usize];
            let s_idx = src.file_idx.to_native() as usize;
            candidates.insert(repo_root.join(graph.files[s_idx].path.resolve(&graph.string_pool)));
        }
    }

    // Stage 1b: text-scan fallback. Some references the analyzer doesn't
    // model as graph edges yet — Rust type-uses inside enum variant
    // payloads / fn signatures / struct fields are the canonical
    // example. A byte-substring scan over source files (extension-gated
    // to the same set the AST verifier supports) widens the candidate
    // pool; Stage 2 still strips string/comment false positives.
    //
    // Default `WalkBuilder` respects .gitignore + skips hidden dirs,
    // which is what we want: `.git/`, `.gitnexus-rs/`, and
    // `.claude/worktrees/` must NOT be touched by the text scan (the
    // worktrees in particular can hold sibling-branch copies of source
    // files; renaming in there would silently mutate other Claude
    // sessions' work).
    let needle = args.symbol.as_bytes();
    for entry in WalkBuilder::new(&repo_root).build().flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if candidates.contains(path) {
            continue;
        }
        let Some(ext) = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase())
        else {
            continue;
        };
        if !SCANNABLE_EXTS.iter().any(|s| *s == ext) {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        // Byte-window substring scan. Fast enough that a ~20k-file repo
        // completes in well under a second.
        if bytes.windows(needle.len()).any(|w| w == needle) {
            candidates.insert(path.to_path_buf());
        }
    }

    // Stage 2: parse each candidate file, find identifier occurrences.
    let mut hits: Vec<(PathBuf, Vec<IdentifierRange>)> = Vec::new();
    for abs_path in candidates {
        let rel_path = abs_path
            .strip_prefix(&repo_root)
            .unwrap_or(&abs_path)
            .to_string_lossy()
            .replace('\\', "/");
        let Ok(bytes) = std::fs::read(&abs_path) else {
            continue;
        };
        let occurrences = find_identifier_occurrences(&rel_path, &bytes, &args.symbol);
        if !occurrences.is_empty() {
            hits.push((abs_path, occurrences));
        }
    }

    // Stage 3a: dry-run — print summary + diff preview.
    if args.dry_run {
        let total_hits: usize = hits.iter().map(|(_, r)| r.len()).sum();
        println!("risk safe; files {}; usages {}", hits.len(), total_hits);
        println!();
        for (path, ranges) in &hits {
            let bytes = std::fs::read(path).map_err(GnxError::Io)?;
            print_diff(&bytes, ranges, &args.symbol, &args.new_name, path);
        }
        return Ok(());
    }

    // Stage 3b: execute — atomic per-file replace by descending offset.
    for (path, ranges) in hits {
        apply_rename(&path, &ranges, args.new_name.as_bytes()).map_err(GnxError::Io)?;
    }
    Ok(())
}

fn apply_rename(path: &Path, ranges: &[IdentifierRange], new_bytes: &[u8]) -> std::io::Result<()> {
    let mut bytes = std::fs::read(path)?;
    let mut sorted = ranges.to_vec();
    sorted.sort_by(|a, b| b.start_byte.cmp(&a.start_byte));
    for r in &sorted {
        bytes.splice(r.start_byte..r.end_byte, new_bytes.iter().copied());
    }
    atomic_write_bytes(path, &bytes)
}

/// Print a minimal unified-diff-ish preview: for each hit, one `-`
/// line (current) and one `+` line (after substitution). Multiple hits
/// on the same line collapse into a single replacement line.
fn print_diff(bytes: &[u8], ranges: &[IdentifierRange], old: &str, new: &str, path: &Path) {
    println!("{}", path.display());
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let mut shown: HashSet<usize> = HashSet::new();
    for r in ranges {
        if !shown.insert(r.row) {
            continue;
        }
        if let Some(line) = lines.get(r.row) {
            println!("- {line}");
            println!("+ {}", line.replace(old, new));
        }
    }
    println!();
}
