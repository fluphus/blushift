//! 只读注册表访问（依赖探测用）。
//!
//! 设计：
//! - **只读**：本模块不提供任何写注册表 API（`winreg` 的 `set_value`/`create_subkey` 一律不用）；
//! - **可注入**：探测函数依赖 [`RegistryReader`] trait，测试用 [`MockRegistry`] 完全离线，
//!   不触碰真实注册表（满足「测试不得访问用户环境」的约束）；
//! - 读取失败一律降级为 `None`/空列表（探测必须能容忍缺键、权限不足、Wow64 重定向差异）。
//!
//! Linux/L0 平台化：`winreg` 只在 Windows 目标编译；非 Windows 保留同名
//! [`WindowsRegistry`] 类型但所有读取恒失败/为空，调用点零改动。探测层应把“注册表不可用”
//! 显示为「不适用 / 未验证」而不是「依赖缺失」（见 `platform::capabilities`）。

#[cfg(windows)]
use winreg::RegKey;
#[cfg(windows)]
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

/// 探测用到的注册表 hive 子集。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hive {
    /// `HKEY_LOCAL_MACHINE`
    LocalMachine,
    /// `HKEY_CURRENT_USER`
    CurrentUser,
}

/// 只读注册表访问抽象。
///
/// 所有实现都必须是**只读、无副作用、可失败降级**的；探测代码不得依赖读取成功。
pub trait RegistryReader {
    /// 读字符串值（REG_SZ / REG_EXPAND_SZ）；键/值不存在或权限不足 → `None`。
    fn read_string(&self, hive: Hive, subkey: &str, value: &str) -> Option<String>;

    /// 键是否存在（用于「安装痕迹」兜底判断）。
    fn key_exists(&self, hive: Hive, subkey: &str) -> bool;

    /// 枚举子键名（用于 JavaSoft 下按版本找 `JavaHome`）；失败返回空 `Vec`。
    fn subkey_names(&self, hive: Hive, subkey: &str) -> Vec<String>;
}

/// 真实 Windows 注册表（`winreg`）。
///
/// **只读实现**：只调用 `open_subkey` / `get_value::<String, _>` / `enum_keys`。
/// 只在运行时（`deps::probe_all`）使用；单元测试不实例化本类型，避免触碰真实注册表。
#[cfg(windows)]
pub struct WindowsRegistry;

#[cfg(windows)]
impl WindowsRegistry {
    pub const fn new() -> Self {
        Self
    }

    fn predef(hive: Hive) -> RegKey {
        match hive {
            Hive::LocalMachine => RegKey::predef(HKEY_LOCAL_MACHINE),
            Hive::CurrentUser => RegKey::predef(HKEY_CURRENT_USER),
        }
    }
}

#[cfg(windows)]
impl Default for WindowsRegistry {
    fn default() -> Self {
        Self
    }
}

#[cfg(windows)]
impl RegistryReader for WindowsRegistry {
    fn read_string(&self, hive: Hive, subkey: &str, value: &str) -> Option<String> {
        let key = Self::predef(hive).open_subkey(subkey).ok()?;
        key.get_value::<String, _>(value).ok()
    }

    fn key_exists(&self, hive: Hive, subkey: &str) -> bool {
        Self::predef(hive).open_subkey(subkey).is_ok()
    }

    fn subkey_names(&self, hive: Hive, subkey: &str) -> Vec<String> {
        let Ok(key) = Self::predef(hive).open_subkey(subkey) else {
            return Vec::new();
        };
        key.enum_keys()
            .filter_map(|name| name.ok())
            .collect::<Vec<_>>()
    }
}

/// 非 Windows 平台：没有注册表。
///
/// 保留同名类型/`Default`/trait 实现，使 `deps::probe_all`、`commands.rs` 等调用点零改动。
/// 所有读取恒为 `None`/`false`/空列表——探测层必须把这些项显示为“不适用”，不能当成
/// “已安装但读取失败”。Win32 注册表在 Linux 上没有任何等价物（见 `docs/LINUX-BUILD.md`）。
#[cfg(not(windows))]
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowsRegistry;

