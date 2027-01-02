//! 非随包分发依赖的官方获取入口（R75）。
//!
//! 设计目标：**「去哪拿官方原件」也只有一份真值源**。MakeMKV / KEYDB / WebView2 / libmmbd
//! 这类不能随包分发（版权/EULA/系统组件/社区数据）的依赖，用户在依赖页与抓取页看到的是
//! 官方页面 / 官方直链 / 官方校验文件链接——这些 URL 全部记录在仓库根
//! [`deps-lock.json`](../../../../deps-lock.json)：
//!
//! - 受安装器管理的组件：条目内的 `links`（`vendorPage` / `downloadPage` / `downloadUrl` /
//!   `checksumUrl` / `notes`）；
//! - 不随包分发的外部工具：顶层 `vendorLinks.<id>`（同名字段，另加 `displayName`）。
//!
//! 安全边界（硬约束）：
//! - **运行期只读、不联网、不下载、不安装**：本模块不做任何 HTTP 请求，也不写文件；
//! - **URL 只能来自编译期嵌入的锁文件**：命令层不接受前端传入的 URL，只接受
//!   `componentId + kind`；未知组件/字段 → [`VendorLinkError::Unknown`]（`[VENDOR_LINK_UNKNOWN]`）；
//! - **HTTPS + 域名白名单**（[`VENDOR_LINK_ALLOWED_HOSTS`]）：启动校验（`manifest::validate_deps_lock`）
//!   与打开前（[`open_vendor_link_with`]）各校验一次（纵深防御；即使锁文件被篡改也拒绝乱开）；
//! - **打开动作可注入**：生产实现走系统默认浏览器（`commands.rs` 内的 `tauri-plugin-opener`），
//!   单测注入 [`MockLinkOpener`] 记录 URL——**绝不真打开浏览器**；
//! - **不做任何自动下载/静默安装**：MakeMKV 等必须由用户手动下载安装（UI 只给入口与说明）。
//!
//! 链接种类（`kind`）：`vendorPage`（官方项目/下载页）、`downloadPage`（具体下载页）、
//! `downloadUrl`（当前版本官方直链）、`checksumUrl`（官方哈希/校验文件）。

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::deps::manifest::{deps_lock, lock_component};

/// 允许打开的官方链接域名白名单（**精确匹配**，大小写不敏感）。
///
/// 只收录 `deps-lock.json` 当前实际使用的官方域名 + 极少量同机构官方域；
/// 新增来源必须先加白名单、再改锁文件（单一真值源不意味着允许任意 URL）。
pub const VENDOR_LINK_ALLOWED_HOSTS: &[&str] = &[
    // mpv 官方站点与 GitHub Releases（mpv / cyanrip / Adoptium 的发布资产页）
    "mpv.io",
    "github.com",
    // Adoptium / Temurin
    "adoptium.net",
    // VideoLAN（libbluray）
    "www.videolan.org",
    "download.videolan.org",
    "code.videolan.org",
    // MakeMKV 官方站点（含 www；`makemkv.com` 用于不带 www 的规范化地址）
    "www.makemkv.com",
    "makemkv.com",
    "download.makemkv.com", // 官方下载和校验文件
    // KEYDB：fvonline 社区库
    "fvonline-db.bplaced.net",
    // Xiph（flac）
    "xiph.org",
    "downloads.xiph.org",
    // MKVToolNix 便携包、校验文件及源码
    "mkvtoolnix.download",
    // Microsoft（WebView2 / 文档）
    "developer.microsoft.com",
    "learn.microsoft.com",
    "go.microsoft.com",
];

/// 外部工具（不随包分发）在 `vendorLinks` 中的稳定 id 顺序（UI 展示顺序）。
pub const EXTERNAL_VENDOR_IDS: &[&str] = &["makemkv", "webview2"];

/// 官方链接种类（对应 `deps-lock.json` 的字段名；serde 用 camelCase）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VendorLinkKind {
    /// 官方项目/软件页面。
    VendorPage,
    /// 具体版本下载页。
    DownloadPage,
    /// 当前版本官方直链（可能随上游升级失效，UI 需注明）。
    DownloadUrl,
    /// 官方 SHA/校验文件链接。
    ChecksumUrl,
}

