//! Compile-time embedding of `app/dist/` so the unified WebUI serves the exact same
//! React frontend in Desktop GUI, `blushift --headless`, `blushift-cli serve`, and
//! `blushift-linux-headless` without requiring Tauri `asset_resolver` or external web files.
//!
//! Build guard (P1-5/P2-1): every non-dev profile (release/release-lto/dist/custom) and
//! `BLUSHIFT_REQUIRE_DIST=1|true|yes|on` requires a **complete** `app/dist`: a readable
//! non-empty `index.html`, its local Vite asset references, and both a local JS/MJS
//! startup script and a local CSS stylesheet. A partial dist fails the release build.
//!
//! The parser/path rules live in `src/dist_guard.rs`; the same module is compiled by
//! `lib.rs` under `cfg(test)` so the regression tests exercise the real guard.

use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

#[path = "src/dist_guard.rs"]
mod dist_guard;

use dist_guard::collect_and_validate;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dist_dir = manifest_dir.join("../../app/dist");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let out_file = out_dir.join("embedded_dist.rs");

    println!("cargo:rerun-if-changed={}", dist_dir.display());
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("src/dist_guard.rs").display()
    );
    println!("cargo:rerun-if-env-changed=BLUSHIFT_REQUIRE_DIST");

    // 任何非 debug/test profile（release、release-lto、dist、自定义 profile）都按
    // 发布构建处理；`BLUSHIFT_REQUIRE_DIST` 可在开发构建中强制同样的发布门禁。
    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
    let is_dev_or_test = matches!(profile.as_str(), "debug" | "test");
    let require_env = env::var("BLUSHIFT_REQUIRE_DIST")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    let require_dist = !is_dev_or_test || require_env;

    let entries = match collect_and_validate(&dist_dir) {
        Ok(entries) => entries,
        Err(reason) if require_dist => {
            panic!(
                "blushift-engine 发布构建前端产物校验失败（PROFILE={profile}）：{reason}\
                 （请先运行 `npm --prefix app run build`）"
            );
        }
        Err(reason) => {
            println!(
                "cargo:warning=blushift-engine 开发构建前端产物不完整（PROFILE={profile}）：{reason}；本次内嵌 WebUI 资源为空"
            );
            Vec::new()
        }
    };

    let mut code = format!("static FILES: [EmbeddedFile; {}] = [\n", entries.len());
    for (i, (rel, full, mime)) in entries.iter().enumerate() {
        println!("cargo:rerun-if-changed={}", full.display());
        // Only immutable JS/CSS is eligible. Keep the index available for
        // bridge injection and never compress user data or API responses.
        let mut source = full.clone();
        let mut plain_len = 0;
        if matches!(rel.rsplit('.').next(), Some("css" | "js" | "mjs")) {
            let bytes = fs::read(full).expect("read frontend asset");
            if bytes.len() >= 4096 {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(&bytes).expect("compress frontend asset");
                let gzip = encoder.finish().expect("finish frontend asset");
                if gzip.len() < bytes.len() {
                    source = out_dir.join(format!("webui-{i}.gz"));
                    fs::write(&source, gzip).expect("write compressed frontend asset");
                    plain_len = bytes.len();
                }
            }
        }
        let abs = fs::canonicalize(&source).unwrap_or(source);
        let abs_str = abs.to_string_lossy();
        // Strip Windows verbatim prefix `\\?\` so include_bytes! stays clean everywhere.
        let clean_abs = abs_str.strip_prefix(r"\\?\").unwrap_or(&abs_str);
        code.push_str(&format!(
            "    EmbeddedFile::new({rel:?}, include_bytes!({clean_abs:?}), {mime:?}, {plain_len}),\n",
        ));
    }
    code.push_str("];\n");

    fs::write(&out_file, code).expect("write embedded_dist.rs");
}
