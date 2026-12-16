//! Shared platform layer: OS detection, XDG / Windows known folders, tool discovery,
//! platform capability matrix and the `iso:` / `file:` source probe and MakeMKV export plan.
//!
//! The module is **pure `std`**: no GUI toolkit, no webview runtime, no OS-specific FFI and
//! no extra crates. It can therefore be compiled for the Linux musl target from a Windows
//! host, and is shared by the desktop application, the WebUI host, both CLIs and the Linux
//! headless daemon.

pub mod capabilities;
pub mod file_source;
pub mod paths;
pub mod tools;

/// Platform layer schema / behaviour version (used by CLI JSON; bump on semantic change).
pub const PLATFORM_SCHEMA_VERSION: u32 = 1;

/// Test support: one shared temporary directory helper.
///
/// Restricted environments may have an unwritable system `%TEMP%`; `BLUSHIFT_TEST_TMP` can
/// point at a writable directory. Otherwise `std::env::temp_dir()` is used.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Build a unique temporary root (does not create it; each test creates what it needs).
    ///
    /// Defaults to `<crate>/target/test-tmp`, which is writable in confined CI/sandbox
    /// environments where the system temp directory may be read-only.
    pub fn temp_root(tag: &str) -> PathBuf {
        let base = std::env::var_os("BLUSHIFT_TEST_TMP")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("target")
                    .join("test-tmp")
            });
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let root = base.join(format!(
            "blushift-core-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        // The base itself is created eagerly so tests that only create nested files work.
        let _ = std::fs::create_dir_all(&root);
        root
    }
}