impl VendorLinkKind {
    /// 全部种类（稳定顺序：页面 → 下载页 → 直链 → 校验文件）。
    pub const ALL: [Self; 4] = [
        Self::VendorPage,
        Self::DownloadPage,
        Self::DownloadUrl,
        Self::ChecksumUrl,
    ];

    /// 机器可读名称（= `deps-lock.json` 字段名 / 前端 `kind` 参数值）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VendorPage => "vendorPage",
            Self::DownloadPage => "downloadPage",
            Self::DownloadUrl => "downloadUrl",
            Self::ChecksumUrl => "checksumUrl",
        }
    }

    /// 中文标签（按钮/提示文案）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::VendorPage => "官方页面",
            Self::DownloadPage => "官方下载页",
            Self::DownloadUrl => "官方直链",
            Self::ChecksumUrl => "官方校验文件",
        }
    }

    /// 解析前端传入的 `kind`（**只接受稳定字段名**；大小写/空白不敏感，拒绝 `..` 等）。
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "vendorPage" => Some(Self::VendorPage),
            "downloadPage" => Some(Self::DownloadPage),
            "downloadUrl" => Some(Self::DownloadUrl),
            "checksumUrl" => Some(Self::ChecksumUrl),
            _ => None,
        }
    }
}

/// 一个组件/外部工具的官方获取入口（`deps-lock.json` 的 `links` / `vendorLinks.<id>`）。
///
/// 所有字段可选（没有官方直链/校验文件的组件只填页面），但**有值即必须是白名单 HTTPS URL**
/// （`manifest::validate_deps_lock` 启动时校验；打开前再校验一次）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentLinks {
    /// 人类可读名称（仅 `vendorLinks` 外部工具使用；组件条目用组件自己的 `displayName`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// 官方项目/软件页面。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_page: Option<String>,
    /// 具体版本下载页。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_page: Option<String>,
    /// 当前版本官方直链（MakeMKV 会随版本升级变化）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    /// 官方 SHA/校验文件链接。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum_url: Option<String>,
    /// 中文说明（许可/分发边界/版本时效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl ComponentLinks {
    /// 按种类取链接（`None` = 该组件没有这类入口）。
    pub fn get(&self, kind: VendorLinkKind) -> Option<&str> {
        match kind {
            VendorLinkKind::VendorPage => self.vendor_page.as_deref(),
            VendorLinkKind::DownloadPage => self.download_page.as_deref(),
            VendorLinkKind::DownloadUrl => self.download_url.as_deref(),
            VendorLinkKind::ChecksumUrl => self.checksum_url.as_deref(),
        }
    }

    /// 是否一个 URL 都没有（UI 不需要展示入口）。
    pub fn has_any_url(&self) -> bool {
        VendorLinkKind::ALL
            .iter()
            .any(|kind| self.get(*kind).is_some())
    }
}

/// 严格校验一条官方链接：HTTPS + 无 userinfo/端口/空白/控制字符 + host 命中白名单。
///
/// 返回 `Err(中文原因)`；用于启动校验与打开前纵深防御（**不联网**）。
pub fn validate_vendor_url(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("不是 HTTPS 地址：{url:?}"))?;
    // 拒绝空白/控制字符/反斜杠/引号/尖括号（URL/壳注入面）：官方 URL 不会包含这些。
    if url
        .bytes()
        .any(|byte| byte <= b' ' || matches!(byte, b'\\' | b'"' | b'\'' | b'<' | b'>' | b'`'))
    {
        return Err(format!("包含非法字符：{url:?}"));
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(format!("缺少主机名：{url:?}"));
    }
    // userinfo / 端口 / IPv6 字面量一律拒绝：白名单只比较主机名，避免 `github.com@evil` 类绕过。
    if authority.contains('@') || authority.contains(':') || authority.contains('[') {
        return Err(format!("不允许 userinfo/端口/IPv6 字面量：{url:?}"));
    }
    let host = authority.to_ascii_lowercase();
    if !host
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-' || byte == b'_')
    {
        return Err(format!("主机名含非法字符：{url:?}"));
    }
    if !VENDOR_LINK_ALLOWED_HOSTS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&host))
    {
        return Err(format!("主机 {host:?} 不在官方链接白名单中：{url:?}"));
    }
    let tail = &rest[authority_end..];
    if !tail.starts_with('/') {
        return Err(format!("URL 必须带路径：{url:?}"));
    }
    Ok(())
}

