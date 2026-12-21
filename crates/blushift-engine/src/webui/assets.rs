//! W1：前端静态资源来源与页面注入。
//!
//! WebUI 不再自带一套手写页面，而是**直接复用应用构建出的前端**：
//!
//! - 生产运行时：读取编译期内嵌进 `blushift-engine` 的同一套 `app/dist`
//!   （`index.html` + `/assets/*`，见 [`crate::embedded_dist`]）；
//! - 测试/诊断：注入 [`AssetSource::Dir`] 临时目录（`--web-dir` 覆盖），完全不碰
//!   真实用户前端/系统目录；
//! - 逃生舱：[`AssetSource::Custom`] 允许宿主注入任意读取函数（本仓库不使用）。
//!
//! [`inject_bridge`] 在 `index.html` 的 `<head>` 最前面插入浏览器桥脚本
//! （`/__webui/bridge.js`），使现有 React App 在浏览器里通过同源 HTTP 调用后端；
//! 注入是幂等的，并且不会改写应用自己的资源引用。

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// 前端入口文件名（Tauri `frontendDist` 的入口）。
pub(crate) const INDEX_ASSET: &str = "index.html";
/// 浏览器桥脚本的 HTTP 路径（由 `http.rs` 直接返回 [`super::bridge::BRIDGE_JS`]）。
pub(crate) const BRIDGE_URL: &str = "/__webui/bridge.js";
/// 桥注入标记（避免重复注入）。
const BRIDGE_TAG: &str =
    r#"<script data-blushift-webui="bridge" src="/__webui/bridge.js"></script>"#;

/// 静态资源读取函数（[`AssetSource::Custom`] 逃生舱）。
pub type AssetReader = Arc<dyn Fn(&str) -> Option<(Vec<u8>, String)> + Send + Sync>;

/// 静态资源来源。
#[derive(Clone)]
pub enum AssetSource {
    /// 生产：编译期嵌入二进制的前端资源（`crate::embedded_dist`）。
    Embedded,
    /// 测试/诊断/`--web-dir`：磁盘目录（只读；路径经过白名单校验）。
    Dir(PathBuf),
    /// 逃生舱：宿主自定义读取函数（输入为已规范化的相对路径）。
    Custom(AssetReader),
}

impl fmt::Debug for AssetSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Embedded => formatter.write_str("AssetSource::Embedded"),
            Self::Dir(dir) => formatter.debug_tuple("AssetSource::Dir").field(dir).finish(),
            Self::Custom(_) => formatter.write_str("AssetSource::Custom(..)"),
        }
    }
}

impl AssetSource {
    pub(super) fn gzip(&self, request_path: &str) -> Option<(&'static [u8], &'static str)> {
        if !matches!(self, Self::Embedded) {
            return None;
        }
        crate::embedded_dist::get_gzip(&normalize_asset_path(request_path)?)
    }

    /// 读取一个资源：返回 `(bytes, mime)`；不存在/路径非法返回 `None`。
    pub fn get(&self, request_path: &str) -> Option<(Vec<u8>, String)> {
        let normalized = normalize_asset_path(request_path)?;
        match self {
            Self::Embedded => crate::embedded_dist::get_asset(&normalized)
                .map(|(bytes, mime)| (bytes.to_vec(), mime.to_string())),
            Self::Dir(dir) => {
                let file = dir.join(&normalized);
                let bytes = std::fs::read(&file).ok()?;
                Some((bytes, mime_type_for(&normalized).to_string()))
            }
            Self::Custom(reader) => reader(&normalized),
        }
    }

