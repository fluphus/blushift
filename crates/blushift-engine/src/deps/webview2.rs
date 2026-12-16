//! WebView2 Runtime 探测（Tauri 2 的前端运行时；只读注册表 `pv` 值）。
//!
//! 查询顺序（`docs/DEPENDENCIES.md`）：HKLM 32 位视图 → HKLM 64 位视图 → HKCU 32/64 位视图。
//! WebView2 版本号没有硬性最低值检查（Tauri 2 对运行时版本的要求随 wry 版本变化），
//! 只要 `pv` 可解析且不是「未安装」哨兵值就视为可用；解析失败给 `Warn` 而不是误报 `Missing`。
//!
//! 「未安装」的微软官方约定：`pv` 为空、`null` 或 `"0.0.0.0"` 都表示 Runtime **未安装**；
//! 因此全零版本必须跳过（否则会误报 `Ok`），全部候选都是哨兵值时按 `Missing` 处理。

use super::registry::{self, Hive, RegistryReader};
use super::version;
use super::{ProbeResult, ProbeState};

/// 探测结果 id。
pub const ID: &str = "webview2";
/// EdgeUpdate 客户端注册表值名（版本）。
pub const VERSION_VALUE: &str = "pv";

/// 候选（hive, 键路径）：32 位视图优先（系统级安装的常见位置）。
///
/// 注册表「32/64 位视图」由键路径里的 `WOW6432Node` 表达，与 hive 无关；HKLM/HKCU 共用同一组键，
/// 因此只在 [`super::registry::paths`] 维护两份常量，避免四处重复字面量。
const CANDIDATES: [(Hive, &str); 4] = [
    (Hive::LocalMachine, registry::paths::WEBVIEW2_CLIENT_WOW6432),
    (Hive::LocalMachine, registry::paths::WEBVIEW2_CLIENT_64),
    (Hive::CurrentUser, registry::paths::WEBVIEW2_CLIENT_WOW6432),
    (Hive::CurrentUser, registry::paths::WEBVIEW2_CLIENT_64),
];

/// 已找到的 WebView2 版本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebView2Info {
    /// 规范化版本（如 `158.0.4370.33`）。
    pub version: String,
    /// 命中的注册表键路径（诊断用）。
    pub key: String,
    /// 命中的 hive。
    pub hive: Hive,
}

/// `pv` 是否为「未安装」哨兵值（空/`null`/全零版本，如 `0.0.0.0`）。
pub fn is_absent_sentinel(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") || version::is_zero_version(trimmed)
}

/// 按顺序只读查询 WebView2 Runtime 注册表项（跳过「未安装」哨兵值）。
pub fn locate(registry: &dyn RegistryReader) -> Option<WebView2Info> {
    for (hive, key) in CANDIDATES {
        let Some(raw) = registry.read_string(hive, key, VERSION_VALUE) else {
            continue;
        };
        if is_absent_sentinel(&raw) {
            continue;
        }
        if let Some(version) = version::parse_version_token(&raw) {
            return Some(WebView2Info {
                version,
                key: key.to_string(),
                hive,
            });
        }
    }
    None
}

/// 探测 WebView2（不安装、不修改系统）。
pub fn probe(registry: &dyn RegistryReader) -> ProbeResult {
    if let Some(info) = locate(registry) {
        return ProbeResult::new(
            ID,
            ProbeState::Ok,
            format!(
                "WebView2 Runtime 已安装（pv={}，注册表：{} {}）",
                info.version,
                hive_label(info.hive),
                info.key
            ),
        )
        .with_version(info.version);
    }

    // 区分「键存在但 pv 是未安装哨兵值」/「pv 不可解析」与「完全没装」，前者给准确诊断。
    for (hive, key) in CANDIDATES {
        if !registry.key_exists(hive, key) {
            continue;
        }
        let raw = registry
            .read_string(hive, key, VERSION_VALUE)
            .unwrap_or_default();
        if is_absent_sentinel(&raw) {
            return ProbeResult::new(
                ID,
                ProbeState::Missing,
                format!(
                    "WebView2 注册表项的 pv 为「未安装」哨兵值（原值：{}，{} {}）；\
                     微软规范约定空、null 与 0.0.0.0 都表示 Runtime 未安装",
                    if raw.trim().is_empty() {
                        "(空)"
                    } else {
                        raw.trim()
                    },
                    hive_label(hive),
                    key
                ),
            );
        }
        return ProbeResult::new(
            ID,
            ProbeState::Warn,
            format!(
                "WebView2 注册表项存在但 pv 无法解析（原值：{}）；请确认安装是否完整",
                raw.trim()
            ),
        );
    }

    ProbeResult::new(
        ID,
        ProbeState::Missing,
        "未检测到 WebView2 Runtime（Windows 11 / 已更新的 Windows 10 通常自带；\
         缺失时安装器需引导安装 Evergreen Runtime）",
    )
}

