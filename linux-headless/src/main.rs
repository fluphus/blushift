//! `blushift-linux-headless` binary entry point.
//!
//! The unified engine CLI owns argv parsing, help, JSON output, exit codes, and
//! the Headless V2 / WebUI lifecycle (`serve`, `daemon`), so `main` only fixes
//! the program name and propagates the exit code.

fn main() {
    std::process::exit(blushift_engine::cli::main_from_env(
        "blushift-linux-headless",
    ));
}
