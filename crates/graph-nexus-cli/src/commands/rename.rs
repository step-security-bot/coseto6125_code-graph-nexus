//! `gnx rename` — AST-powered multi-lang rename, opt-in across three
//! distinct scopes (code identifiers, code comments, markdown references).
//!
//! Mode flags (at least one is required):
//! - `--code`      AST identifier rename inside source files
//! - `--comment`   word-boundary rename inside source-code comments
//! - `--reference` word-boundary rename inside Markdown files (`.md`,
//!                `.markdown`)
//! - `--all`       shorthand for `--code --comment --reference`
//!
//! Pipeline (per mode):
//! - **--code**:
//!     1. Plan via graph (inbound edges) → candidate files.
//!     1b. Text-scan fallback for refs the analyzer doesn't model as
//!         edges (e.g. Rust type-use inside enum variant payloads).
//!     2. AST-verify each candidate, collect byte ranges from
//!        `identifier` / `type_identifier` / `property_identifier`/etc.
//!     Source extensions supported: Python, TypeScript/TSX, JavaScript,
//!     Rust, Java, Kotlin, C#, Go, PHP, Ruby, Swift, C, C++, Dart.
//! - **--comment**: same candidate set as `--code`, but matches
//!     whole-word occurrences inside AST comment nodes.
//! - **--reference**: walks the repo for Markdown files only and emits
//!     whole-word byte-range hits. No AST involvement (Markdown isn't
//!     in the identifier_finder dispatcher).
//!
//! Hits from all three modes are unioned by `(file, byte-range)` before
//! the apply / dry-run print pass. Atomic per-file write uses descending
//! byte-offset splice (avoids range shift).

use crate::engine::Engine;
use clap::Args;
use graph_nexus_analyzer::identifier_finder::{
    find_comment_occurrences, find_identifier_occurrences, find_markdown_occurrences,
};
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

/// File extensions covered by `--reference` mode. Markdown only by
/// design — config files / RST / AsciiDoc are out of scope (they have
/// their own gotchas around substring-in-non-identifier-context).
const MARKDOWN_EXTS: &[&str] = &["md", "markdown"];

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

    /// Rename AST identifier occurrences in source files (function names,
    /// type names, member access, etc.). Skips string literals and
    /// comments by design.
    #[arg(long, default_value_t = false)]
    pub code: bool,

    /// Also rename whole-word occurrences inside source-code comments
    /// (line + block comments). Useful when the symbol name appears in
    /// doc strings that explain the API.
    #[arg(long, default_value_t = false)]
    pub comment: bool,

    /// Also rename whole-word occurrences inside Markdown files
    /// (`.md`, `.markdown`). Use when documentation references the
    /// symbol by name in prose.
    #[arg(long, default_value_t = false)]
    pub reference: bool,

    /// Shorthand for `--code --comment --reference`.
    #[arg(long, default_value_t = false)]
    pub all: bool,
}

impl RenameArgs {
    /// Resolved mode after expanding `--all`. Returns `(code, comment, reference)`.
    fn modes(&self) -> (bool, bool, bool) {
        if self.all {
            return (true, true, true);
        }
        (self.code, self.comment, self.reference)
    }
}