/// hive 的展示名。
fn hive_label(hive: Hive) -> &'static str {
    match hive {
        Hive::LocalMachine => "HKLM",
        Hive::CurrentUser => "HKCU",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::registry::MockRegistry;
    use crate::deps::registry::paths;

    #[test]
    fn wow6432_hklm_is_preferred() {
        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                paths::WEBVIEW2_CLIENT_WOW6432,
                VERSION_VALUE,
                "158.0.4370.33",
            )
            .with_string(
                Hive::LocalMachine,
                paths::WEBVIEW2_CLIENT_64,
                VERSION_VALUE,
                "100.0.0.0",
            );

        let info = locate(&registry).unwrap();
        assert_eq!(info.version, "158.0.4370.33");
        assert_eq!(info.hive, Hive::LocalMachine);
        assert!(info.key.contains("WOW6432Node"));

        let result = probe(&registry);
        assert_eq!(result.state, ProbeState::Ok);
        assert_eq!(result.version.as_deref(), Some("158.0.4370.33"));
    }

    #[test]
    fn falls_back_to_64bit_and_hkcu() {
        let registry = MockRegistry::new().with_string(
            Hive::CurrentUser,
            paths::WEBVIEW2_CLIENT_64,
            VERSION_VALUE,
            "120.1.2.3",
        );
        let info = locate(&registry).unwrap();
        assert_eq!(info.hive, Hive::CurrentUser);
        assert_eq!(info.version, "120.1.2.3");
    }

    #[test]
    fn missing_is_reported_as_missing() {
        let result = probe(&MockRegistry::new());
        assert_eq!(result.id, ID);
        assert_eq!(result.state, ProbeState::Missing);
        assert_eq!(result.version, None);
    }

    #[test]
    fn unparsable_pv_is_warn_not_missing() {
        let registry = MockRegistry::new()
            .with_key(Hive::LocalMachine, paths::WEBVIEW2_CLIENT_WOW6432)
            .with_string(
                Hive::LocalMachine,
                paths::WEBVIEW2_CLIENT_WOW6432,
                VERSION_VALUE,
                "garbage",
            );
        let result = probe(&registry);
        assert_eq!(result.state, ProbeState::Warn);
        assert!(result.detail.contains("无法解析"));
    }

    #[test]
    fn zeroed_sentinel_pv_is_missing_not_ok() {
        // 微软规范：pv = "0.0.0.0" 表示 WebView2 未安装，不能报 Ok。
        let registry = MockRegistry::new()
            .with_key(Hive::LocalMachine, paths::WEBVIEW2_CLIENT_64)
            .with_string(
                Hive::LocalMachine,
                paths::WEBVIEW2_CLIENT_64,
                VERSION_VALUE,
                "0.0.0.0",
            );
        assert!(locate(&registry).is_none());
        let result = probe(&registry);
        assert_eq!(result.state, ProbeState::Missing, "{result:?}");
        assert!(result.detail.contains("0.0.0.0"), "{}", result.detail);
    }

    #[test]
    fn sentinel_is_skipped_in_favour_of_next_valid_candidate() {
        let registry = MockRegistry::new()
            .with_string(
                Hive::LocalMachine,
                paths::WEBVIEW2_CLIENT_WOW6432,
                VERSION_VALUE,
                "0.0.0.0",
            )
            .with_string(
                Hive::LocalMachine,
                paths::WEBVIEW2_CLIENT_64,
                VERSION_VALUE,
                "120.1.2.3",
            );
        let info = locate(&registry).unwrap();
        assert_eq!(info.version, "120.1.2.3");
        assert_eq!(info.key, paths::WEBVIEW2_CLIENT_64);
    }

    #[test]
    fn empty_or_null_pv_is_absent() {
        assert!(is_absent_sentinel(""));
        assert!(is_absent_sentinel("  "));
        assert!(is_absent_sentinel("null"));
        assert!(is_absent_sentinel("NULL"));
        assert!(is_absent_sentinel("0.0.0.0"));
        assert!(!is_absent_sentinel("158.0.4370.33"));
    }
}
