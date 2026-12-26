//! 外部播放器交接（External Player Handoff）：媒体票据 + 允许目录 + HTTP Range 流。
//!
//! WebUI 不转码、不做 SMB 服务器：浏览器/脚本先通过
//! `POST /api/v1/media/ticket`（或宿主 `webui_media_handoff`）为**一个已存在的媒体
//! 文件**铸一张 15 分钟有效的 128 位随机票据，再把 `streamUrl`（HTTP Range，纯 Rust
//! 64 KiB 分块）或 `playlistUrl`（`.m3u`，含同目录字幕）交给本地 `mpv`/PotPlayer/VLC/
//! Infuse 直接打开。票据认证替代 Bearer，因此播放器无需正确处理自定义请求头。
//!
//! # 安全边界
//!
//! - **只允许已注册的媒体根**：`headless.outputDir`、活动/最近抓取/备份/CD 任务的输出
//!   目录，以及各命令成功产出后显式 [`register_media_root`] 的目录；每个目标都经
//!   [`blushift_core::media_access::validate_media_target`] 规范化 + 扩展名白名单校验，
//!   绝不允许任意文件系统读取（`..`/符号链接逃逸/根外路径一律拒绝）。
//! - 票据是 32 位十六进制（16 字节 OS 随机数）、进程内存储、15 分钟 TTL、最多 256 张，
//!   只绑定一个已规范化的媒体文件；过期/未知票据返回 404（不泄露路径）。
//! - SMB 地址来自 `webui-settings.json` 的 `smbBaseUrl`，经
//!   [`blushift_core::media_access::validate_smb_base_url`] 校验；为空时 `smbPath=null`。
//! - 日志/错误信息不回传票据之外的文件系统细节；本模块不联网、不执行进程。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use blushift_core::media_access::{
    discover_sibling_subtitles, map_to_smb_path, render_m3u_with_start, validate_media_target,
    validate_smb_base_url,
};

use crate::deps::env::ProbeEnv;
use crate::runtime::EngineRuntime;

use super::new_token;

/// 票据有效期（15 分钟；足够用户把地址粘进播放器）。
pub(crate) const MEDIA_TICKET_TTL: Duration = Duration::from_secs(15 * 60);
/// 票据表上限（超出后淘汰最旧条目；防止内存增长）。
pub(crate) const MAX_MEDIA_TICKETS: usize = 256;
/// 单张票据的十六进制长度（16 字节 → 32 位）。
pub(crate) const MEDIA_TICKET_HEX_LEN: usize = 32;
/// HTTP 流分块大小（64 KiB；内存占用有界，不把整个文件读进内存）。
pub(crate) const MEDIA_STREAM_CHUNK_BYTES: usize = 64 * 1024;

// ─────────────────────────────────────────────────────────────────────────────
// 票据表
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct TicketEntry {
    path: PathBuf,
    created: Instant,
}

#[derive(Debug, Default)]
struct TicketState {
    tickets: HashMap<String, TicketEntry>,
}

/// 线程安全的单文件票据表（进程内单例；测试可独立构造）。
#[derive(Debug, Default)]
pub(crate) struct MediaTicketStore {
    state: Mutex<TicketState>,
}

