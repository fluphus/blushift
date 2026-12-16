//! System UI locale and the session's native labels. Only a known language tag reaches JS.
use std::sync::Mutex;
use tauri::{Manager, WebviewWindow, menu::MenuItem};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
pub(crate) enum Language {
    #[serde(rename = "zh-CN")]
    Chinese,
    #[serde(rename = "en")]
    English,
    #[serde(rename = "ja")]
    Japanese,
}

impl Language {
    fn from_tag(tag: &str) -> Option<Self> {
        let primary = tag.trim().split(['-', '_', '.', '@']).next()?;
        match primary.to_ascii_lowercase().as_str() {
            "zh" => Some(Self::Chinese),
            "en" => Some(Self::English),
            "ja" => Some(Self::Japanese),
            _ => None,
        }
    }

    pub(crate) fn initialization_script(self) -> &'static str {
        match self {
            Self::Chinese => ";window.__BLUSHIFT_SYSTEM_LANGUAGE__='zh-CN';",
            Self::English => ";window.__BLUSHIFT_SYSTEM_LANGUAGE__='en';",
            Self::Japanese => ";window.__BLUSHIFT_SYSTEM_LANGUAGE__='ja';",
        }
    }

    pub(crate) fn tray(self) -> (&'static str, &'static str) {
        match self {
            Self::Chinese => ("显示主窗口", "退出"),
            Self::English => ("Show Blushift", "Quit"),
            Self::Japanese => ("メインウィンドウを表示", "終了"),
        }
    }

    pub(crate) fn preview_title(self) -> &'static str {
        match self {
            Self::Chinese => "菜单预览 · Blushift",
            Self::English => "Menu Preview · Blushift",
            Self::Japanese => "メニュープレビュー · Blushift",
        }
    }
}

#[cfg(windows)]
pub(crate) fn system() -> Language {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserPreferredUILanguages(
            flags: u32,
            count: *mut u32,
            names: *mut u16,
            length: *mut u32,
        ) -> i32;
        fn GetUserDefaultUILanguage() -> u16;
    }
    const MUI_LANGUAGE_NAME: u32 = 8;
    let (mut count, mut size) = (0, 0);
    // SAFETY: null requests the buffer length, in UTF-16 code units. On the second call
    // the buffer and both out parameters are live and sized as reported by Windows.
    let size_ok = unsafe {
        GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if size_ok != 0 && (1..=65536).contains(&size) {
        let mut names = vec![0; size as usize];
        let ok = unsafe {
            GetUserPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                &mut count,
                names.as_mut_ptr(),
                &mut size,
            )
        };
        if ok != 0 {
            return names
                .split(|&c| c == 0)
                .take_while(|name| !name.is_empty())
                .find_map(|name| Language::from_tag(&String::from_utf16_lossy(name)))
                .unwrap_or(Language::English);
        }
    }
    // SAFETY: no arguments or external memory. Keep just PRIMARYLANGID.
    match unsafe { GetUserDefaultUILanguage() } & 0x03ff {
        0x04 => Language::Chinese,
        0x11 => Language::Japanese,
        _ => Language::English,
    }
}

#[cfg(any(not(windows), test))]
fn unix_language(get: impl Fn(&str) -> Option<String>) -> Language {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(&get)
        .find(|tag| !tag.is_empty());
    if matches!(locale.as_deref(), Some("C" | "POSIX")) {
        return Language::English;
    }
    get("LANGUAGE")
        .unwrap_or_default()
        .split(':')
        .chain(locale.as_deref())
        .find_map(Language::from_tag)
        .unwrap_or(Language::English)
}

#[cfg(not(windows))]
pub(crate) fn system() -> Language {
    unix_language(|key| std::env::var(key).ok())
}

pub(crate) struct TrayItems(pub MenuItem<tauri::Wry>, pub MenuItem<tauri::Wry>);

pub(crate) fn current(app: &tauri::AppHandle) -> Language {
    *app.state::<Mutex<Language>>()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// The preference lives in the client's local storage, not in the shared engine config.
#[tauri::command]
pub(crate) fn shell_set_language(window: WebviewWindow, language: Language) -> Result<(), String> {
    if window.label() != "main" {
        return Err("Only the main window can change the application language.".into());
    }
    let app = window.app_handle();
    *app.state::<Mutex<Language>>()
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = language;
    if let Some(preview) = app.get_webview_window("chapter-preview") {
        let _ = preview.set_title(language.preview_title());
    }
    if let Some(items) = app.try_state::<TrayItems>() {
        let (show, quit) = language.tray();
        items.0.set_text(show).map_err(|e| e.to_string())?;
        items.1.set_text(quit).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Language::*;

    #[test]
    fn regional_and_posix_tags() {
        for tag in ["zh-TW", "ZH_hans", "zh_CN.UTF-8", "zh"] {
            assert_eq!(Language::from_tag(tag), Some(Chinese));
        }
        assert_eq!(Language::from_tag("ja_JP@variant"), Some(Japanese));
        assert_eq!(Language::from_tag("en-GB"), Some(English));
        assert_eq!(Language::from_tag("japanese"), None);
    }

    #[test]
    fn locale_priority_and_english_fallback() {
        let choice = |vars: &[(&str, &str)]| {
            unix_language(|key| {
                vars.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            })
        };
        assert_eq!(choice(&[]), English);
        assert_eq!(choice(&[("LANG", "de_DE.UTF-8")]), English);
        assert_eq!(
            choice(&[("LANGUAGE", "fr:ja:zh"), ("LANG", "en_US")]),
            Japanese
        );
        assert_eq!(
            choice(&[("LC_MESSAGES", "zh_SG"), ("LANG", "ja_JP")]),
            Chinese
        );
        assert_eq!(choice(&[("LC_ALL", "fr"), ("LANG", "ja_JP")]), English);
        assert_eq!(choice(&[("LC_ALL", "C"), ("LANGUAGE", "zh")]), English);
        assert_eq!(
            choice(&[("LANGUAGE", "xx';alert(0);//"), ("LANG", "fr")]),
            English
        );
    }

    #[test]
    fn only_ui_tags_can_change_native_labels() {
        for (tag, language) in [("en", English), ("zh-CN", Chinese), ("ja", Japanese)] {
            let decoded: Language = serde_json::from_value(serde_json::json!(tag)).unwrap();
            assert_eq!(decoded, language);
            assert!(decoded.initialization_script().contains(tag));
        }
        assert!(serde_json::from_str::<Language>("\"fr\"").is_err());
    }
}