#[cfg(not(windows))]
impl WindowsRegistry {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(not(windows))]
impl RegistryReader for WindowsRegistry {
    fn read_string(&self, _hive: Hive, _subkey: &str, _value: &str) -> Option<String> {
        None
    }

    fn key_exists(&self, _hive: Hive, _subkey: &str) -> bool {
        false
    }

    fn subkey_names(&self, _hive: Hive, _subkey: &str) -> Vec<String> {
        Vec::new()
    }
}

/// 探测固定用到的注册表路径（集中管理，便于光驱窗口/其它机器上核对）。
pub mod paths {
    /// MakeMKV 32 位视图卸载项（Windows x64 上的常见位置）。
    pub const MAKEMKV_UNINSTALL_WOW6432: &str =
        r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\MakeMKV";
    /// MakeMKV 64 位视图卸载项（安装到 Program Files 时）。
    pub const MAKEMKV_UNINSTALL_64: &str =
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\MakeMKV";
    /// `HKCU\Software\MakeMKV`：已安装/已激活的兜底痕迹（可能只有激活信息、没有路径）。
    pub const MAKEMKV_USER: &str = r"Software\MakeMKV";

    /// JavaSoft JRE（32 位视图是 x86 JRE 的登记位置；x64 安装在 64 位视图）。
    pub const JAVASOFT_JRE: &str = r"SOFTWARE\JavaSoft\Java Runtime Environment";
    /// JavaSoft JRE 的 Wow6432Node 视图。
    pub const JAVASOFT_JRE_WOW6432: &str =
        r"SOFTWARE\WOW6432Node\JavaSoft\Java Runtime Environment";
    /// JavaSoft JDK（某些机器只装 JDK，JRE 目录不一定登记）。
    pub const JAVASOFT_JDK: &str = r"SOFTWARE\JavaSoft\Java Development Kit";
    /// JavaSoft JDK 的 Wow6432Node 视图。
    pub const JAVASOFT_JDK_WOW6432: &str = r"SOFTWARE\WOW6432Node\JavaSoft\Java Development Kit";

    /// WebView2 Runtime 的 EdgeUpdate 客户端 GUID（微软文档固定值）。
    pub const WEBVIEW2_CLIENT_ID: &str = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
    /// WebView2（32 位视图：系统级安装的常见位置；HKLM/HKCU 共用此键路径）。
    pub const WEBVIEW2_CLIENT_WOW6432: &str =
        r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
    /// WebView2（64 位视图；HKLM/HKCU 共用此键路径）。
    pub const WEBVIEW2_CLIENT_64: &str =
        r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
}

/// 内存 Mock（仅测试编译）：让探测逻辑可在**不触碰真实注册表**的前提下单测。
#[cfg(test)]
#[derive(Debug, Default)]
pub struct MockRegistry {
    /// (hive, subkey, value_name, value)
    values: Vec<(Hive, String, String, String)>,
    /// 显式登记的键（`read_string` 之外的「键存在」判定）。
    keys: Vec<(Hive, String)>,
    /// (hive, parent_subkey, child_name) 子键登记。
    subkeys: Vec<(Hive, String, String)>,
}

#[cfg(test)]
impl MockRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一个字符串值（同时登记键存在）。
    pub fn with_string(mut self, hive: Hive, subkey: &str, value: &str, data: &str) -> Self {
        self.values.push((
            hive,
            subkey.to_string(),
            value.to_string(),
            data.to_string(),
        ));
        self.keys.push((hive, subkey.to_string()));
        self
    }

    /// 只登记键存在。
    pub fn with_key(mut self, hive: Hive, subkey: &str) -> Self {
        self.keys.push((hive, subkey.to_string()));
        self
    }

    /// 登记子键（`subkey_names` 用）。
    pub fn with_subkey(mut self, hive: Hive, parent: &str, child: &str) -> Self {
        self.subkeys
            .push((hive, parent.to_string(), child.to_string()));
        self
    }
}