impl MediaTicketStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, TicketState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 删除过期票据（在每次 mint/resolve 时调用；成本 O(n)，n ≤ 256）。
    fn prune(state: &mut TicketState, now: Instant) {
        state
            .tickets
            .retain(|_, entry| now.duration_since(entry.created) < MEDIA_TICKET_TTL);
    }

    /// 为已规范化的媒体文件铸票（32 位小写十六进制，OS 随机数）。
    pub(crate) fn mint(&self, path: &Path) -> String {
        let now = Instant::now();
        let mut state = self.lock();
        Self::prune(&mut state, now);
        // 上限：淘汰最旧条目（普通进度场景远低于 256 张）。
        while state.tickets.len() >= MAX_MEDIA_TICKETS {
            let Some(oldest) = state
                .tickets
                .iter()
                .min_by_key(|(_, entry)| entry.created)
                .map(|(ticket, _)| ticket.clone())
            else {
                break;
            };
            state.tickets.remove(&oldest);
        }
        let mut ticket = new_token();
        // 极小概率碰撞：重新生成（不覆盖已绑定文件）。
        while state.tickets.contains_key(&ticket) {
            ticket = new_token();
        }
        state.tickets.insert(
            ticket.clone(),
            TicketEntry {
                path: path.to_path_buf(),
                created: now,
            },
        );
        ticket
    }

    /// 解析票据 → 已规范化的媒体路径（过期/未知返回 `None`）。
    pub(crate) fn resolve(&self, ticket: &str) -> Option<PathBuf> {
        if ticket.len() != MEDIA_TICKET_HEX_LEN || !is_hex(ticket) {
            return None;
        }
        let now = Instant::now();
        let mut state = self.lock();
        Self::prune(&mut state, now);
        state
            .tickets
            .get(ticket)
            .map(|entry| entry.path.clone())
    }

    /// 当前有效票据数量（测试/诊断用）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn len(&self) -> usize {
        let now = Instant::now();
        let mut state = self.lock();
        Self::prune(&mut state, now);
        state.tickets.len()
    }
}

fn is_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 进程级票据表。
static MEDIA_TICKETS: OnceLock<MediaTicketStore> = OnceLock::new();

fn ticket_store() -> &'static MediaTicketStore {
    MEDIA_TICKETS.get_or_init(MediaTicketStore::new)
}

// ─────────────────────────────────────────────────────────────────────────────
// 允许目录
// ─────────────────────────────────────────────────────────────────────────────

/// 已注册的媒体根集合（线程安全；去重、保留顺序）。
#[derive(Debug, Default)]
pub struct AllowedMediaRoots {
    roots: Mutex<Vec<PathBuf>>,
}

impl AllowedMediaRoots {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<PathBuf>> {
        self.roots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 注册一个媒体根（空路径/相对路径/含 `..`/文件系统根目录/重复路径忽略）。
    ///
    /// WebUI 媒体交接允许根必须来自具体产物目录；绝不能因为设置或命令参数传了
    /// `C:\`、`G:\`、`/` 就把整块盘/整个文件系统注册成可读范围。存在性在铸票时校验。
    pub(crate) fn register(&self, path: impl AsRef<Path>) {
        let path = path.as_ref();
        if path.as_os_str().is_empty()
            || !path.is_absolute()
            || path.parent().is_none()
            || path
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return;
        }
        let mut roots = self.lock();
        if !roots.iter().any(|existing| existing == path) {
            roots.push(path.to_path_buf());
        }
    }

    /// 注册多个媒体根。
    pub(crate) fn register_all(&self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            self.register(path);
        }
    }

    /// 当前根快照（克隆；调用方随后可自由规范化/过滤）。
    pub(crate) fn snapshot(&self) -> Vec<PathBuf> {
        self.lock().clone()
    }
}

/// 进程级已注册媒体根（产出路径的命令在成功/启动时调用 [`register_media_root`]）。
static REGISTERED_MEDIA_ROOTS: OnceLock<AllowedMediaRoots> = OnceLock::new();

fn registered_media_roots() -> &'static AllowedMediaRoots {
    REGISTERED_MEDIA_ROOTS.get_or_init(AllowedMediaRoots::new)
}

/// 把命令产出目录加入 WebUI 外部播放器允许根（幂等；进程级）。
///
/// 在抓取/备份/拆集/CD/Headless 产物生成处调用；只影响 WebUI 媒体交接白名单。
pub fn register_media_root(path: impl AsRef<Path>) {
    registered_media_roots().register(path);
}

/// 允许根的完整集合（HTTP 服务快照 + 全局注册 + 活动/最近任务输出目录）。
pub(crate) fn server_allowed_roots(
    configured: &AllowedMediaRoots,
    runtime: Option<&Arc<EngineRuntime>>,
) -> Vec<PathBuf> {
    let mut roots = registered_media_roots().snapshot();
    roots.extend(configured.snapshot());
    if let Some(runtime) = runtime {
        roots.extend(runtime.bd_rip.media_output_roots());
        roots.extend(runtime.bd_backup.media_output_roots());
        roots.extend(runtime.cd_rip.media_output_roots());
    }
    roots
}

