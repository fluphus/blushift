//! 一个可缩放的菜单对照窗。仅主窗口能指定截图，不开放创建任意窗口或打开外部 URL 的权限。
use tauri::{
    Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder, async_runtime::Mutex,
};

const LABEL: &str = "chapter-preview";

#[derive(Default)]
pub(crate) struct PreviewState(Mutex<Option<Source>>);

struct Source {
    owner: String,
    image_path: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Action {
    Open,
    Update,
    Release,
}

fn owns(current: &Option<Source>, owner: &str) -> bool {
    current.as_ref().is_some_and(|source| source.owner == owner)
}

pub(crate) fn close(app: &tauri::AppHandle) {
    if let Some(preview) = app.get_webview_window(LABEL) {
        let _ = preview.destroy();
    }
}

/// 异步执行，避免 Windows 在 UI 线程中创建第二个 WebView 时死锁。
#[tauri::command]
pub(crate) async fn chapter_preview_window(
    window: WebviewWindow,
    state: State<'_, PreviewState>,
    action: Action,
    owner: String,
    image_path: Option<String>,
) -> Result<(), String> {
    if window.label() != "main" || owner.is_empty() || owner.len() > 128 {
        return Err("只有主窗口的章节编辑器可以打开预览".into());
    }
    let app = window.app_handle();
    let mut current = state.0.lock().await;
    if !matches!(action, Action::Open) && !owns(&current, &owner) {
        return Ok(());
    }
    if matches!(action, Action::Release) {
        *current = None;
        close(app);
        return Ok(());
    }
    let existing = app.get_webview_window(LABEL);
    if existing.is_none() && matches!(action, Action::Update) {
        // 用户手动关闭的对照窗不因下一次截屏而重新打开。
        *current = None;
        return Ok(());
    }
    let image_path = image_path
        .filter(|path| !path.is_empty())
        .ok_or("缺少菜单截图")?;
    let source = Source { owner, image_path };
    if let Some(preview) = existing {
        *current = Some(source);
        // 通知内容固定，不把路径、OCR 文本或图片拼进脚本。
        preview
            .eval("window.dispatchEvent(new Event('blushift-menu-refresh'))")
            .map_err(|error| error.to_string())?;
        if matches!(action, Action::Open) {
            preview.unminimize().map_err(|error| error.to_string())?;
            preview.set_focus().map_err(|error| error.to_string())?;
        }
    } else {
        WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("index.html".into()))
            .title(crate::language::current(app).preview_title())
            .initialization_script("window.__BLUSHIFT_CHAPTER_PREVIEW__ = true;")
            .inner_size(920.0, 564.0)
            .min_inner_size(360.0, 240.0)
            .disable_drag_drop_handler()
            .build()
            .map_err(|error| format!("无法打开菜单预览：{error}"))?;
        *current = Some(source);
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn chapter_preview_current(
    window: WebviewWindow,
    state: State<'_, PreviewState>,
) -> Result<String, String> {
    if window.label() != LABEL {
        return Err("请在菜单预览窗口读取截图".into());
    }
    let path = state
        .0
        .lock()
        .await
        .as_ref()
        .map(|source| source.image_path.clone())
        .ok_or("请重新选择菜单截图")?;
    // 复用现有缓存目录、文件类型、大小和路径检查。
    crate::tauri_commands::chapter_preview(path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_editors_cannot_replace_or_close_a_different_preview() {
        let state = Some(Source {
            owner: "current-editor".into(),
            image_path: "synthetic.png".into(),
        });
        assert!(owns(&state, "current-editor"));
        assert!(!owns(&state, "previous-editor"));
        assert!(!owns(&None, "current-editor"));
    }
}