pub fn run(args: RenameArgs, engine: &Engine) -> Result<(), GnxError> {
    let (do_code, do_comment, do_reference) = args.modes();
    if !(do_code || do_comment || do_reference) {
        return Err(GnxError::InvalidArgument(
            "must specify at least one of --code / --comment / --reference / --all".into(),
        ));
    }

    let graph = engine.graph().map_err(|e| GnxError::Rkyv(e.to_string()))?;
    let repo_root = args
        .repo
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    // Locate target node(s) in the graph. `--code` / `--comment` both
    // depend on Stage 1's graph-driven candidate set, so the graph
    // lookup is mandatory unless ONLY `--reference` is set (Markdown
    // lookup doesn't need the graph).
    let target_indices: Vec<usize> = graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.name.resolve(&graph.string_pool) == args.symbol)
        .map(|(i, _)| i)
        .collect();
    let only_reference = !do_code && !do_comment && do_reference;
    if target_indices.is_empty() && !only_reference {
        return Err(GnxError::SymbolNotFound {
            uid: args.symbol.clone(),
        });
    }

    // Stage 1 candidates collected as absolute paths. Empty when
    // running `--reference`-only.
    let mut code_candidates: HashSet<PathBuf> = HashSet::new();
    if do_code || do_comment {
        for &target_idx in &target_indices {
            let target_node = &graph.nodes[target_idx];
            let f_idx = target_node.file_idx.to_native() as usize;
            code_candidates
                .insert(repo_root.join(graph.files[f_idx].path.resolve(&graph.string_pool)));

            let in_start = graph.in_offsets[target_idx].to_native() as usize;
            let in_end = graph.in_offsets[target_idx + 1].to_native() as usize;
            for i in in_start..in_end {
                let edge_idx = graph.in_edge_idx[i].to_native() as usize;
                let edge = &graph.edges[edge_idx];
                let src = &graph.nodes[edge.source.to_native() as usize];
                let s_idx = src.file_idx.to_native() as usize;
                code_candidates
                    .insert(repo_root.join(graph.files[s_idx].path.resolve(&graph.string_pool)));
            }
        }

        // Stage 1b: text-scan fallback over source files. Picks up
        // references the analyzer doesn't emit graph edges for yet
        // (Rust type-use inside enum variant payloads / fn signatures
        // are the canonical example). Default `WalkBuilder` respects
        // .gitignore + skips hidden dirs, which is what we want:
        // `.git/`, `.gitnexus-rs/`, `.claude/worktrees/` must NOT be
        // touched by the text scan.
        scan_repo_for_needle(
            &repo_root,
            args.symbol.as_bytes(),
            SCANNABLE_EXTS,
            &mut code_candidates,
        );
    }

    // Collect hits per mode, keyed by absolute path. We dedupe by
    // (path, start_byte) at the end so a comment-mode hit and a
    // code-mode hit at the same byte (impossible in practice but
    // cheap to guard) collapse cleanly.
    let mut per_file: std::collections::HashMap<PathBuf, Vec<IdentifierRange>> =
        std::collections::HashMap::new();

    if do_code || do_comment {
        for abs_path in &code_candidates {
            let rel_path = abs_path
                .strip_prefix(&repo_root)
                .unwrap_or(abs_path)
                .to_string_lossy()
                .replace('\\', "/");
            let Ok(bytes) = std::fs::read(abs_path) else {
                continue;
            };
            let mut hits: Vec<IdentifierRange> = Vec::new();
            if do_code {
                hits.extend(find_identifier_occurrences(&rel_path, &bytes, &args.symbol));
            }
            if do_comment {
                hits.extend(find_comment_occurrences(&rel_path, &bytes, &args.symbol));
            }
            if !hits.is_empty() {
                per_file.entry(abs_path.clone()).or_default().extend(hits);
            }
        }
    }

    if do_reference {
        // Separate walk for `.md` / `.markdown`. These files aren't in
        // the source-code dispatcher so they were never collected by
        // the code-candidate stages.
        let mut md_candidates: HashSet<PathBuf> = HashSet::new();
        scan_repo_for_needle(
            &repo_root,
            args.symbol.as_bytes(),
            MARKDOWN_EXTS,
            &mut md_candidates,
        );
        for abs_path in md_candidates {
            let Ok(bytes) = std::fs::read(&abs_path) else {
                continue;
            };
            let hits = find_markdown_occurrences(&bytes, &args.symbol);
            if !hits.is_empty() {
                per_file.entry(abs_path).or_default().extend(hits);
            }
        }
    }

    // Dedupe hits within a file by (start_byte, end_byte) and sort
    // descending so apply_rename can splice without offset shift.
    let mut hits: Vec<(PathBuf, Vec<IdentifierRange>)> = Vec::with_capacity(per_file.len());
    for (path, mut ranges) in per_file {
        ranges.sort_by(|a, b| {
            a.start_byte
                .cmp(&b.start_byte)
                .then(a.end_byte.cmp(&b.end_byte))
        });
        ranges.dedup_by(|a, b| a.start_byte == b.start_byte && a.end_byte == b.end_byte);
        hits.push((path, ranges));
    }

    if args.dry_run {
        let total_hits: usize = hits.iter().map(|(_, r)| r.len()).sum();
        let modes = mode_summary(do_code, do_comment, do_reference);
        println!(
            "risk safe; mode={modes}; files {}; usages {}",
            hits.len(),
            total_hits
        );
        println!();
        for (path, ranges) in &hits {
            let bytes = std::fs::read(path).map_err(GnxError::Io)?;
            print_diff(&bytes, ranges, &args.symbol, &args.new_name, path);
        }
        return Ok(());
    }

    for (path, ranges) in hits {
        apply_rename(&path, &ranges, args.new_name.as_bytes()).map_err(GnxError::Io)?;
    }
    Ok(())
}

/// Walk `repo_root` (respecting .gitignore + skipping hidden dirs),
/// add files whose extension is in `exts` AND whose bytes contain
/// `needle` as a substring. Mutates `out` so callers can union multiple
/// scans (code + markdown) into one set if needed.
fn scan_repo_for_needle(
    repo_root: &Path,
    needle: &[u8],
    exts: &[&str],
    out: &mut HashSet<PathBuf>,
) {
    if needle.is_empty() {
        return;
    }
    for entry in WalkBuilder::new(repo_root).build().flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if out.contains(path) {
            continue;
        }
        let Some(ext) = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase())
        else {
            continue;
        };
        if !exts.iter().any(|s| *s == ext) {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes.windows(needle.len()).any(|w| w == needle) {
            out.insert(path.to_path_buf());
        }
    }
}

fn mode_summary(code: bool, comment: bool, reference: bool) -> String {
    let mut tags: Vec<&str> = Vec::new();
    if code {
        tags.push("code");
    }
    if comment {
        tags.push("comment");
    }
    if reference {
        tags.push("reference");
    }
    tags.join("+")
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