/// 允许根的完整集合：显式注册 + `headless.outputDir` + 活动/最近任务输出目录。
pub(crate) fn allowed_media_roots(
    env: &ProbeEnv,
    runtime: Option<&Arc<EngineRuntime>>,
) -> Vec<PathBuf> {
    let mut roots = registered_media_roots().snapshot();
    let loaded = crate::headless_daemon::config::read_settings(env);
    let output_dir = loaded.settings.output_dir.trim();
    if !output_dir.is_empty() {
        roots.push(PathBuf::from(output_dir));
    }
    if let Some(runtime) = runtime {
        roots.extend(runtime.bd_rip.media_output_roots());
        roots.extend(runtime.bd_backup.media_output_roots());
        roots.extend(runtime.cd_rip.media_output_roots());
    }
    roots
}

/// HTTP 服务启动时的根集合（配置快照 + 全局注册；不含 Tauri state）。
pub(crate) fn server_media_roots(env: &ProbeEnv) -> AllowedMediaRoots {
    let roots = AllowedMediaRoots::new();
    roots.register_all(registered_media_roots().snapshot());
    let loaded = crate::headless_daemon::config::read_settings(env);
    let output_dir = loaded.settings.output_dir.trim();
    if !output_dir.is_empty() {
        roots.register(output_dir);
    }
    roots
}

// ─────────────────────────────────────────────────────────────────────────────
// 交接 DTO 与铸票
// ─────────────────────────────────────────────────────────────────────────────

/// 同目录字幕（外部播放器可直接加载的 HTTP 流）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaSubtitleDto {
    /// 字幕文件名。
    pub file_name: String,
    /// SMB 路径（`smbBaseUrl` 未配置时为 `null`）。
    pub smb_path: Option<String>,
    /// HTTP Range 流地址（票据已绑定该字幕文件）。
    pub stream_url: String,
}

/// `webui_media_handoff` / `POST /api/v1/media/ticket` 返回。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaHandoffDto {
    /// 128 位随机票据（32 位小写十六进制；15 分钟有效，单文件绑定）。
    pub ticket: String,
    /// 媒体文件名（不含目录）。
    pub file_name: String,
    /// SMB 路径（`smbBaseUrl` 未配置/文件不在其根下时为 `null`）。
    pub smb_path: Option<String>,
    /// HTTP Range 流地址（本地 mpv/PotPlayer/VLC/Infuse 可直接打开）。
    pub stream_url: String,
    /// `.m3u` 播放列表地址（含字幕轨道；`Content-Disposition: attachment`）。
    pub playlist_url: String,
    /// 是否音频（`flac`/`mka` 等；UI 可据此选择播放器图标）。
    pub is_audio: bool,
    /// 同目录字幕（按文件名排序）。
    pub subtitles: Vec<MediaSubtitleDto>,
}

/// 文件名（无目录；非 UTF-8 时回退显示路径尾段）。
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| path.display().to_string())
}

fn is_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "flac" | "mka" | "mp3" | "m4a" | "wav" | "aac" | "ogg" | "opus"
            )
        })
}

/// 媒体扩展名 → HTTP `Content-Type`（含 `charset` 的文本字幕）。
pub(crate) fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mkv" => "video/x-matroska",
        "m2ts" | "mts" => "video/mp2t",
        "mp4" | "m4v" => "video/mp4",
        "flac" => "audio/flac",
        "mka" => "audio/x-matroska",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" | "opus" => "audio/ogg",
        "ass" | "ssa" => "text/plain; charset=utf-8",
        "srt" | "vtt" | "sup" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn stream_url(base_url: &str, ticket: &str) -> String {
    format!(
        "{}/api/v1/media/stream?ticket={ticket}",
        base_url.trim_end_matches('/')
    )
}

fn playlist_url(base_url: &str, ticket: &str) -> String {
    format!(
        "{}/api/v1/media/playlist.m3u?ticket={ticket}",
        base_url.trim_end_matches('/')
    )
}

/// 从已校验的 WebUI 设置取外部播放器交接 SMB 根地址（非法值当作未配置）。
pub(crate) fn validated_smb_base(settings: &super::WebUiSettings) -> String {
    validate_smb_base_url(&settings.smb_base_url).unwrap_or_default()
}

