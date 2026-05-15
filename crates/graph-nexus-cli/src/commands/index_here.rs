//! `gnx index-here` — convenience wrapper around `gnx index --repo $(pwd)`.
//! (Previously `gnx analyze-here` — the `analyze-here` and `analyze_here`
//! aliases are retained on the subcommand for backward compat; removal
//! target 1.0.0.)
//!
//! Lets an LLM working inside a cloned worktree build the graph without
//! having to spell out the absolute path. Strict pass-through: every flag
//! mirrors `index::IndexArgs` so behavior stays in one place.

use clap::Args;

#[derive(Args, Debug, Clone)]
pub struct IndexHereArgs {
    /// Mirror of `gnx index --embeddings`.
    #[arg(long, default_value_t = false)]
    pub embeddings: bool,

    /// Mirror of `gnx index --drop-embeddings`.
    #[arg(long, default_value_t = false)]
    pub drop_embeddings: bool,

    /// Mirror of `gnx index --force`.
    #[arg(long, default_value_t = false)]
    pub force: bool,

    /// Mirror of `gnx index --dump-resolver`.
    #[arg(long)]
    pub dump_resolver: Option<std::path::PathBuf>,

    /// Mirror of `gnx index --no-cache`.
    #[arg(long, default_value_t = false)]
    pub no_cache: bool,
}

/// Run `index` with `repo` set to the current working directory.
/// All other behavior comes from `index::run`.
pub fn run(args: IndexHereArgs) -> Result<(), String> {
    let cwd = std::env::current_dir()
        .map_err(|e| format!("cwd: {e}"))?
        .to_string_lossy()
        .into_owned();
    crate::commands::index::run(crate::commands::index::IndexArgs {
        repo: cwd,
        embeddings: args.embeddings,
        drop_embeddings: args.drop_embeddings,
        force: args.force,
        dump_resolver: args.dump_resolver,
        no_cache: args.no_cache,
    })
}