/// 校验一个 `links` / `vendorLinks` 条目（供 `manifest::validate_deps_lock` 调用）。
///
/// - 每个存在的 URL 必须通过 [`validate_vendor_url`]；
/// - `require_vendor_page`：组件/外部工具都必须至少有一个官方页面入口（UI 永远有落点）；
/// - `notes` 不得包含 NUL/控制字符（避免前端渲染异常）。
pub fn validate_component_links(
    context: &str,
    links: &ComponentLinks,
    require_vendor_page: bool,
) -> Result<(), String> {
    if require_vendor_page && links.vendor_page.is_none() {
        return Err(format!("{context} 缺少 vendorPage（官方页面入口必填）"));
    }
    for kind in VendorLinkKind::ALL {
        if let Some(url) = links.get(kind) {
            validate_vendor_url(url)
                .map_err(|error| format!("{context} 的 links.{} 非法：{error}", kind.as_str()))?;
        }
    }
    if let Some(notes) = links.notes.as_deref()
        && notes.chars().any(char::is_control)
    {
        return Err(format!("{context} 的 links.notes 含控制字符"));
    }
    if !links.has_any_url() {
        return Err(format!("{context} 的 links 没有任何 URL"));
    }
    Ok(())
}

/// 组件/外部工具 id → 官方链接条目（先查受安装器管理的 `components`，再查 `vendorLinks`）。
///
/// 支持 `componentId` 别名（如 `mpv_libbluray_j2se` ↔ 锁文件 key `libbluray-jar`）；
/// 未知 id 返回 `None`（调用方映射为 `[VENDOR_LINK_UNKNOWN]`）。
pub fn links_for(id: &str) -> Option<&'static ComponentLinks> {
    if let Some(component) = lock_component(id)
        && let Some(links) = component.links.as_ref()
    {
        return Some(links);
    }
    deps_lock().vendor_links.get(id)
}

/// 查询某个组件/外部工具某类官方链接（只读、不联网；未知 → `None`）。
pub fn lookup_vendor_link(id: &str, kind: VendorLinkKind) -> Option<&'static str> {
    links_for(id)?.get(kind)
}

/// 展示用名称：外部工具取 `vendorLinks.displayName`，受管理组件取锁文件 `displayName`。
fn display_name_for(id: &str, links: &ComponentLinks) -> String {
    if let Some(name) = links.display_name.as_deref() {
        return name.to_string();
    }
    lock_component(id)
        .and_then(|component| component.display_name.as_deref())
        .unwrap_or(id)
        .to_string()
}

/// `vendor_links()` 命令的一项：某个组件/外部工具的官方获取入口快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VendorLinksEntry {
    /// 稳定 id（`probe_environment` 的组件 id / 外部工具 `makemkv` / `webview2`）。
    pub component_id: String,
    /// 展示名称（中文；来自锁文件）。
    pub display_name: String,
    /// `true` = 不随包分发的外部工具（`vendorLinks` 段）；`false` = 由安装器/离线包管理。
    pub external: bool,
    /// 官方项目/软件页面。
    pub vendor_page: Option<String>,
    /// 具体版本下载页。
    pub download_page: Option<String>,
    /// 当前版本官方直链（可能随上游升级失效）。
    pub download_url: Option<String>,
    /// 官方 SHA/校验文件链接。
    pub checksum_url: Option<String>,
    /// 中文说明（许可/分发边界/版本时效）。
    pub notes: Option<String>,
}