/// 为一个媒体文件铸票并生成外部播放器交接信息。
///
/// `base_url` 由调用方按当前请求 Host / 服务状态给出（例如 `http://127.0.0.1:17890`）；
/// `smb_base` 是已校验的 `smbBaseUrl`（空 = `smbPath=null`）。目标必须位于 `media_roots`
/// 中某一根下、已存在、扩展名在白名单内，否则返回 `[WEBUI_INVALID_PATH]` /
/// `[MEDIA_ACCESS_*]` 错误；绝不读取根外文件。
pub(crate) fn handoff_for_path(
    media_roots: &[PathBuf],
    raw_path: &str,
    base_url: &str,
    smb_base: &str,
) -> Result<MediaHandoffDto, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains('\r')
        || trimmed.contains('\n')
        || !Path::new(trimmed).is_absolute()
    {
        return Err(format!(
            "[WEBUI_INVALID_PATH] 媒体路径必须是服务器（NAS 主机）上的绝对路径，例如 \
             D:\\\\Rips\\\\Movie.mkv 或 /mnt/rips/movie.mkv；收到 {raw_path:?}"
        ));
    }
    let (allowed_root, canonical_target) =
        validate_media_target(media_roots, Path::new(trimmed))?;

    let ticket = ticket_store().mint(&canonical_target);
    let file_name = file_name_of(&canonical_target);
    let stream = stream_url(base_url, &ticket);

    let mut subtitles = Vec::new();
    for subtitle in discover_sibling_subtitles(&canonical_target) {
        // 字幕也必须落在允许根内（同目录通常会通过；显式校验防止符号链接逃逸）。
        let Ok((subtitle_root, canonical_subtitle)) =
            validate_media_target(media_roots, &subtitle)
        else {
            continue;
        };
        let subtitle_ticket = ticket_store().mint(&canonical_subtitle);
        subtitles.push(MediaSubtitleDto {
            file_name: file_name_of(&canonical_subtitle),
            smb_path: map_to_smb_path(smb_base, &subtitle_root, &canonical_subtitle),
            stream_url: stream_url(base_url, &subtitle_ticket),
        });
    }

    let playlist = playlist_url(base_url, &ticket);
    Ok(MediaHandoffDto {
        ticket,
        file_name,
        smb_path: map_to_smb_path(smb_base, &allowed_root, &canonical_target),
        stream_url: stream,
        playlist_url: playlist,
        is_audio: is_audio_path(&canonical_target),
        subtitles,
    })
}

/// 渲染某张已存在票据对应的 `.m3u`（媒体流 + 同目录字幕；不重新铸媒体票）。
pub(crate) fn playlist_for_ticket(
    media_roots: &[PathBuf],
    ticket: &str,
    base_url: &str,
) -> Result<(String, String), String> {
    let (_root, canonical_target) = resolve_stream_target(media_roots, ticket)?;
    let title = file_name_of(&canonical_target);
    let stream = stream_url(base_url, ticket);
    let mut subtitle_urls: Vec<(String, String)> = Vec::new();
    for subtitle in discover_sibling_subtitles(&canonical_target) {
        let Ok((_subtitle_root, canonical_subtitle)) =
            validate_media_target(media_roots, &subtitle)
        else {
            continue;
        };
        let subtitle_ticket = ticket_store().mint(&canonical_subtitle);
        subtitle_urls.push((
            file_name_of(&canonical_subtitle),
            stream_url(base_url, &subtitle_ticket),
        ));
    }
    // Inspect only the already approved file. No local paths, sidecar
    // contents or client-supplied playback options enter a ticket playlist.
    let start = blushift_core::chapter::split::vlc_start_for_mkv(&canonical_target);
    let playlist = render_playlist(&title, &stream, &subtitle_urls, start);
    Ok((title, playlist))
}

/// 解析票据并复核允许根；返回已规范化媒体路径。
pub(crate) fn resolve_stream_target(
    media_roots: &[PathBuf],
    ticket: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let path = ticket_store()
        .resolve(ticket)
        .ok_or_else(|| "[WEBUI_MEDIA_TICKET_INVALID] 媒体票据无效或已过期（有效期 15 分钟）".to_string())?;
    validate_media_target(media_roots, &path)
}

