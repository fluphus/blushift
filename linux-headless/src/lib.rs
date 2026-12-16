//! Blushift Linux headless server + unified CLI (thin shell).
//!
//! This crate is deliberately small: every runtime behavior is implemented by
//! the unified kernel [`blushift_engine`] and linked statically into the
//! `blushift-linux-headless` binary:
//!
//! - embedded React WebUI (`AssetSource::Embedded`, same `app/dist` as desktop);
//! - Headless V2 (`serve` / `daemon`) with EAC/AccurateRip/CTDB/RS CD ripping,
//!   MakeMKV, chapter/split/OCR, metadata, and PS3;
//! - unified Agent-first CLI (`probe` / `rip` / `export` / `chapter` / `split` /
//!   `config` / `tools` / `paths` / `capabilities` / `schema` / `drives` /
//!   `cd probe` / `--version`).
//!
//! Hard invariants:
//! - zero Tauri / GTK / WebKit / X11 / Wayland / WebView2 dependencies;
//! - zero Archive module (Archive is quarantined outside core/engine/headless;
//!   WebUI archive endpoints return HTTP 501 `archive_disabled` here);
//! - no duplicated daemon/platform/CLI implementation in this crate.
//!
//! Honest boundary: compiling and passing unit/loopback tests is **not**
//! physical Linux BD/UHD hardware verification; see `docs/LINUX-HEADLESS.md`.

pub mod cli;

pub use blushift_core::platform;
pub use blushift_engine;