    /// 入口 HTML（`/`、`/index.html`、SPA 回退路径共用）。
    pub fn index_html(&self) -> Option<String> {
        self.get(INDEX_ASSET)
            .map(|(bytes, _)| String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// 把 HTTP 路径规范化为资源相对路径（纯函数；拒绝目录遍历/编码/磁盘前缀）。
fn normalize_asset_path(raw: &str) -> Option<String> {
    let path = raw.split(['?', '#']).next().unwrap_or("");
    let path = path.trim_start_matches('/');
    let path = if path.is_empty() {
        INDEX_ASSET.to_string()
    } else if path.ends_with('/') {
        format!("{path}{INDEX_ASSET}")
    } else {
        path.to_string()
    };
    if path.len() > 512 || path.is_empty() {
        return None;
    }
    // 只允许静态资源常见字符；拒绝 `..`、反斜杠、百分号编码、盘符/绝对路径与 NUL。
    if !path
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '/'))
    {
        return None;
    }
    if path
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    Some(path)
}

/// 扩展名 → MIME（`Dir` 回退用；内嵌资源自带构建期 MIME，生产不依赖此表）。
fn mime_type_for(path: &str) -> &'static str {
    let extension = path
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "html" | "htm" => "text/html",
        "js" | "mjs" => "text/javascript",
        "css" => "text/css",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "json" | "map" => "application/json",
        "wasm" => "application/wasm",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

/// 在入口 HTML 中注入桥脚本（幂等；插到 `<head>` 之后，确保早于 App 的 module 脚本执行）。
pub(crate) fn inject_bridge(html: &str) -> String {
    if html.contains(BRIDGE_TAG) {
        return html.to_string();
    }
    let lower = html.to_ascii_lowercase();
    if let Some(index) = lower.find("<head>") {
        let insert_at = index + "<head>".len();
        let mut out = String::with_capacity(html.len() + BRIDGE_TAG.len() + 1);
        out.push_str(&html[..insert_at]);
        out.push('\n');
        out.push_str(BRIDGE_TAG);
        out.push_str(&html[insert_at..]);
        return out;
    }
    if let Some(index) = lower.find("<html") {
        if let Some(close) = html[index..].find('>') {
            let insert_at = index + close + 1;
            let mut out = String::with_capacity(html.len() + BRIDGE_TAG.len() + 1);
            out.push_str(&html[..insert_at]);
            out.push('\n');
            out.push_str(BRIDGE_TAG);
            out.push_str(&html[insert_at..]);
            return out;
        }
    }
    let mut out = String::with_capacity(html.len() + BRIDGE_TAG.len() + 1);
    out.push_str(BRIDGE_TAG);
    out.push('\n');
    out.push_str(html);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_paths_are_relative_and_cannot_escape() {
        assert_eq!(normalize_asset_path("/").as_deref(), Some("index.html"));
        assert_eq!(
            normalize_asset_path("/index.html?x=1").as_deref(),
            Some("index.html")
        );
        assert_eq!(
            normalize_asset_path("/assets/app-1.js").as_deref(),
            Some("assets/app-1.js")
        );
        assert_eq!(
            normalize_asset_path("/assets/").as_deref(),
            Some("assets/index.html")
        );
        for bad in [
            "/../secret",
            "/assets/../../windows/win.ini",
            "/assets\\app.js",
            "/assets/%2e%2e/app.js",
            "/C:/Windows/win.ini",
            "/a b.js",
            "/assets//app.js",
            "/assets/./app.js",
        ] {
            assert!(normalize_asset_path(bad).is_none(), "必须拒绝：{bad}");
        }
    }

    #[test]
    fn dir_source_serves_index_and_assets() {
        let root = crate::deps::test_support::TempDir::new("webui-assets-dir");
        std::fs::create_dir_all(root.path().join("assets")).expect("创建资源目录失败");
        std::fs::write(
            root.path().join("index.html"),
            b"<html><body>app</body></html>",
        )
        .expect("写入 index 失败");
        std::fs::write(root.path().join("assets/app.js"), b"console.log(1)").expect("写入 js 失败");
        let assets = AssetSource::Dir(root.path().to_path_buf());

        let (index, mime) = assets.get("/").expect("应能读取 index");
        assert_eq!(mime, "text/html");
        assert!(String::from_utf8_lossy(&index).contains("app"));
        let (js, mime) = assets.get("/assets/app.js").expect("应能读取 js");
        assert_eq!(mime, "text/javascript");
        assert_eq!(js, b"console.log(1)");
        assert!(assets.get("/assets/missing.js").is_none());
        assert!(assets.get("/../../etc/passwd").is_none());
    }

    #[test]
    fn embedded_source_serves_compile_time_assets_without_tauri() {
        let assets = AssetSource::Embedded;
        if crate::embedded_dist::has_assets() {
            let (index, mime) = assets.get("/").expect("内嵌构建必须能读取 index.html");
            assert!(
                mime.starts_with("text/html"),
                "内嵌 index.html 的 MIME 应为 text/html：{mime}"
            );
            assert!(
                !index.is_empty(),
                "内嵌 index.html 不能为空（app/dist 构建产物）"
            );
            assert!(
                assets.index_html().is_some_and(|html| !html.is_empty()),
                "入口 HTML 必须可用"
            );
            // 不存在的资源仍是 None；路径穿越在 normalize 阶段就被拒绝。
            assert!(assets.get("/assets/definitely-missing.js").is_none());
            assert!(assets.get("/../../C:/Windows/win.ini").is_none());
        } else {
            // `app/dist` 未构建时没有内嵌资源：读取返回 None，不得 panic。
            assert!(assets.get("/").is_none());
            assert!(assets.index_html().is_none());
        }
    }

    #[test]
    fn custom_source_receives_normalized_paths() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen);
        let assets = AssetSource::Custom(Arc::new(move |path: &str| {
            seen_clone.lock().unwrap().push(path.to_string());
            Some((b"custom".to_vec(), "text/plain".to_string()))
        }));
        let (bytes, mime) = assets.get("/assets/app.js").expect("合法路径必须回调");
        assert_eq!(bytes, b"custom");
        assert_eq!(mime, "text/plain");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &["assets/app.js".to_string()],
            "回调只能收到规范化后的相对路径"
        );
        assert!(assets.get("/assets/./app.js").is_none(), "非法路径不得回调");
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(format!("{assets:?}").contains("Custom"));
    }

    #[test]
    fn bridge_injection_precedes_module_script_and_is_idempotent() {
        let html = "<!doctype html><html><head><meta charset=\"utf-8\">\
                    <script type=\"module\" src=\"/assets/index.js\"></script></head><body></body></html>";
        let injected = inject_bridge(html);
        assert!(injected.contains(BRIDGE_TAG));
        let bridge_at = injected.find(BRIDGE_TAG).expect("必须注入");
        let module_at = injected.find("type=\"module\"").expect("模块脚本应保留");
        assert!(bridge_at < module_at, "桥脚本必须早于应用模块脚本");
        assert!(
            injected.contains("<meta charset=\"utf-8\">"),
            "不得改写原页面"
        );
        assert_eq!(inject_bridge(&injected), injected, "注入必须幂等");
    }

    #[test]
    fn bridge_injection_handles_html_without_head() {
        let injected = inject_bridge("<html lang=\"zh\"><body>x</body></html>");
        assert!(injected.contains(BRIDGE_TAG));
        assert!(injected.find(BRIDGE_TAG).unwrap() < injected.find("<body>").unwrap());

        let fragment = inject_bridge("plain fragment");
        assert!(fragment.starts_with(BRIDGE_TAG));
    }
}