/// 渲染 `.m3u`（媒体流 + 同目录字幕；使用已存在的票据，不重新铸票）。
///
/// `subtitle_tickets` 为 `(标签, 字幕流 URL)`。
pub(crate) fn render_playlist(
    title: &str,
    stream_url: &str,
    subtitle_urls: &[(String, String)],
    vlc_start_ns: Option<u64>,
) -> String {
    let pairs: Vec<(&str, &str)> = subtitle_urls
        .iter()
        .map(|(label, url)| (label.as_str(), url.as_str()))
        .collect();
    render_m3u_with_start(title, stream_url, &pairs, vlc_start_ns)
}

/// 解析 `Range: bytes=start-end`（单区间；返回闭区间 `(start, end)`）。
///
/// 支持 `bytes=0-9`、`bytes=100-`、`bytes=-100`；多区间/非法/超界返回 `Err(())`
/// （HTTP 层转换为 `416 Range Not Satisfiable`）。
pub(crate) fn parse_range_header(raw: &str, total: u64) -> Result<(u64, u64), ()> {
    if total == 0 {
        return Err(());
    }
    let spec = raw.trim();
    let spec = spec
        .strip_prefix("bytes=")
        .or_else(|| spec.strip_prefix("BYTES="))
        .ok_or(())?
        .trim();
    if spec.contains(',') {
        return Err(());
    }
    let (start_text, end_text) = spec.split_once('-').ok_or(())?;
    let start_text = start_text.trim();
    let end_text = end_text.trim();
    if start_text.is_empty() {
        // 后缀区间：bytes=-N（最后 N 字节）。
        let suffix: u64 = end_text.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        return Ok((total.saturating_sub(suffix), total - 1));
    }
    let start: u64 = start_text.parse().map_err(|_| ())?;
    if start >= total {
        return Err(());
    }
    let end = if end_text.is_empty() {
        total - 1
    } else {
        let end: u64 = end_text.parse().map_err(|_| ())?;
        if end < start {
            return Err(());
        }
        end.min(total - 1)
    };
    Ok((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, bytes).expect("write");
    }

    #[test]
    fn register_ignores_roots_parent_traversal_and_relative_paths() {
        let roots = AllowedMediaRoots::new();
        // 空/相对/`..`/文件系统根一律忽略（`/` 在 Windows 是 rooted-relative，同样拒绝）。
        for path in [
            "",
            "relative",
            "..",
            "../media",
            "/",
            r"C:\",
            r"G:\",
            r"C:\Rips\..\Media",
            "/srv/media/../show",
        ] {
            roots.register(path);
        }

        #[cfg(windows)]
        let normal = r"D:\Rips\Show";
        #[cfg(not(windows))]
        let normal = "/srv/media/show";

        roots.register(normal);
        roots.register(normal); // 幂等去重
        assert_eq!(
            roots.snapshot(),
            vec![PathBuf::from(normal)],
            "只有具体媒体目录应被注册；根目录/穿越/相对路径必须忽略"
        );
    }

    #[test]
    fn tickets_are_hex_bound_and_expire_out_of_the_store() {
        let store = MediaTicketStore::new();
        let path = Path::new(r"D:\Rips\movie.mkv");
        let ticket = store.mint(path);
        assert_eq!(ticket.len(), MEDIA_TICKET_HEX_LEN);
        assert!(is_hex(&ticket));
        assert_eq!(store.resolve(&ticket), Some(path.to_path_buf()));
        assert_eq!(store.resolve("not-a-ticket"), None);
        assert_eq!(store.resolve(&"g".repeat(32)), None, "非十六进制必须拒绝");
        assert_eq!(store.len(), 1);
        let second = store.mint(path);
        assert_ne!(second, ticket, "每次铸票必须唯一");
    }

    #[test]
    fn expired_tickets_are_pruned_before_resolve() {
        let store = MediaTicketStore::new();
        let path = Path::new(r"D:\Rips\movie.mkv");
        let ticket = store.mint(path);
        {
            let mut state = store.lock();
            let entry = state.tickets.get_mut(&ticket).expect("ticket");
            entry.created =
                Instant::now() - MEDIA_TICKET_TTL - Duration::from_millis(1);
        }
        assert_eq!(store.resolve(&ticket), None, "过期票据必须失效");
        assert_eq!(store.len(), 0, "过期票据应被清理");
    }

    #[test]
    fn ticket_store_is_bounded() {
        let store = MediaTicketStore::new();
        for index in 0..(MAX_MEDIA_TICKETS + 32) {
            store.mint(&PathBuf::from(format!("C:/media/{index}.mkv")));
        }
        assert!(store.len() <= MAX_MEDIA_TICKETS);
    }

    #[test]
    fn handoff_validates_root_extension_and_returns_urls() {
        let root = TempDir::new("media-handoff");
        let media = root.path().join("movie.mkv");
        write(&media, b"mkv-bytes");
        write(&root.path().join("movie.zh.ass"), b"sub");
        let env = ProbeEnv::for_test(root.path());
        let smb_base = super::validated_smb_base(&crate::webui::WebUiSettings {
            smb_base_url: "smb://nas/media".to_string(),
            ..Default::default()
        });
        let dto = handoff_for_path(
            &[root.path().to_path_buf()],
            &media.display().to_string(),
            "http://127.0.0.1:17890",
            &smb_base,
        )
        .expect("handoff");
        assert_eq!(dto.file_name, "movie.mkv");
        assert!(!dto.is_audio);
        assert_eq!(dto.stream_url, format!("http://127.0.0.1:17890/api/v1/media/stream?ticket={}", dto.ticket));
        assert!(dto.playlist_url.contains("/api/v1/media/playlist.m3u?ticket="));
        assert_eq!(dto.subtitles.len(), 1);
        assert_eq!(dto.subtitles[0].file_name, "movie.zh.ass");
        assert!(
            dto.smb_path
                .as_deref()
                .is_some_and(|path| path.starts_with("smb://nas/media/")),
            "配置 smbBaseUrl 后应映射 SMB 路径：{:?}",
            dto.smb_path
        );

        // 未配置 smbBaseUrl 时 smbPath 为 null。
        let no_smb = handoff_for_path(
            &[root.path().to_path_buf()],
            &media.display().to_string(),
            "http://127.0.0.1:17890",
            "",
        )
        .expect("handoff without smb");
        assert!(no_smb.smb_path.is_none());

        // 根外文件必须拒绝（即使存在且扩展名合法）。
        let outside = TempDir::new("media-handoff-outside");
        let escape = outside.path().join("escape.mkv");
        write(&escape, b"mkv");
        let error = handoff_for_path(
            &[root.path().to_path_buf()],
            &escape.display().to_string(),
            "http://127.0.0.1:17890",
            "",
        )
        .unwrap_err();
        assert!(error.contains("MEDIA_ACCESS_OUTSIDE_ROOT"), "{error}");

        // 非白名单扩展名拒绝。
        let text = root.path().join("notes.txt");
        write(&text, b"text");
        let error = handoff_for_path(
            &[root.path().to_path_buf()],
            &text.display().to_string(),
            "http://127.0.0.1:17890",
            "",
        )
        .unwrap_err();
        assert!(error.contains("MEDIA_ACCESS_EXTENSION"), "{error}");
        let _ = env;
    }

    #[test]
    fn range_parser_handles_open_closed_and_suffix_ranges() {
        assert_eq!(parse_range_header("bytes=0-9", 100), Ok((0, 9)));
        assert_eq!(parse_range_header("bytes=90-", 100), Ok((90, 99)));
        assert_eq!(parse_range_header("bytes=-10", 100), Ok((90, 99)));
        assert_eq!(parse_range_header("bytes=99-999", 100), Ok((99, 99)));
        for invalid in ["", "items=0-9", "bytes=", "bytes=5-4", "bytes=100-", "bytes=0-1,4-5", "bytes=-0"] {
            assert!(parse_range_header(invalid, 100).is_err(), "应拒绝：{invalid}");
        }
    }
}
