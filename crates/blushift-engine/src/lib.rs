//! Blushift unified runtime kernel (`blushift-engine`).
//!
//! Shared by Desktop GUI (`app/src-tauri`), Linux Headless Server (`linux-headless`),
//! and cross-platform CLI (`blushift-cli`).
//!
//! Hard architectural invariants:
//! - Zero Tauri, GTK, WebKit, X11, Wayland, or WebView2 dependencies;
//! - Zero Archive (`archive/`) module — Archive is quarantined out of core/engine/headless;
//! - Single canonical runtime for MakeMKV, EAC/AccurateRip/CTDB/RS CD ripping, Headless V2
//!   daemon, WebUI HTTP server + embedded React assets, chapter/split/OCR, metadata, and PS3.

pub mod capture_history;
pub mod cd;
pub mod chapter_menu;
pub mod child_registry;
pub mod cli;
pub mod commands;
pub mod deps;
pub mod disc;
pub mod disc_guide;
pub mod drive_lease;
pub mod drive_session;
pub mod embedded_dist;
pub mod hash_manifest;
pub mod headless_daemon;
pub mod headless_runner;
pub mod linux_hw;
pub mod logging;
pub mod makemkv;
pub mod metadata;
pub mod mpv;
pub mod platform;
pub mod platforms;
pub mod player;
pub mod runtime;
pub mod scsi;
pub mod single_instance;
pub mod video_meta;
pub mod webui;
pub mod win_named_lock;

#[cfg(test)]
mod dist_guard;

pub use blushift_core;
pub use runtime::{
    ArchiveHook, ArchiveRestResponse, EngineRuntime, EventBus, EventSubscription, HostHooks,
    ShellSettingsHook,
};
