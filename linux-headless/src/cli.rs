//! Thin `blushift-linux-headless` adapter over [`blushift_engine::cli`].
//!
//! There is no Linux-specific parser/daemon here anymore: `serve`, `daemon`,
//! `drives`, `cd probe`, and the whole core command surface (`probe`, `rip`,
//! `export`, `chapter`, `split`, `config`, `tools`, `paths`, `capabilities`,
//! `schema`, `--version`) come from the unified engine CLI. This module only
//! fixes the program name and forwards requests verbatim, so exit codes, JSON
//! envelopes, stdin handling, and Headless V2 semantics are identical to
//! `blushift-cli` / the desktop `--headless` entry.

pub use blushift_engine::cli::{
    CliContext, CliOutcome, EXIT_BACKUP_UNSUPPORTED, EXIT_EXPORT_FAILED, EXIT_OK,
    EXIT_OPERATION_FAILED, EXIT_SOURCE, EXIT_TOOL_MISSING, EXIT_USAGE, REPORT_SCHEMA_VERSION,
};

/// CLI name used in help/version text and structured errors.
pub const CLI_NAME: &str = "blushift-linux-headless";

/// Crate version (also reported by `--version`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Unified help text (includes `serve`, `daemon`, `drives`, and `cd probe`).
pub fn help_text() -> String {
    blushift_engine::cli::help_text(CLI_NAME)
}

/// Production entry point: run with argv (without argv[0]), print the outcome,
/// and return the process exit code.
pub fn run<I: IntoIterator<Item = String>>(args: I) -> i32 {
    let context = CliContext::from_process(CLI_NAME);
    blushift_core::cli::print_outcome(&run_with(args, &context))
}

/// Pure entry point (no printing) with an injectable context.
pub fn run_with<I: IntoIterator<Item = String>>(args: I, context: &CliContext) -> CliOutcome {
    run_with_stdin(args, context, None)
}

/// Pure entry point with injectable stdin (tests/embedders; avoids real stdin).
pub fn run_with_stdin<I: IntoIterator<Item = String>>(
    args: I,
    context: &CliContext,
    stdin: Option<&str>,
) -> CliOutcome {
    blushift_engine::cli::run_with_stdin(CLI_NAME, args, context, stdin)
}
