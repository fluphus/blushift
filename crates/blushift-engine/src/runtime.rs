//! Unified Blushift runtime container (`EngineRuntime`), in-process `EventBus`,
//! and optional host hooks (`ArchiveHook`, `ShellSettingsHook`).
//!
//! This module replaces `tauri::AppHandle`, `tauri::State<T>`, and `tauri::Emitter/Listener`
//! across the entire engine so Desktop GUI, `blushift --headless`, `blushift-cli`, and
//! `blushift-linux-headless` execute the exact same runtime code with zero Tauri/GTK/WebKit
//! dependencies.

use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;

use crate::chapter_menu;
use crate::commands::{
    BDRIP_EXIT_WAIT, BdBackupState, BdRipState, CalibrationState, CdRipState, DepsInstallState,
    DriveHelperState, MakemkvCliRunState, ThumbnailState,
};
use crate::deps;
use crate::disc::watcher::{DISC_WATCH_EVENT, DiscChangeKind, DiscWatcher};
use crate::headless_daemon;
use crate::headless_daemon::HeadlessDaemonState;
use crate::headless_daemon::config::HeadlessSettings;
use crate::logging;
use crate::platforms::PlatformTaskState;
use crate::player::PlayerState;
use crate::webui;
use crate::webui::ipc::DispatchError;

/// Event listener callback signature.
pub type EventCallback = Arc<dyn Fn(&str, &Value) + Send + Sync>;

/// In-process pub/sub event bus replacing `tauri::Emitter` / `tauri::Listener`.
///
/// Desktop Tauri shell subscribes once to forward events into WebView (`app_handle.emit`),
/// and WebUI subscribes once to feed its bounded `EventQueue` (`GET /api/v1/events`).
#[derive(Default)]
pub struct EventBus {
    next_id: AtomicU64,
    subscribers: Mutex<Vec<(u64, EventCallback)>>,
}

impl fmt::Debug for EventBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .subscribers
            .lock()
            .map(|guard| guard.len())
            .unwrap_or(0);
        f.debug_struct("EventBus")
            .field("subscribers", &count)
            .finish()
    }
}

/// RAII subscription handle; automatically unsubscribes on Drop.
pub struct EventSubscription {
    bus: Arc<EventBus>,
    id: u64,
}

impl fmt::Debug for EventSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventSubscription")
            .field("id", &self.id)
            .finish()
    }
}

impl Drop for EventSubscription {
    fn drop(&mut self) {
        self.bus.unsubscribe(self.id);
    }
}

impl EventBus {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Subscribe to all engine events; drop the returned handle to unsubscribe.
    pub fn subscribe<F>(self: &Arc<Self>, callback: F) -> EventSubscription
    where
        F: Fn(&str, &Value) + Send + Sync + 'static,
    {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let cb: EventCallback = Arc::new(callback);
        if let Ok(mut guard) = self.subscribers.lock() {
            guard.push((id, cb));
        }
        EventSubscription {
            bus: Arc::clone(self),
            id,
        }
    }

    fn unsubscribe(&self, id: u64) {
        if let Ok(mut guard) = self.subscribers.lock() {
            guard.retain(|(sub_id, _)| *sub_id != id);
        }
    }

    /// Broadcast an already-serialized JSON value to all current subscribers.
    /// Subscribers are snapshotted before invocation so callbacks never run under the lock.
    pub fn emit_value(&self, event: &str, payload: &Value) {
        let callbacks: Vec<EventCallback> = match self.subscribers.lock() {
            Ok(guard) => guard.iter().map(|(_, cb)| Arc::clone(cb)).collect(),
            Err(poisoned) => poisoned
                .into_inner()
                .iter()
                .map(|(_, cb)| Arc::clone(cb))
                .collect(),
        };
        for cb in callbacks {
            cb(event, payload);
        }
    }

    /// Serialize `payload` to JSON and broadcast it. Serialization errors are ignored.
    pub fn emit<T: Serialize>(&self, event: &str, payload: &T) {
        if let Ok(value) = serde_json::to_value(payload) {
            self.emit_value(event, &value);
        }
    }
}

/// Optional HTTP response returned by a host-injected legacy Archive adapter.
#[derive(Debug, Clone)]
pub struct ArchiveRestResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Optional legacy Archive hook.
///
/// The Archive feature is quarantined out of `blushift-engine` and `blushift-headless`:
/// headless/CLI always leave this `None`, while the desktop shell may optionally attach
/// its legacy `archive/` module without leaking Archive into the unified core.
pub trait ArchiveHook: Send + Sync + fmt::Debug {
    fn handle_rest(
        &self,
        method: &str,
        path: &str,
        query: Option<&str>,
        body: &[u8],
    ) -> Option<ArchiveRestResponse>;

    fn handle_ipc(
        &self,
        command: &str,
        args: &Value,
    ) -> Option<Result<Value, DispatchError>>;
}

/// Desktop-shell hook notified whenever `headless_settings_set` saves settings
/// (used by Tauri shell to update close-to-tray and login-autostart; returns optional warning).
pub type ShellSettingsHook =
    Arc<dyn Fn(&HeadlessSettings) -> Option<String> + Send + Sync>;

