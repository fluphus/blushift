//! 桌面 shell 测试辅助（仅 `cfg(test)` 编译）：临时目录 + 文件夹具。
//!
//! `blushift-engine` 的测试夹具模块只在引擎 crate 自身测试编译时存在，无法被依赖方
//! 复用；桌面 crate 的 shell/dialog/archive 单测因此使用这份等价的本地实现。
//!
//! 测试约束：所有用例都使用系统临时目录（`TMPDIR` / `TEMP`），**绝不**触碰真实
//! `%LOCALAPPDATA%\Blushift`、真实注册表或光驱。

#![cfg(test)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 进程内唯一临时目录；`Drop` 时递归删除。
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// 创建 `<系统临时目录>/blushift-app-<label>-<pid>-<seq>`。
    pub(crate) fn new(label: &str) -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "blushift-app-{label}-{}-{sequence}",
            std::process::id()
        ));
        // 防御：极端情况下同名目录残留（pid 复用）时先清空再建。
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建测试临时目录失败");
        Self { path }
    }

    /// 临时目录根。
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// 在临时目录下创建文件（自动建父目录），返回文件路径。
    pub(crate) fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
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
    pub(crate) fn mkdir(&self, relative: &str) -> PathBuf {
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