impl VendorLinksEntry {
    fn from_links(component_id: &str, links: &ComponentLinks, external: bool) -> Self {
        Self {
            component_id: component_id.to_string(),
            display_name: display_name_for(component_id, links),
            external,
            vendor_page: links.vendor_page.clone(),
            download_page: links.download_page.clone(),
            download_url: links.download_url.clone(),
            checksum_url: links.checksum_url.clone(),
            notes: links.notes.clone(),
        }
    }
}

/// 全部官方获取入口快照（`vendor_links()` 命令的数据源；**不联网、不写盘**）。
///
/// 顺序：受安装器管理的组件按 `manifest::all_components()` 的固定顺序，其后是
/// [`EXTERNAL_VENDOR_IDS`]（`makemkv` / `webview2`），最后是 `vendorLinks` 中未来新增的其它 key
/// （按 key 排序，便于阅读/测试稳定）。没有 `links` 的组件不出现。
pub fn vendor_links_snapshot() -> Vec<VendorLinksEntry> {
    let lock = deps_lock();
    let mut entries = Vec::new();
    let mut emitted = std::collections::BTreeSet::new();

    for spec in crate::deps::manifest::all_components() {
        // 锁文件按 key 存组件（`libbluray-jar`）但运行期 id 是 componentId
        // （`mpv_libbluray_j2se`）：用探测 id 再查一次，保证前端拿到的是探测 id。
        let Some(component) = lock_component(&spec.id) else {
            continue;
        };
        let Some(links) = component.links.as_ref() else {
            continue;
        };
        emitted.insert(spec.id.clone());
        entries.push(VendorLinksEntry::from_links(&spec.id, links, false));
    }

    for id in EXTERNAL_VENDOR_IDS {
        let Some(links) = lock.vendor_links.get(*id) else {
            continue;
        };
        emitted.insert((*id).to_string());
        entries.push(VendorLinksEntry::from_links(id, links, true));
    }
    for (id, links) in &lock.vendor_links {
        if emitted.contains(id) {
            continue;
        }
        entries.push(VendorLinksEntry::from_links(id, links, true));
    }
    entries
}

/// 打开官方链接失败的结构化原因（命令层映射为稳定 `[CODE]` 前缀）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VendorLinkError {
    /// 未知组件/外部工具 id，或该组件没有请求的链接种类（`[VENDOR_LINK_UNKNOWN]`）。
    Unknown,
    /// 锁文件中的 URL 未通过 HTTPS/域名白名单（`[VENDOR_LINK_BLOCKED]`，纵深防御，正常不应出现）。
    Blocked { url: String, detail: String },
    /// 系统默认浏览器/opener 调用失败（`[VENDOR_LINK_OPEN_FAILED]`）。
    OpenFailed { url: String, detail: String },
}

impl VendorLinkError {
    /// 稳定错误码（前端按前缀分支；契约见 `docs/COMMAND-CONTRACT.md`）。
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unknown => "VENDOR_LINK_UNKNOWN",
            Self::Blocked { .. } => "VENDOR_LINK_BLOCKED",
            Self::OpenFailed { .. } => "VENDOR_LINK_OPEN_FAILED",
        }
    }

    /// 前端展示文本：`[CODE] 中文说明`（与依赖层其它错误码风格一致）。
    pub fn message(&self) -> String {
        match self {
            Self::Unknown => format!(
                "[{}] 未知的组件或链接类型；只支持 deps-lock.json 中记录且带 links 的组件/外部工具，\
                 kind 仅接受 vendorPage / downloadPage / downloadUrl / checksumUrl",
                self.code()
            ),
            Self::Blocked { url, detail } => format!(
                "[{}] 官方链接未通过 HTTPS/域名白名单校验，已拒绝打开：{url}（{detail}）",
                self.code()
            ),
            Self::OpenFailed { url, detail } => format!(
                "[{}] 无法用系统默认浏览器打开：{url}（{detail}）；可改用界面上的「复制链接」手动打开",
                self.code()
            ),
        }
    }
}

impl fmt::Display for VendorLinkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

