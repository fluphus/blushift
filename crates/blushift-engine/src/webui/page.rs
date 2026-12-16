//! W1：WebUI 前端资源缺失时的**兜底诊断页**（`GET /` 仅在前端资源不可用时返回）。
//!
//! 正常路径下 WebUI 直接服务应用自己的前端（`index.html` + `/assets/*`，见
//! [`super::assets`]），页面与应用窗口完全一致；本文件只负责“应用前端没有构建/没有打进
//! 二进制”时的静态说明，避免返回空白页。因此这里**不再实现任何控制台功能**：
//! 无脚本、无 API 调用、无外部资源，只告诉用户如何修复。

/// 兜底诊断页（完全离线；无脚本、无外部资源）。
pub(crate) const PANEL_HTML: &str = r##"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="dark">
<meta name="referrer" content="no-referrer">
<title>Blushift · WebUI 前端资源不可用</title>
<style>
:root{color-scheme:dark;--bg:#080a10;--panel:#10141d;--line:#242b3a;--text:#e9edf6;--muted:#8a94a8;--accent:#ff4d7d}
*{box-sizing:border-box}
html,body{margin:0;min-height:100%;background:var(--bg);color:var(--text);font-family:"Segoe UI",system-ui,-apple-system,"Microsoft YaHei",sans-serif;font-size:14px;line-height:1.6}
body{display:flex;align-items:center;justify-content:center;padding:24px;min-height:100vh}
.card{width:100%;max-width:640px;padding:26px;border:1px solid var(--line);border-radius:14px;background:var(--panel)}
.mark{display:inline-flex;align-items:center;justify-content:center;width:38px;height:38px;border-radius:11px;background:linear-gradient(135deg,var(--accent),#a02bff);color:#fff;font-weight:800;font-size:19px;margin-bottom:12px}
h1{margin:0 0 10px;font-size:20px}
p{margin:0 0 12px;color:var(--muted);font-size:13px}
code{font-family:ui-monospace,Consolas,monospace;font-size:12.5px;color:#ffd0dd;background:#0b0e15;padding:2px 6px;border-radius:6px}
ul{margin:0;padding-left:18px;color:var(--muted);font-size:13px}
li{margin:4px 0}
</style>
</head>
<body>
<main class="card">
  <span class="mark" aria-hidden="true">B</span>
  <h1>WebUI 前端资源不可用</h1>
  <p>本面板直接复用 Blushift 应用自己的界面，但服务端没有找到已构建的前端入口（<code>index.html</code>）。</p>
  <p>请任选一种方式修复后重启 WebUI：</p>
  <ul>
    <li>在应用内使用「高级 → WebUI」设置卡重新启动面板（正式安装包应已内嵌前端资源）；</li>
    <li>开发环境先在仓库 <code>app</code> 目录执行 <code>npm run build</code>，再运行 Tauri 应用；</li>
    <li>确认安装目录完整（<code>app/dist</code> 或安装包内前端资源未被安全软件删除）。</li>
  </ul>
  <p>本页不提供任何 API 或写入功能；访问 token 校验在页面加载后由前端与接口层共同执行。</p>
</main>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::PANEL_HTML;

    #[test]
    fn fallback_page_is_self_contained_and_offline() {
        assert!(PANEL_HTML.len() > 800, "兜底页应完整");
        assert!(PANEL_HTML.starts_with("<!doctype html>"));
        assert!(PANEL_HTML.contains("Blushift"));
        assert!(PANEL_HTML.contains("前端资源不可用"));
        assert!(PANEL_HTML.contains("npm run build"));
        // 兜底页不是控制台：没有脚本/API/token 输入。
        assert!(!PANEL_HTML.contains("<script"));
        assert!(!PANEL_HTML.contains("/api/"));
        assert!(!PANEL_HTML.contains("sessionStorage"));
    }

    #[test]
    fn fallback_page_has_no_external_resources() {
        for forbidden in [
            "http://", "https://", "<link", "<img", "src=", "@import", "url(", "<iframe",
        ] {
            assert!(
                !PANEL_HTML.contains(forbidden),
                "兜底页不得包含外部资源/外链标记：{forbidden}"
            );
        }
        assert!(!PANEL_HTML.contains("innerHTML"));
    }
}
