//! 测试辅助（仅 `cfg(test)` 编译）：临时目录 + 文件夹具。
//!
//! 测试约束（见任务书）：不得触碰真实光驱、真实用户 deps/注册表。所有探测测试都必须：
//! - 使用 [`TempDir`] 作为 `ProbeEnv` 根；
//! - 注册表用 [`crate::deps::registry::MockRegistry`]；
//! - `allow_version_probe = false`（不执行 mpv/java 等外部程序）。

#![cfg(test)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

// PE `Machine` 常量直接复用 [`crate::deps::pe`] 的公开常量，避免两处重复定义后互相遮蔽
// （审查 Nit）。夹具模块只负责临时目录与最小 PE 字节生成。
pub use crate::deps::pe::{MACHINE_X64, MACHINE_X86};

/// 生成最小可解析 PE 头（DOS header + `PE\0\0` + COFF `Machine`）。
///
/// 仅用于架构探测单测：只包含 PE 解析需要的字节，**不是可执行映像**（不会被加载/运行）；
/// 这样 JRE 的 x64/x86 判定可以在完全离线的临时目录里验证。
pub fn fake_pe(machine: u16) -> Vec<u8> {
    let mut bytes = vec![0u8; 0x80];
    bytes[0] = b'M';
    bytes[1] = b'Z';
    bytes[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
    bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
    bytes[0x44..0x46].copy_from_slice(&machine.to_le_bytes());
    bytes
}

/// 进程内唯一临时目录；`Drop` 时递归删除。
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// 创建 `<系统临时目录>/blushift-r11-<label>-<pid>-<seq>`。
    pub fn new(label: &str) -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "blushift-r11-{label}-{}-{sequence}",
            std::process::id()
        ));
        // 防御：极端情况下同名目录残留（pid 复用）时先清空再建。
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建测试临时目录失败");
        Self { path }
    }

    /// 临时目录根。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 在临时目录下创建文件（自动建父目录），返回文件路径。
    pub fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self
            .path
            .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("创建夹具父目录失败");
        }
        std::fs::write(&path, bytes).expect("写入夹具文件失败");
        path
    }

    /// 创建目录（相对路径），返回目录路径。
    pub fn mkdir(&self, relative: &str) -> PathBuf {
        let path = self
            .path
            .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
        std::fs::create_dir_all(&path).expect("创建夹具目录失败");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
