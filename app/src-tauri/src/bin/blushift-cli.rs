//! Blushift 统一 CLI 入口（Windows 与 Linux 共用）。

fn main() {
    let code = blushift_engine::cli::main_from_env("blushift-cli");
    std::process::exit(code);
}
