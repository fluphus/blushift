//! Blushift shared pure-Rust core.
//!
//! This crate is the single canonical implementation of domain logic used by the
//! desktop GUI, the WebUI, the Windows/Linux CLI and the Linux headless daemon.
//! It must never depend on a desktop GUI shell, a webview engine, a host application handle
//! or archive/OCR stacks.

pub mod bd_source;
pub mod capability;
pub mod chapter;
pub mod cli;
pub mod headless;
pub mod linux_sys;
pub mod media_access;
pub mod platform;

/// Shared core schema version (JSON contracts).
pub const CORE_SCHEMA_VERSION: u32 = 1;