/// 外部链接打开器（生产 = 系统默认浏览器；单测 = [`MockLinkOpener`]，绝不真打开）。
pub trait ExternalLinkOpener {
    /// 打开一个已经过白名单校验的 HTTPS URL（实现方不得再做网络请求/下载）。
    fn open_url(&self, url: &str) -> Result<(), String>;
}

/// 一次成功打开的结果（命令层转 DTO 用；`url` 供 UI 复制/提示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorLinkOpenPlan {
    /// 组件/外部工具稳定 id。
    pub component_id: String,
    /// 展示名称（中文）。
    pub display_name: String,
    /// 链接种类。
    pub kind: VendorLinkKind,
    /// 实际打开的 URL（来自锁文件，已通过白名单）。
    pub url: &'static str,
}

/// 解析并打开官方链接（**白名单 + Mock 可注入**；未知组件/字段 → [`VendorLinkError::Unknown`]）。
///
/// 顺序：`kind` 解析 → 查锁文件 links → 打开前再次校验 URL → 交给注入的 opener。
/// 未知组件/字段不触碰 opener；Mock 单测据此断言「未知不打开」「只打开白名单 URL」。
pub fn open_vendor_link_with(
    opener: &dyn ExternalLinkOpener,
    component_id: &str,
    kind: &str,
) -> Result<VendorLinkOpenPlan, VendorLinkError> {
    let kind = VendorLinkKind::parse(kind).ok_or(VendorLinkError::Unknown)?;
    let links = links_for(component_id).ok_or(VendorLinkError::Unknown)?;
    let url = links.get(kind).ok_or(VendorLinkError::Unknown)?;
    // 启动校验已保证合法；这里再校验一次（纵深防御：锁被篡改/未来忘加校验也不会打开任意 URL）。
    if let Err(detail) = validate_vendor_url(url) {
        return Err(VendorLinkError::Blocked {
            url: url.to_string(),
            detail,
        });
    }
    if let Err(detail) = opener.open_url(url) {
        return Err(VendorLinkError::OpenFailed {
            url: url.to_string(),
            detail,
        });
    }
    Ok(VendorLinkOpenPlan {
        component_id: component_id.to_string(),
        display_name: display_name_for(component_id, links),
        kind,
        url,
    })
}

/// 记录型 Mock opener（**单测专用**：只记录 URL，绝不真打开浏览器）。
#[cfg(test)]
#[derive(Debug, Default)]
pub struct MockLinkOpener {
    opened: std::sync::Mutex<Vec<String>>,
    fail: bool,
}

#[cfg(test)]
impl MockLinkOpener {
    /// 成功记录 URL 的 Mock。
    pub fn new() -> Self {
        Self::default()
    }

    /// 打开必失败（模拟系统没有默认浏览器/ShellExecute 失败）。
    pub fn failing() -> Self {
        Self {
            opened: std::sync::Mutex::new(Vec::new()),
            fail: true,
        }
    }