/// Optional host-level hooks (all default to `None` in headless/CLI mode).
#[derive(Default)]
pub struct HostHooks {
    archive: Mutex<Option<Arc<dyn ArchiveHook>>>,
    shell_settings: Mutex<Option<ShellSettingsHook>>,
}

impl fmt::Debug for HostHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostHooks")
            .field("has_archive", &self.has_archive())
            .field("has_shell_settings", &self.has_shell_settings())
            .finish()
    }
}

impl HostHooks {
    pub fn set_archive_hook(&self, hook: Arc<dyn ArchiveHook>) {
        if let Ok(mut guard) = self.archive.lock() {
            *guard = Some(hook);
        }
    }

    pub fn archive_hook(&self) -> Option<Arc<dyn ArchiveHook>> {
        self.archive
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(Arc::clone))
    }

    pub fn has_archive(&self) -> bool {
        self.archive
            .lock()
            .ok()
            .is_some_and(|guard| guard.is_some())
    }

    pub fn set_shell_settings_hook(&self, hook: ShellSettingsHook) {
        if let Ok(mut guard) = self.shell_settings.lock() {
            *guard = Some(hook);
        }
    }

    pub fn has_shell_settings(&self) -> bool {
        self.shell_settings
            .lock()
            .ok()
            .is_some_and(|guard| guard.is_some())
    }

    pub fn notify_headless_settings_saved(&self, settings: &HeadlessSettings) -> Option<String> {
        let hook = self
            .shell_settings
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(Arc::clone));
        hook.and_then(|cb| cb(settings))
    }
}

/// Process-wide unified engine runtime shared by Desktop GUI, WebUI, Headless Server, and CLI.
pub struct EngineRuntime {
    pub events: Arc<EventBus>,
    pub player: PlayerState,
    pub deps_install: DepsInstallState,
    pub drive_helper: DriveHelperState,
    pub cd_rip: CdRipState,
    pub calibration: CalibrationState,
    pub bd_rip: BdRipState,
    pub thumbnail: ThumbnailState,
    pub makemkv_cli: MakemkvCliRunState,
    pub bd_backup: BdBackupState,
    pub headless: HeadlessDaemonState,
    pub platform_task: PlatformTaskState,
    watcher: Mutex<Option<DiscWatcher>>,
    pub host_hooks: HostHooks,
}

impl fmt::Debug for EngineRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineRuntime")
            .field("events", &self.events)
            .field("host_hooks", &self.host_hooks)
            .finish()
    }
}