#[cfg(test)]
impl RegistryReader for MockRegistry {
    fn read_string(&self, hive: Hive, subkey: &str, value: &str) -> Option<String> {
        self.values
            .iter()
            .find(|(entry_hive, entry_key, entry_value, _)| {
                *entry_hive == hive && entry_key == subkey && entry_value == value
            })
            .map(|(_, _, _, data)| data.clone())
    }

    fn key_exists(&self, hive: Hive, subkey: &str) -> bool {
        self.keys
            .iter()
            .any(|(entry_hive, entry_key)| *entry_hive == hive && entry_key == subkey)
    }

    fn subkey_names(&self, hive: Hive, subkey: &str) -> Vec<String> {
        self.subkeys
            .iter()
            .filter(|(entry_hive, parent, _)| *entry_hive == hive && parent == subkey)
            .map(|(_, _, child)| child.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_reads_strings_only_from_registered_hive_and_key() {
        let registry = MockRegistry::new().with_string(
            Hive::LocalMachine,
            r"SOFTWARE\A",
            "DisplayVersion",
            "2.0.0",
        );

        assert_eq!(
            registry.read_string(Hive::LocalMachine, r"SOFTWARE\A", "DisplayVersion"),
            Some("2.0.0".to_string())
        );
        // 换 hive / 换值名 → 读不到。
        assert_eq!(
            registry.read_string(Hive::CurrentUser, r"SOFTWARE\A", "DisplayVersion"),
            None
        );
        assert_eq!(
            registry.read_string(Hive::LocalMachine, r"SOFTWARE\A", "InstallLocation"),
            None
        );
    }

    #[test]
    fn mock_key_exists_and_subkeys() {
        let registry = MockRegistry::new()
            .with_key(Hive::CurrentUser, paths::MAKEMKV_USER)
            .with_string(
                Hive::LocalMachine,
                paths::JAVASOFT_JRE,
                "CurrentVersion",
                "1.8",
            )
            .with_subkey(Hive::LocalMachine, paths::JAVASOFT_JRE, "1.8")
            .with_subkey(Hive::LocalMachine, paths::JAVASOFT_JRE, "1.7");

        assert!(registry.key_exists(Hive::CurrentUser, paths::MAKEMKV_USER));
        assert!(!registry.key_exists(Hive::LocalMachine, paths::MAKEMKV_USER));
        assert!(registry.key_exists(Hive::LocalMachine, paths::JAVASOFT_JRE));

        let mut versions = registry.subkey_names(Hive::LocalMachine, paths::JAVASOFT_JRE);
        versions.sort();
        assert_eq!(versions, vec!["1.7".to_string(), "1.8".to_string()]);
        assert!(
            registry
                .subkey_names(Hive::LocalMachine, r"SOFTWARE\NotThere")
                .is_empty()
        );
    }

    #[test]
    fn registry_paths_are_read_only_strings_with_expected_guids() {
        // 路径常量拼写回归（出错的后果是探测永远 Missing）。
        assert!(paths::MAKEMKV_UNINSTALL_WOW6432.contains("WOW6432Node"));
        assert!(paths::MAKEMKV_UNINSTALL_WOW6432.ends_with(r"Uninstall\MakeMKV"));
        assert!(paths::MAKEMKV_UNINSTALL_64.ends_with(r"Uninstall\MakeMKV"));
        assert!(paths::MAKEMKV_UNINSTALL_64.starts_with(r"SOFTWARE\Microsoft"));
        assert_eq!(
            paths::WEBVIEW2_CLIENT_ID,
            "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
        );
        for key in [paths::WEBVIEW2_CLIENT_WOW6432, paths::WEBVIEW2_CLIENT_64] {
            assert!(key.contains(paths::WEBVIEW2_CLIENT_ID), "{key}");
        }
        assert!(paths::JAVASOFT_JRE.contains("JavaSoft"));
        assert!(paths::JAVASOFT_JRE_WOW6432.contains("WOW6432Node"));
    }
}