    /// 已请求打开的 URL 列表（按顺序）。
    pub fn opened(&self) -> Vec<String> {
        self.opened
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[cfg(test)]
impl ExternalLinkOpener for MockLinkOpener {
    fn open_url(&self, url: &str) -> Result<(), String> {
        self.opened
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(url.to_string());
        if self.fail {
            Err("mock: 没有默认浏览器".to_string())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_parse_accepts_only_stable_camel_case_names() {
        for (text, expected) in [
            ("vendorPage", VendorLinkKind::VendorPage),
            (" downloadPage ", VendorLinkKind::DownloadPage),
            ("downloadUrl", VendorLinkKind::DownloadUrl),
            ("checksumUrl", VendorLinkKind::ChecksumUrl),
        ] {
            assert_eq!(VendorLinkKind::parse(text), Some(expected), "{text}");
        }
        for text in ["", "VENDORPAGE", "download_page", "url", "../vendorPage"] {
            assert_eq!(VendorLinkKind::parse(text), None, "{text}");
        }
        assert_eq!(
            VendorLinkKind::ALL.map(VendorLinkKind::as_str),
            ["vendorPage", "downloadPage", "downloadUrl", "checksumUrl"]
        );
    }

    #[test]
    fn validate_vendor_url_accepts_lock_file_official_links() {
        // 与 deps-lock.json 实际记录的 URL 保持同步（白名单/文案回归）。
        for url in [
            "https://www.makemkv.com/download/",
            "https://download.makemkv.com/download/Setup_MakeMKV_v2.1.0.exe",
            "https://download.makemkv.com/download/makemkv-sha-2.1.0.txt",
            "https://mpv.io/",
            "https://github.com/mpv-player/mpv/releases/tag/v0.42.0",
            "https://adoptium.net/temurin/releases/?version=8",
            "https://www.videolan.org/developers/libbluray.html",
            "https://code.videolan.org/videolan/libbluray/-/tree/a24f4fad4d62893de647abc8671397747b2359dd",
            "https://fvonline-db.bplaced.net/fv_download.php?lang=eng",
            "https://xiph.org/flac/",
            "https://xiph.org/flac/download.html",
            "https://developer.microsoft.com/microsoft-edge/webview2/",
        ] {
            validate_vendor_url(url).unwrap_or_else(|error| panic!("{url}: {error}"));
        }
    }

    #[test]
    fn validate_vendor_url_rejects_non_https_hosts_and_injection() {
        for url in [
            "http://www.makemkv.com/download/", // 非 HTTPS
            "ftp://www.makemkv.com/download/",
            "https://download.makemkv.com.evil.example/download/", // 不允许后缀伪装
            "https://evil.example/download/",    // host 不在白名单
            "https://github.com@evil.example/x", // userinfo 绕过
            "https://github.com:443/x",          // 端口
            "https://github.com\\@evil.example", // 反斜杠
            "https:///no-host",                  // 缺主机
            "https://github.com",                // 无路径
            "https://github.com/ x",             // 空白
            "https://vendor.page/../..",         // 仅校验 host，不解析路径；这里 host 不合法
        ] {
            assert!(validate_vendor_url(url).is_err(), "必须拒绝：{url}");
        }
        // 主机名大小写不敏感（浏览器等价），但字段值仍应是官方小写地址。
        validate_vendor_url("https://WWW.MakeMKV.com/download/").expect("大小写不敏感");
    }

    #[test]
    fn component_links_validation_requires_vendor_page_and_urls() {
        let empty = ComponentLinks::default();
        assert!(validate_component_links("x", &empty, true).is_err());
        assert!(validate_component_links("x", &empty, false).is_err());

        let only_notes = ComponentLinks {
            notes: Some("说明".to_string()),
            ..ComponentLinks::default()
        };
        assert!(validate_component_links("x", &only_notes, false).is_err());

        let mut ok = ComponentLinks {
            vendor_page: Some("https://www.makemkv.com/download/".to_string()),
            ..ComponentLinks::default()
        };
        validate_component_links("x", &ok, true).unwrap();
        ok.download_url = Some("http://www.makemkv.com/download/x.exe".to_string());
        assert!(
            validate_component_links("x", &ok, true).is_err(),
            "HTTP 直链必须拒绝"
        );
    }

    #[test]
    fn lock_file_links_are_all_whitelisted_https() {
        // 启动校验（manifest::validate_deps_lock）之外的独立回归：全量锁文件链接过白名单。
        let lock = deps_lock();
        for (key, component) in &lock.components {
            let links = component
                .links
                .as_ref()
                .unwrap_or_else(|| panic!("组件 {key} 缺 links"));
            validate_component_links(&format!("组件 {key}"), links, true)
                .unwrap_or_else(|error| panic!("{error}"));
        }
        for (id, links) in &lock.vendor_links {
            validate_component_links(&format!("vendorLinks.{id}"), links, true)
                .unwrap_or_else(|error| panic!("{error}"));
        }
    }

    #[test]
    fn snapshot_lists_managed_components_then_external_tools_in_stable_order() {
        let entries = vendor_links_snapshot();
        let ids: Vec<&str> = entries
            .iter()
            .map(|entry| entry.component_id.as_str())
            .collect();
        let mut expected = vec![
            "mpv",
            "jre8",
            "mpv_libbluray_j2se",
            "libmmbd",
            "keydb",
            "cyanrip",
            "flac",
        ];
        if crate::deps::manifest::ps_spec(crate::deps::manifest::REDUMPER_ID).is_some() {
            expected.extend(crate::deps::manifest::PS_IDS);
        }
        if crate::deps::manifest::mkvtoolnix_spec().is_some() {
            expected.push(crate::deps::manifest::MKVTOOLNIX_ID);
        }
        let managed = expected.len();
        expected.extend(["makemkv", "webview2"]);
        assert_eq!(ids, expected);
        // 受管理组件 → external=false；MakeMKV/WebView2 外部工具 → true。
        for entry in &entries[..managed] {
            assert!(!entry.external, "{}", entry.component_id);
            assert!(!entry.display_name.trim().is_empty());
            assert!(
                entry
                    .vendor_page
                    .as_deref()
                    .unwrap()
                    .starts_with("https://"),
                "{}",
                entry.component_id
            );
        }
        assert!(entries[managed].external && entries[managed + 1].external);

        let makemkv = &entries[managed];
        assert_eq!(makemkv.component_id, "makemkv");
        assert_eq!(
            makemkv.download_url.as_deref(),
            Some("https://download.makemkv.com/download/Setup_MakeMKV_v2.1.0.exe")
        );
        assert_eq!(
            makemkv.checksum_url.as_deref(),
            Some("https://download.makemkv.com/download/makemkv-sha-2.1.0.txt")
        );
        assert!(makemkv.notes.as_deref().unwrap().contains("60 天"));
        assert!(makemkv.notes.as_deref().unwrap().contains("不自动下载"));

        let webview2 = &entries[managed + 1];
        assert_eq!(webview2.component_id, "webview2");
        assert!(
            webview2
                .vendor_page
                .as_deref()
                .unwrap()
                .contains("webview2"),
            "WebView2 官方页面链接"
        );
        assert!(
            webview2
                .notes
                .as_deref()
                .unwrap()
                .contains("downloadBootstrapper")
        );

        // 没有下载直链的组件（libmmbd/keydb 等）允许 downloadUrl=None，但页面入口必须有。
        let libmmbd = entries
            .iter()
            .find(|entry| entry.component_id == "libmmbd")
            .unwrap();
        assert!(libmmbd.vendor_page.is_some());
        assert_eq!(libmmbd.download_url, None);
        assert_eq!(libmmbd.checksum_url, None);
    }

    #[test]
    fn lookup_vendor_link_supports_component_alias_and_external_ids() {
        // 运行期 id（componentId 别名）→ 锁文件 key（libbluray-jar）的 links。
        assert_eq!(
            lookup_vendor_link("mpv_libbluray_j2se", VendorLinkKind::DownloadPage),
            Some("https://code.videolan.org/videolan/libbluray/-/tree/a24f4fad4d62893de647abc8671397747b2359dd")
        );
        assert_eq!(
            lookup_vendor_link("libbluray-jar", VendorLinkKind::VendorPage),
            Some("https://www.videolan.org/developers/libbluray.html")
        );
        assert_eq!(
            lookup_vendor_link("makemkv", VendorLinkKind::DownloadUrl),
            Some("https://download.makemkv.com/download/Setup_MakeMKV_v2.1.0.exe")
        );
        assert_eq!(
            lookup_vendor_link("webview2", VendorLinkKind::VendorPage),
            Some("https://developer.microsoft.com/microsoft-edge/webview2/")
        );
        // 未知/无该字段 → None（命令层映射为 [VENDOR_LINK_UNKNOWN]）。
        assert_eq!(
            lookup_vendor_link("unknown-tool", VendorLinkKind::VendorPage),
            None
        );
        assert_eq!(
            lookup_vendor_link("makemkv", VendorLinkKind::DownloadPage),
            Some("https://www.makemkv.com/download/")
        );
        assert_eq!(
            lookup_vendor_link("libmmbd", VendorLinkKind::DownloadUrl),
            None
        );
    }

    #[test]
    fn open_vendor_link_with_mock_opens_only_whitelisted_url() {
        let opener = MockLinkOpener::new();
        let plan = open_vendor_link_with(&opener, "makemkv", "vendorPage").unwrap();
        assert_eq!(plan.component_id, "makemkv");
        assert_eq!(plan.kind, VendorLinkKind::VendorPage);
        assert_eq!(plan.url, "https://www.makemkv.com/download/");
        assert!(plan.display_name.contains("MakeMKV"));

        let plan = open_vendor_link_with(&opener, "makemkv", "downloadUrl").unwrap();
        assert_eq!(
            plan.url,
            "https://download.makemkv.com/download/Setup_MakeMKV_v2.1.0.exe"
        );
        assert_eq!(
            opener.opened(),
            vec![
                "https://www.makemkv.com/download/".to_string(),
                "https://download.makemkv.com/download/Setup_MakeMKV_v2.1.0.exe".to_string(),
            ]
        );

        // 每个快照 URL 都必须是白名单 HTTPS（打开前二次校验通过，但单测不真的打开）。
        for entry in vendor_links_snapshot() {
            let urls = [
                entry.vendor_page,
                entry.download_page,
                entry.download_url,
                entry.checksum_url,
            ];
            for url in urls.into_iter().flatten() {
                validate_vendor_url(&url).unwrap_or_else(|error| panic!("{error}"));
            }
        }
    }

    #[test]
    fn open_vendor_link_unknown_component_or_kind_never_calls_opener() {
        let opener = MockLinkOpener::new();
        for (component_id, kind) in [
            ("unknown-tool", "vendorPage"),
            ("makemkv", "homepage"),
            ("makemkv", ""),
            ("webview2", "checksumUrl"), // WebView2 没有校验文件链接
            ("libmmbd", "downloadUrl"),
        ] {
            let error = open_vendor_link_with(&opener, component_id, kind).unwrap_err();
            assert_eq!(error.code(), "VENDOR_LINK_UNKNOWN", "{component_id}/{kind}");
            assert!(
                error.message().starts_with("[VENDOR_LINK_UNKNOWN]"),
                "{}",
                error.message()
            );
        }
        assert!(
            opener.opened().is_empty(),
            "未知组件/字段绝不能打开任何 URL"
        );
    }

    #[test]
    fn open_vendor_link_opener_failure_is_stable_code_with_url() {
        let opener = MockLinkOpener::failing();
        let error = open_vendor_link_with(&opener, "makemkv", "downloadUrl").unwrap_err();
        assert_eq!(error.code(), "VENDOR_LINK_OPEN_FAILED");
        let message = error.message();
        assert!(
            message.starts_with("[VENDOR_LINK_OPEN_FAILED]"),
            "{message}"
        );
        assert!(message.contains("Setup_MakeMKV_v2.1.0.exe"), "{message}");
        assert!(
            message.contains("复制链接"),
            "应提示改用复制链接：{message}"
        );
    }

    #[test]
    fn blocked_error_message_is_stable() {
        let error = VendorLinkError::Blocked {
            url: "https://evil.example/x".to_string(),
            detail: "主机不在白名单".to_string(),
        };
        assert_eq!(error.code(), "VENDOR_LINK_BLOCKED");
        assert!(error.message().starts_with("[VENDOR_LINK_BLOCKED]"));
        assert!(error.message().contains("拒绝打开"));
    }

    #[test]
    fn allowed_hosts_are_stable_and_do_not_include_wildcards() {
        assert!(VENDOR_LINK_ALLOWED_HOSTS.len() >= 10);
        for host in VENDOR_LINK_ALLOWED_HOSTS {
            assert!(!host.contains('*') && !host.contains('/'), "{host}");
            assert_eq!(*host, host.to_ascii_lowercase(), "{host}");
        }
        assert!(VENDOR_LINK_ALLOWED_HOSTS.contains(&"www.makemkv.com"));
        assert!(VENDOR_LINK_ALLOWED_HOSTS.contains(&"developer.microsoft.com"));
    }
}