impl EngineRuntime {
    /// Construct a fresh runtime without spawning threads, touching drives, or binding ports.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            events: EventBus::new(),
            player: PlayerState::default(),
            deps_install: DepsInstallState::default(),
            drive_helper: DriveHelperState::default(),
            cd_rip: CdRipState::default(),
            calibration: CalibrationState::default(),
            bd_rip: BdRipState::default(),
            thumbnail: ThumbnailState::default(),
            makemkv_cli: MakemkvCliRunState::default(),
            bd_backup: BdBackupState::default(),
            headless: HeadlessDaemonState::default(),
            platform_task: PlatformTaskState::default(),
            watcher: Mutex::new(None),
            host_hooks: HostHooks::default(),
        })
    }

    /// Emit a typed event on the engine event bus.
    pub fn emit<T: Serialize>(&self, event: &str, payload: &T) {
        self.events.emit(event, payload);
    }

    /// Emit a raw JSON event on the engine event bus.
    pub fn emit_value(&self, event: &str, payload: &Value) {
        self.events.emit_value(event, payload);
    }

    /// Start optical disc watcher and wire eject-abort, cache invalidation, event emission,
    /// and (when `trigger_headless == true`) Headless V2 disc automation.
    pub fn start_disc_watcher(self: &Arc<Self>, trigger_headless: bool) {
        let rt = Arc::clone(self);
        let watcher = DiscWatcher::start(move |event| {
            if event.kind == DiscChangeKind::Ejected {
                rt.bd_rip.abort_on_eject(event.drive);
                rt.bd_backup.abort_on_eject(event.drive);
                rt.cd_rip.abort_on_eject(event.drive);
            }
            if event.kind != DiscChangeKind::Updated {
                rt.bd_rip.invalidate_titles_cache(event.drive);
            }
            rt.emit(DISC_WATCH_EVENT, &event);
            if event.kind == DiscChangeKind::Updated {
                logging::record_debug(
                    "disc",
                    format!("介质识别更新：光驱 {}:（同一张盘，不失效缓存）", event.drive),
                );
            } else {
                logging::record_with_context(
                    logging::LogLevel::Info,
                    "disc",
                    format!(
                        "介质变化：光驱 {}:（{}）",
                        event.drive,
                        event.kind.as_str()
                    ),
                    format!(
                        "discKind={:?}；label={:?}；at={}",
                        event.disc_kind, event.label, event.at
                    ),
                );
            }
            if trigger_headless {
                match event.kind {
                    DiscChangeKind::Inserted => {
                        headless_daemon::on_disc_inserted(&rt, &event);
                    }
                    DiscChangeKind::Updated => {
                        headless_daemon::on_disc_updated(&rt, &event);
                    }
                    DiscChangeKind::Ejected => {
                        headless_daemon::on_disc_ejected(&rt, &event);
                    }
                }
            }
        });
        self.headless
            .set_watcher_state(trigger_headless, watcher.is_ok());
        let watcher = watcher.unwrap_or_else(|error| {
            let _ = writeln!(
                io::stderr().lock(),
                "启动插/弹盘 watcher 失败（disc://event 不可用）: {error}"
            );
            logging::record_warn(
                "disc",
                format!("插/弹盘 watcher 启动失败（disc://event 不可用）：{error}"),
            );
            DiscWatcher::disabled()
        });
        if let Ok(mut guard) = self.watcher.lock() {
            *guard = Some(watcher);
        }
    }

    /// Spawn the non-blocking background auto-update check thread (KEYDB / DriveOffsets).
    pub fn start_auto_update_background() {
        if let Err(error) = std::thread::Builder::new()
            .name("blushift-auto-update".to_string())
            .spawn(|| match deps::keydb::run_startup_auto_update_once() {
                Some(summary) => {
                    let failed: Vec<&str> = summary
                        .results
                        .iter()
                        .filter(|result| result.action == "failed")
                        .map(|result| result.component.as_str())
                        .collect();
                    if failed.is_empty() {
                        logging::record_info(
                            "deps",
                            format!("启动自动更新：{}", summary.message),
                        );
                    } else {
                        logging::record_with_context(
                            logging::LogLevel::Warn,
                            "deps",
                            format!("启动自动更新部分失败：{}", summary.message),
                            format!(
                                "failed={}；store_error={:?}",
                                failed.join(","),
                                summary.store_error
                            ),
                        );
                    }
                }
                None => {
                    logging::record_debug(
                        "deps",
                        "启动自动更新：未到期或已关闭，本次跳过（不联网）",
                    );
                }
            })
        {
            let _ = writeln!(
                io::stderr().lock(),
                "启动自动更新线程失败（忽略，可在依赖页手动检查）: {error}"
            );
            logging::record_warn(
                "deps",
                format!("启动自动更新线程失败（忽略，可在依赖页手动检查）：{error}"),
            );
        }
    }

    /// Unified orderly shutdown sequence shared by Desktop `RunEvent::Exit` and
    /// Headless `SIGINT`/`SIGTERM` handlers. Idempotent.
    pub fn shutdown(self: &Arc<Self>) {
        logging::record_info("app", "应用退出：开始停止 mpv / 取消后台任务并释放设备租约…");
        self.player.begin_shutdown();
        if let Err(err) = self.player.stop() {
            let _ = writeln!(io::stderr().lock(), "退出时停止 mpv 失败: {err}");
            logging::record_warn("player", format!("退出时停止 mpv 失败：{err}"));
        }
        self.drive_helper.begin_shutdown();
        self.drive_helper.shutdown();
        self.cd_rip.begin_shutdown();
        self.calibration.begin_shutdown();
        self.bd_rip.begin_shutdown();
        if let Some(residual) = self
            .bd_rip
            .wait_for_shutdown(BDRIP_EXIT_WAIT, &|duration| std::thread::sleep(duration))
        {
            logging::record_with_context(
                logging::LogLevel::Warn,
                "makemkv",
                "应用退出：BD/DVD 探测/抓取线程未在有界窗口内确认收尾（已置取消 + 终止 Job；\
                 进程退出将关闭 Job 句柄，由内核兜底回收子进程）",
                format!("killConfirmed=false；residual={residual}"),
            );
        }
        self.thumbnail.begin_shutdown();
        let _ = chapter_menu::begin_shutdown_mkv_split();
        self.makemkv_cli.begin_shutdown();
        self.bd_backup.begin_shutdown();
        headless_daemon::shutdown(self);
        if let Ok(mut guard) = self.watcher.lock() {
            if let Some(watcher) = guard.take() {
                watcher.stop();
            }
        }
        webui::shutdown();
        logging::record_info("app", "应用退出：清理完成（mpv/helper/后台任务已收尾）");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn event_bus_fanout_and_raii_unsubscribe() {
        let bus = EventBus::new();
        let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let seen_clone = Arc::clone(&seen);
        let sub = bus.subscribe(move |name, payload| {
            seen_clone
                .lock()
                .unwrap()
                .push((name.to_string(), payload.clone()));
        });
        bus.emit("cd://event", &serde_json::json!({ "ok": true }));
        assert_eq!(seen.lock().unwrap().len(), 1);
        drop(sub);
        bus.emit("cd://event", &serde_json::json!({ "ok": false }));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn engine_runtime_defaults_have_no_archive_hook() {
        let rt = EngineRuntime::new();
        assert!(!rt.host_hooks.has_archive());
        assert!(!rt.host_hooks.has_shell_settings());
    }
}
