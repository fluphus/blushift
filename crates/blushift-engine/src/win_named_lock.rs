//! Windows 命名互斥（跨进程锁）—— R120 P0「单实例 + 每盘跨进程互斥」的底层原语。
//!
//! ## 用途
//! 1. **应用单实例**（[`APP_SINGLE_INSTANCE_LOCK`]）：命名对象存在 ⇒ 已有实例在运行；
//! 2. **每盘跨进程互斥**（[`drive_lock_name`]，名称只含盘符，不泄漏任何路径）：
//!    `Local\Blushift.Drive.<letter>` 对象存在 ⇒ 有其它进程/实例正在操作该物理光驱。
//!
//! ## 语义：命名对象「存在性」锁
//! 用 `CreateMutexW(null, FALSE, name)` 创建命名互斥，**不获取所有权**（不调用
//! `WaitForSingleObject`），只把「命名对象已存在」（`ERROR_ALREADY_EXISTS = 183`）当作
//! 「已被占用」。持锁 = 持有该对象句柄；释放 = `CloseHandle` 关闭句柄。
//!
//! 这样做的关键收益：**进程退出、panic 走 abort、被任务管理器强杀时，内核会自动关闭该进程
//! 的全部句柄 → 命名对象销毁 → 锁自动释放**，不会留下需要人工清理的永久锁（这也是审计
//! R119 §7-P0-3 要求「进程退出/崩溃时内核自动释放」的落地方式）。
//!
//! 限制（已在产品层说明）：
//! - 只能互斥**同样使用本命名约定**的进程（本应用的其它实例、本应用的残留进程、复用了同一
//!   实现的 helper）；对第三方工具（MakeMKV GUI、AnyDVD 等）不可见——第三方争用仍由
//!   `drive_lease` 的进程内租约 + 上层「不按名字杀外部进程」约束处理；
//! - `Local\` 前缀 = 当前登录会话命名空间（同一用户会话内互斥；不同 RDP 会话各自独立，
//!   符合「一个交互用户一个 Blushift」的产品语义）。
//!
//! ## 平台
//! - **Windows**：命名互斥对象（`CreateMutexW`），存在性即锁；
//! - **Linux / Unix**：`$XDG_RUNTIME_DIR/blushift/locks/`（回退
//!   `$TMPDIR/blushift-locks-<uid>`，目录 `0700`）下的真实文件锁：`flock(fd,
//!   LOCK_EX | LOCK_NB)`。文件句柄保存在 [`NamedLock`] 内，`Drop` 关闭句柄即释放；
//!   进程被 `SIGKILL`/崩溃时内核关闭全部 fd，`flock` 随之自动释放，不会留下永久锁。
//!   同一进程内另有一张已持有名称集合，保证「同进程重复获取」在所有文件系统上都确定性失败
//!   （部分 FUSE/NFS 的 `flock` 语义并不可靠）。
//! - 其它平台：编译期 no-op（不提供跨进程互斥；仅用于非 Windows/Unix 目标的交叉编译）。
//!
//! ## 测试
//! 单测覆盖：命名格式（只含盘符/固定前缀）、同进程互斥、Drop 后可重新获取、**子进程持有 →
//! 本进程获取失败 → 子进程退出/被杀后自动释放**（见 [`test_support`]；用测试二进制自身作为
//! 子进程 helper，不依赖外部程序、不访问光驱）。Linux 上额外验证锁文件/目录权限与名称净化。

use std::fmt;
use std::io;

/// 应用单实例命名互斥（固定名称；审计 R119 §7-P0-4 推荐命名）。
pub(crate) const APP_SINGLE_INSTANCE_LOCK: &str = r"Local\Blushift.SingleInstance";

/// 每盘跨进程互斥的命名前缀（后缀只追加盘符字母）。
pub(crate) const DRIVE_LOCK_PREFIX: &str = r"Local\Blushift.Drive.";

/// Win32 `ERROR_ALREADY_EXISTS`：`CreateMutexW` 以「同名对象已存在」成功返回。
#[cfg(any(windows, test))]
const ERROR_ALREADY_EXISTS: i32 = 183;
/// Win32 `ERROR_ACCESS_DENIED`：创建/打开被 DACL 拒绝（同名对象可能已存在，也可能不存在）。
#[cfg(any(windows, test))]
const ERROR_ACCESS_DENIED: i32 = 5;
/// Win32 `ERROR_FILE_NOT_FOUND`：`OpenMutexW` 在命名对象**不存在**时返回。
///
/// Object Manager 在 ACL 检查之前解析名字：名字不存在直接返回 2，不会走到 DACL 检查。
#[cfg(any(windows, test))]
const ERROR_FILE_NOT_FOUND: i32 = 2;
/// Win32 `SYNCHRONIZE`：`OpenMutexW` 只做存在性探测所需的最小访问权限。
#[cfg(windows)]
const SYNCHRONIZE: u32 = 0x0010_0000;
/// `Local\` 命名空间前缀（当前登录会话；同一用户会话内的命名对象）。
#[cfg(any(windows, test))]
const LOCAL_NAMESPACE_PREFIX: &str = r"Local\";

/// `CreateMutexW` 返回 `NULL` 后的处置方向。
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CreateMutexDisposition {
    /// `ERROR_ALREADY_EXISTS`：对象确定已存在（同一完整性级别），无需探测。
    AlreadyExists,
    /// `Local\` + `ERROR_ACCESS_DENIED`：创建被拒，但**不能**直接判定对象已存在
    /// （受限令牌/沙箱 DACL 也可能拒绝新建），必须用 `OpenMutexW` 复核存在性。
    ProbeExisting,
    /// 其它错误：无法证明对象存在，保持创建失败。
    Failed,
}

/// 纯函数：`CreateMutexW` 的错误码应如何处置。
///
/// - `ERROR_ALREADY_EXISTS`（183）：对象已存在且可打开 → 直接判定「已被占用」；
/// - `ERROR_ACCESS_DENIED`（5）且名称属于 `Local\` 会话命名空间：**只触发 `OpenMutexW`
///   存在性探测**。拒绝本身有歧义——已存在的高完整性持有者会拒绝，但受限令牌/沙箱 DACL
///   也可能拒绝在当前 `Local\` 命名空间中**新建**对象；不探测就永久拒绝启动，探测后
///   仍不存在则必须把真实创建错误返回给调用方；
/// - 其它错误（非法名称 `ERROR_INVALID_PARAMETER = 87` / `ERROR_INVALID_NAME = 123` 等）
///   以及 `Global\` 下的拒绝：无法证明对象存在，保持失败，让调用方记录真实原因。
#[cfg(any(windows, test))]
fn classify_create_mutex_error(name: &str, raw_os_error: Option<i32>) -> CreateMutexDisposition {
    match raw_os_error {
        Some(ERROR_ALREADY_EXISTS) => CreateMutexDisposition::AlreadyExists,
        Some(ERROR_ACCESS_DENIED) if name.starts_with(LOCAL_NAMESPACE_PREFIX) => {
            CreateMutexDisposition::ProbeExisting
        }
        _ => CreateMutexDisposition::Failed,
    }
}

/// 纯函数：`OpenMutexW` 探测结果是否证明命名对象存在。
///
/// Object Manager 先解析名字、后检查 DACL，因此失败码可以区分两种情况：
/// - 打开成功 → 对象存在；
/// - `ERROR_ACCESS_DENIED`（5）→ 对象存在，但 DACL 拒绝当前进程（更高完整性级别持有）；
/// - `ERROR_FILE_NOT_FOUND`（2）→ 对象不存在（**绝不**能误判为「已被占用」）；
/// - 其它错误/无错误码 → 无法证明存在，按不存在处理（失败方向保守：返回真实创建错误）。
#[cfg(any(windows, test))]
fn classify_open_mutex_probe(open_succeeded: bool, open_os_error: Option<i32>) -> bool {
    if open_succeeded {
        return true;
    }
    match open_os_error {
        Some(ERROR_ACCESS_DENIED) => true,
        Some(ERROR_FILE_NOT_FOUND) => false,
        _ => false,
    }
}

/// 盘符/槽位 → 每盘跨进程互斥名（纯函数；非法字符返回 `None`）。
///
/// - Windows：只含大写盘符字母（`F` → `Local\Blushift.Drive.F`）；
/// - Linux：Windows 兼容字母保持大写；Linux `srN` 槽位（`'0'..='9'`、`'a'..='z'`）按原样
///   追加（`'0'` → `Local\Blushift.Drive.0`、`'a'` → `Local\Blushift.Drive.a`）。
///
/// 名称只含固定前缀 + 单个盘符/槽位字符，不含路径/盘符之外的信息。
pub(crate) fn drive_lock_name(drive: char) -> Option<String> {
    #[cfg(windows)]
    {
        let upper = drive.to_ascii_uppercase();
        if !upper.is_ascii_alphabetic() {
            return None;
        }
        Some(format!("{DRIVE_LOCK_PREFIX}{upper}"))
    }
    #[cfg(not(windows))]
    {
        // 大写字母保留 Windows 兼容语义；数字/小写字母是 Linux srN 槽位（大小写敏感，
        // `'a'` = sr10，不能折叠成 `'A'`）。
        match drive {
            'A'..='Z' | '0'..='9' | 'a'..='z' => Some(format!("{DRIVE_LOCK_PREFIX}{drive}")),
            _ => None,
        }
    }
}

/// 已获得的命名互斥（RAII）。`Drop` 时关闭句柄/文件 → 锁释放 → 其它进程可再获取。
pub(crate) struct NamedLock {
    /// Win32 `HANDLE`（0 = 无句柄）。
    ///
    /// 存为整数而不是裸指针：`usize` 天然 `Send + Sync`（`CloseHandle` 允许在任意线程调用，
    /// 句柄所有权只随本结构移动），因此 [`NamedLock`] 可以放进 `Mutex`/`Arc` 跨线程持有，
    /// 不需要 `unsafe impl Send`。
    #[cfg(windows)]
    handle: usize,
    /// Unix：持有打开的文件描述符。`flock` 锁属于「打开的文件描述」，只要本 `File` 存活，
    /// 锁就存在；Drop 关闭 fd（或进程崩溃/被 SIGKILL 时内核关闭全部 fd）自动释放。
    #[cfg(unix)]
    file: Option<std::fs::File>,
    /// Unix：已持有的净化文件名（用于释放进程内已持有集合）。
    #[cfg(unix)]
    name: String,
}

impl fmt::Debug for NamedLock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("NamedLock");
        #[cfg(windows)]
        debug.field("handle", &self.handle);
        #[cfg(unix)]
        {
            debug.field("name", &self.name);
            debug.field("acquired", &self.file.is_some());
        }
        debug.finish()
    }
}

impl NamedLock {
    /// 尝试创建并持有命名互斥 `name`。
    ///
    /// - `Ok(Some(lock))`：获取成功 → 本进程持有；
    /// - `Ok(None)`：已被其它进程（或本进程另一持有者）占用；
    /// - `Err`：系统调用失败（名称非法/权限等；调用方可降级为仅进程内互斥并记录警告）。
    ///
    /// `name` 为平台命名（Windows `Local\Blushift.Drive.F`；Unix 同名会被净化为
    /// `Blushift.Drive.F.lock` 并落在私有运行时目录）。
    pub(crate) fn try_acquire(name: &str) -> io::Result<Option<Self>> {
        imp::acquire(name)
    }
}

impl Drop for NamedLock {
    fn drop(&mut self) {
        imp::release(self);
    }
}

#[cfg(windows)]
mod imp {
    use core::ffi::c_void;
    use std::io;

    use super::{
        CreateMutexDisposition, ERROR_ALREADY_EXISTS, SYNCHRONIZE, classify_create_mutex_error,
        classify_open_mutex_probe,
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(
            attributes: *mut c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> *mut c_void;
        /// 按名字打开已存在的命名互斥（不创建）；对象不存在 → `ERROR_FILE_NOT_FOUND`。
        fn OpenMutexW(desired_access: u32, inherit_handle: i32, name: *const u16) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn SetLastError(error: u32);
    }

    /// `OpenMutexW` 原始探测：返回 `(是否成功打开, 失败时的 last error)`。
    ///
    /// 独立出来便于 Windows 单测直接断言「不存在的对象返回 `ERROR_FILE_NOT_FOUND`」，
    /// 而不是只看到最终布尔值。
    pub(super) fn open_mutex_for_probe(wide_name: &[u16]) -> (bool, Option<i32>) {
        // 先清零 last error：OpenMutexW 成功时不会写 last error，沿用旧值会误判失败原因。
        // SAFETY: SetLastError 只写当前线程的 last error，无指针参数。
        unsafe {
            SetLastError(0);
        }
        // SAFETY: wide_name 以 NUL 结尾且在本调用期间存活；SYNCHRONIZE 是最小存在性探测
        // 权限；返回句柄仅用于证明对象存在，立即由本函数关闭。
        let handle = unsafe { OpenMutexW(SYNCHRONIZE, 0, wide_name.as_ptr()) };
        if !handle.is_null() {
            // SAFETY: 本函数独占该句柄；CloseHandle 不保留指针。
            unsafe {
                CloseHandle(handle);
            }
            return (true, None);
        }
        (false, io::Error::last_os_error().raw_os_error())
    }

    /// 复核 `CreateMutexW` 返回 `ERROR_ACCESS_DENIED` 的 `Local\` 名称是否真的已存在。
    ///
    /// 返回 `true` 当且仅当 Object Manager 能解析到该对象（打开成功或 DACL 拒绝）。
    pub(super) fn probe_existing_mutex_after_access_denied(wide_name: &[u16]) -> bool {
        let (opened, error) = open_mutex_for_probe(wide_name);
        classify_open_mutex_probe(opened, error)
    }

    /// 创建命名互斥；`Ok(None)` = 同名对象已存在（被其它进程持有）。
    pub(super) fn create(name: &str) -> io::Result<Option<usize>> {
        let wide_name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // 先清零 last error：CreateMutexW 在「新建成功」时可能不写 last error，若沿用旧值
        // （其它 Win32 调用残留的 ERROR_ALREADY_EXISTS）会误判「已被占用」（与 UAC helper 的
        // 单实例实现同一修正，见 scsi/helper_process.rs）。
        // SAFETY: SetLastError 只写当前线程的 last error，无指针参数。
        unsafe {
            SetLastError(0);
        }
        // SAFETY: wide_name 以 NUL 结尾且在本调用期间存活；initial_owner=FALSE → 只创建对象、
        // 不获取所有权（存在性即锁，见模块文档）。返回句柄由 NamedLock 独占并在 Drop 关闭。
        let handle = unsafe { CreateMutexW(core::ptr::null_mut(), 0, wide_name.as_ptr()) };
        let create_error = io::Error::last_os_error();
        if handle.is_null() {
            // 跨完整性级别的关键边界：管理员实例持有 `Local\Blushift.SingleInstance` 时，
            // 普通（中完整性）实例的 CreateMutexW 返回 NULL + ERROR_ACCESS_DENIED（5），
            // 而不是 ERROR_ALREADY_EXISTS。此时**不能假设对象已存在**：受限令牌/沙箱 DACL
            // 也可能拒绝新建。改用 OpenMutexW 复核：对象确实存在 → 「已被占用」；返回
            // ERROR_FILE_NOT_FOUND 等 → 保留真实创建错误（否则单实例守卫会把「锁不可用」
            // 误判为「已有实例」，永久拒绝启动）。
            match classify_create_mutex_error(name, create_error.raw_os_error()) {
                CreateMutexDisposition::AlreadyExists => return Ok(None),
                CreateMutexDisposition::ProbeExisting => {
                    if probe_existing_mutex_after_access_denied(&wide_name) {
                        return Ok(None);
                    }
                    return Err(create_error);
                }
                CreateMutexDisposition::Failed => return Err(create_error),
            }
        }
        if create_error.raw_os_error() == Some(ERROR_ALREADY_EXISTS) {
            // SAFETY: 本分支独占该句柄，立即关闭；对象本身仍由其它持有者的句柄存活。
            unsafe {
                CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(handle as usize))
    }

    /// 关闭句柄（幂等由调用方保证：`NamedLock::drop` 只调用一次；0 = no-op）。
    pub(super) fn close(handle: usize) {
        if handle == 0 {
            return;
        }
        // SAFETY: handle 由 create 返回且由 NamedLock 独占；CloseHandle 不保留指针。
        unsafe {
            CloseHandle(handle as *mut c_void);
        }
    }

    /// [`NamedLock::try_acquire`] 的 Windows 实现。
    pub(super) fn acquire(name: &str) -> io::Result<Option<super::NamedLock>> {
        Ok(create(name)?.map(|handle| super::NamedLock { handle }))
    }

    /// [`Drop`] 实现：关闭唯一句柄（取出后置 0，重复调用安全）。
    pub(super) fn release(lock: &mut super::NamedLock) {
        let handle = std::mem::replace(&mut lock.handle, 0);
        close(handle);
    }
}

#[cfg(unix)]
mod imp {
    use std::collections::HashSet;
    use std::fs::{self, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard, OnceLock};

    use super::NamedLock;

    unsafe extern "C" {
        /// Advisory whole-file lock（Linux/BSD/macOS 均为 libc 符号）。
        fn flock(fd: i32, operation: i32) -> i32;
        /// 有效用户 id（锁目录回退名的隔离依据）。
        fn geteuid() -> u32;
    }

    /// `LOCK_EX`（`linux/fcntl.h` / `sys/file.h`）。
    const LOCK_EX: i32 = 2;
    /// `LOCK_NB`：非阻塞；锁被占用时返回 `EWOULDBLOCK`/`EAGAIN`。
    const LOCK_NB: i32 = 4;
    /// `EINVAL`（Linux 通用）：非法锁名（缺命名空间/字符不安全/过长）。
    const EINVAL: i32 = 22;
    /// 锁文件名最大长度（远小于多数文件系统 `NAME_MAX = 255`；超长直接拒绝而非截断，
    /// 避免两个不同锁名因截断而串锁）。
    const MAX_LOCK_FILE_NAME: usize = 200;
    /// 私有锁目录/文件权限（仅当前用户可读写/进入）。
    const PRIVATE_DIR_MODE: u32 = 0o700;
    const PRIVATE_FILE_MODE: u32 = 0o600;

    /// 进程内已持有的净化文件名集合。
    ///
    /// `flock` 在 Linux 上对同一进程的不同 `open()` 也会互斥，但部分网络/FUSE 文件系统
    /// 不保证；该集合让「同进程双获取必须失败」与文件系统语义无关。
    fn held() -> &'static Mutex<HashSet<String>> {
        static HELD: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
        HELD.get_or_init(|| Mutex::new(HashSet::new()))
    }

    fn lock_held() -> MutexGuard<'static, HashSet<String>> {
        held()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 非法锁名 → `EINVAL`（保留原始错误码；调用方通常降级为仅进程内互斥）。
    fn invalid_name(_message: &str) -> io::Error {
        io::Error::from_raw_os_error(EINVAL)
    }

    /// 净化 Win32 风格命名对象名 → 安全文件名。
    ///
    /// - 支持 `Local\...` / `Global\...` 命名空间；其它含 `\` 的名称视为非法（避免路径注入）；
    /// - 只保留 ASCII 字母/数字/`.`/`-`/`_`，其余字符拒绝；
    /// - 去掉首尾 `.`，拒绝空名/`..`/过长名；追加 `.lock`。
    ///
    /// 例：`Local\Blushift.SingleInstance` → `Blushift.SingleInstance.lock`。
    pub(super) fn sanitize_lock_name(name: &str) -> io::Result<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(invalid_name("锁名不能为空"));
        }
        let (prefix, rest) = if let Some(rest) = trimmed.strip_prefix("Local\\") {
            ("", rest)
        } else if let Some(rest) = trimmed.strip_prefix("Global\\") {
            ("global-", rest)
        } else if trimmed.contains('\\') {
            return Err(invalid_name(
                "锁名含反斜杠但不是 Local\\ / Global\\ 命名空间前缀",
            ));
        } else {
            ("", trimmed)
        };
        if rest.is_empty() {
            return Err(invalid_name("锁名在命名空间前缀后为空"));
        }

        let mut sanitized = String::with_capacity(prefix.len() + rest.len() + 5);
        sanitized.push_str(prefix);
        for ch in rest.chars() {
            match ch {
                'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' => sanitized.push(ch),
                // 命名空间内残留 `\`：映射为 `.`（如 `Local\A\B` → `A.B.lock`）。
                '\\' => sanitized.push('.'),
                _ => {
                    return Err(invalid_name(
                        "锁名只允许 ASCII 字母/数字/`.`/`-`/`_`（及 Local\\/Global\\ 前缀）",
                    ));
                }
            }
        }
        let sanitized = sanitized.trim_matches('.');
        if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
            return Err(invalid_name("锁名净化后为空或为相对路径占位符"));
        }
        if sanitized.len() + ".lock".len() > MAX_LOCK_FILE_NAME {
            return Err(invalid_name("锁名过长"));
        }
        Ok(format!("{sanitized}.lock"))
    }

    /// 私有锁目录：
    /// `$XDG_RUNTIME_DIR/blushift/locks`（仅绝对路径）；否则
    /// `$TMPDIR/blushift-locks-<uid>`（XDG 规范要求相对路径必须忽略）。
    pub(super) fn lock_dir() -> PathBuf {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        match runtime {
            Some(runtime) => runtime.join("blushift").join("locks"),
            None => {
                // SAFETY: geteuid 无参数、无副作用，返回当前进程有效 uid。
                let uid = unsafe { geteuid() };
                std::env::temp_dir().join(format!("blushift-locks-{uid}"))
            }
        }
    }

    /// 创建（或收紧）`0700` 私有目录。目录已存在但权限更宽时强制收紧；失败即报错
    /// （不把锁文件写进可被其它用户列出的目录）。
    fn ensure_private_dir(dir: &Path) -> io::Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(PRIVATE_DIR_MODE)
            .create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE))
    }

    /// 锁文件完整路径（仅 Linux 权限单测使用）。
    #[cfg(test)]
    pub(super) fn lock_path(name: &str) -> io::Result<PathBuf> {
        Ok(lock_dir().join(sanitize_lock_name(name)?))
    }

    /// [`NamedLock::try_acquire`] 的 Unix 实现。
    ///
    /// 持有进程内集合锁贯穿「检查 → open → flock → 插入集合」：两次并发获取不会同时成功，
    /// 也不存在「先检查后插入」的窗口。
    pub(super) fn acquire(name: &str) -> io::Result<Option<NamedLock>> {
        let file_name = sanitize_lock_name(name)?;
        let mut held = lock_held();
        if held.contains(&file_name) {
            return Ok(None);
        }

        let dir = lock_dir();
        ensure_private_dir(&dir)?;
        let path = dir.join(&file_name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&path)?;
        // 旧版本/手工创建的文件可能权限更宽：打开后强制 0600（失败即失败，不降级）。
        file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;

        // SAFETY: file 是本函数独占的已打开文件；fd 在调用期间有效；LOCK_NB 保证不阻塞。
        let locked = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if locked != 0 {
            let error = io::Error::last_os_error();
            // `EWOULDBLOCK` 与 `EAGAIN` 都映射为 WouldBlock（不同 Unix 取值不同）。
            if error.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(error);
        }

        held.insert(file_name.clone());
        Ok(Some(NamedLock {
            file: Some(file),
            name: file_name,
        }))
    }

    /// [`Drop`] 实现：先关闭 fd 释放 `flock`，再从进程内集合移除。
    ///
    /// 顺序有意如此：移除集合与关闭 fd 之间若被并发获取，集合仍会拒绝（失败方向保守）。
    pub(super) fn release(lock: &mut NamedLock) {
        let name = std::mem::take(&mut lock.name);
        // 显式 drop 文件（关闭 fd → 内核释放 flock）。
        drop(lock.file.take());
        if !name.is_empty() {
            lock_held().remove(&name);
        }
    }
}

/// 非 Windows/Unix：无跨进程锁原语可用（仅保证 cross-compile；不用于产品构建）。
#[cfg(all(not(windows), not(unix)))]
mod imp {
    use std::io;

    pub(super) fn acquire(_name: &str) -> io::Result<Option<super::NamedLock>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前平台没有可用的跨进程命名锁实现",
        ))
    }

    pub(super) fn release(_lock: &mut super::NamedLock) {}
}

/// 跨进程命名锁的单测支撑：把测试二进制自身作为「持锁子进程」helper（不依赖外部程序）。
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    /// 子进程 helper：要持有的命名互斥名。
    pub(crate) const CHILD_ENV_LOCK_NAME: &str = "BLUSHIFT_TEST_HOLD_NAMED_LOCK";
    /// 子进程 helper：拿到锁后写出的 ready 文件（父进程据此确认「锁已被子进程持有」）。
    pub(crate) const CHILD_ENV_READY_FILE: &str = "BLUSHIFT_TEST_HOLD_NAMED_LOCK_READY";

    /// 子进程 helper 的测试名（`cargo test` 过滤器；含模块路径，不含 crate 名）。
    const CHILD_TEST_FILTER: &str = "win_named_lock::tests::child_holds_named_lock_for_parent";

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// 生成唯一 token（测试命名隔离：不污染生产名、并行测试互不干扰）。
    pub(crate) fn unique_token() -> String {
        format!(
            "{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// 生成唯一命名锁名（`prefix` 自带命名空间前缀）。
    pub(crate) fn unique_lock_name(prefix: &str) -> String {
        format!("{prefix}{}", unique_token())
    }

    /// 在独立线程运行 `f`，超过 `timeout` 未返回即 panic（**测试 watchdog**：把「死锁/挂起」
    /// 变成明确的测试失败，而不是让 cargo test 永久卡住）。
    ///
    /// 注意：超时后测试线程被丢弃（进程退出即回收），失败信息带秒数与场景名。
    pub(crate) fn run_with_watchdog<T, F>(scenario: &str, timeout: Duration, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle = std::thread::Builder::new()
            .name(format!("watchdog-{scenario}"))
            .spawn(move || {
                let _ = sender.send(f());
            })
            .expect("spawn watchdog task");
        match receiver.recv_timeout(timeout) {
            Ok(value) => {
                let _ = handle.join();
                value
            }
            Err(_) => panic!(
                "[watchdog] 边界「{scenario}」在 {}s 内未返回（疑似死锁/无限等待）",
                timeout.as_secs()
            ),
        }
    }

    /// 在**子进程**里持有命名锁 `name` 的 helper 进程。
    ///
    /// `Drop` 会释放（关闭 stdin → 子进程退出）并等待退出，失败则 kill，确保测试不残留进程。
    pub(crate) struct HolderProcess {
        child: Child,
        ready: PathBuf,
        released: bool,
    }

    impl HolderProcess {
        /// 启动子进程 helper 并等到它真正持有命名锁（ready 文件出现）。
        ///
        /// # Panic
        /// 子进程 20s 内未就绪（测试环境异常/二进制不可执行）时 panic，避免静默跳过测试。
        pub(crate) fn spawn(name: &str) -> Self {
            let exe = std::env::current_exe().expect("current test exe");
            let ready = std::env::temp_dir().join(format!(
                "blushift-named-lock-{}-{}.ready",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&ready);
            let child = Command::new(exe)
                // 只跑 helper 这一个测试；`--nocapture` 不需要（ready 用文件同步），但保留以
                // 便于失败时看到子进程输出。
                .arg(CHILD_TEST_FILTER)
                .arg("--nocapture")
                .env(CHILD_ENV_LOCK_NAME, name)
                .env(CHILD_ENV_READY_FILE, &ready)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn named-lock holder child");
            let holder = Self {
                child,
                ready,
                released: false,
            };
            holder.wait_until_ready();
            holder
        }

        fn wait_until_ready(&self) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !self.ready.exists() {
                assert!(
                    Instant::now() < deadline,
                    "持锁子进程 20s 内未就绪（helper 测试未运行或命名互斥创建失败）"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// 释放子进程（关闭 stdin → helper 读到 EOF 退出）并等待进程退出；超时则强杀。
        pub(crate) fn release_and_wait(&mut self) {
            if self.released {
                return;
            }
            self.released = true;
            // 丢掉 stdin 写端：子进程 helper 的 `read_line` 返回 0 → 测试函数返回 → 进程退出。
            drop(self.child.stdin.take());
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        break;
                    }
                }
            }
        }

        /// **强杀**子进程（不打招呼、不关闭 stdin）：模拟首实例崩溃/被任务管理器结束，
        /// 用于验证「命名对象句柄随进程终止由内核关闭 → 锁自动释放」。
        pub(crate) fn kill_abrupt(&mut self) {
            if self.released {
                return;
            }
            self.released = true;
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Drop for HolderProcess {
        fn drop(&mut self) {
            self.release_and_wait();
            let _ = std::fs::remove_file(&self.ready);
        }
    }
}

#[cfg(all(test, any(windows, target_os = "linux")))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn drive_lock_names_contain_only_the_drive_slot() {
        assert_eq!(
            drive_lock_name('F').as_deref(),
            Some(r"Local\Blushift.Drive.F")
        );
        #[cfg(windows)]
        assert_eq!(
            drive_lock_name('g').as_deref(),
            Some(r"Local\Blushift.Drive.G"),
            "盘符统一大写"
        );
        #[cfg(not(windows))]
        {
            // Linux：小写字母是 srN 槽位（`g` = sr16），不得折叠成 Windows 盘符 `G`。
            assert_eq!(
                drive_lock_name('g').as_deref(),
                Some(r"Local\Blushift.Drive.g")
            );
            assert_eq!(
                drive_lock_name('0').as_deref(),
                Some(r"Local\Blushift.Drive.0")
            );
            assert_eq!(drive_lock_name('?'), None);
        }
        #[cfg(windows)]
        assert_eq!(drive_lock_name('1'), None);
        assert_eq!(drive_lock_name('中'), None);
        // 名称里只允许固定前缀 + 单个盘符/槽位字符：不得出现路径/冒号/反斜杠后缀。
        let name = drive_lock_name('Z').expect("合法盘符/槽位");
        assert_eq!(name, format!("{DRIVE_LOCK_PREFIX}Z"));
        assert!(!name.contains(':'));
        assert_eq!(
            name.matches('\\').count(),
            1,
            "仅命名空间前缀自带一个反斜杠：{name}"
        );
    }

    #[test]
    fn app_single_instance_name_matches_contract() {
        assert_eq!(
            APP_SINGLE_INSTANCE_LOCK,
            r"Local\Blushift.SingleInstance"
        );
        assert!(APP_SINGLE_INSTANCE_LOCK.starts_with("Local\\"));
    }

    #[test]
    fn create_mutex_error_classification_probes_only_local_access_denied() {
        // 管理员实例持有 Local\ 单实例互斥时，普通实例的
        // CreateMutexW(NULL, FALSE, "Local\\Blushift.SingleInstance") 返回
        // ERROR_ACCESS_DENIED（5）：**只触发 OpenMutexW 探测**，不能直接判为「已有实例」，
        // 否则受限令牌/沙箱 DACL 拒绝新建时会被误判为单实例冲突。
        assert_eq!(
            classify_create_mutex_error(APP_SINGLE_INSTANCE_LOCK, Some(5)),
            CreateMutexDisposition::ProbeExisting
        );
        assert_eq!(
            classify_create_mutex_error(r"Local\Blushift.Drive.F", Some(5)),
            CreateMutexDisposition::ProbeExisting
        );
        // ERROR_ALREADY_EXISTS（183）：对象已存在（同一完整性级别）→ 直接判定占用。
        assert_eq!(
            classify_create_mutex_error(APP_SINGLE_INSTANCE_LOCK, Some(183)),
            CreateMutexDisposition::AlreadyExists
        );
        // Global\ 下的 ACCESS_DENIED 无法区分「已存在」与「权限/名称非法」→ 保持失败。
        assert_eq!(
            classify_create_mutex_error(r"Global\Blushift.SingleInstance", Some(5)),
            CreateMutexDisposition::Failed
        );
        // 非法名称（ERROR_INVALID_PARAMETER = 87）等真实错误不得被掩盖。
        assert_eq!(
            classify_create_mutex_error(APP_SINGLE_INSTANCE_LOCK, Some(87)),
            CreateMutexDisposition::Failed
        );
        assert_eq!(
            classify_create_mutex_error(APP_SINGLE_INSTANCE_LOCK, None),
            CreateMutexDisposition::Failed
        );
    }

    #[test]
    fn open_mutex_probe_classification_requires_proof_of_existence() {
        // 打开成功 → 对象存在。
        assert!(classify_open_mutex_probe(true, None));
        // 即使成功路径残留旧错误码，句柄非空仍然证明存在。
        assert!(classify_open_mutex_probe(true, Some(ERROR_ACCESS_DENIED)));
        // 打开被 DACL 拒绝 → Object Manager 先解析到对象，证明存在（跨完整性级别持有）。
        assert!(classify_open_mutex_probe(false, Some(ERROR_ACCESS_DENIED)));
        // 对象不存在 → 必须返回 false（绝不把「不存在」误判为「已被占用」）。
        assert!(!classify_open_mutex_probe(
            false,
            Some(ERROR_FILE_NOT_FOUND)
        ));
        // 其它错误/无错误码 → 无法证明存在，按不存在处理（保留真实创建错误）。
        assert!(!classify_open_mutex_probe(false, Some(87)));
        assert!(!classify_open_mutex_probe(false, None));
    }

    /// Windows 实测：`OpenMutexW` 对**本进程持有的活互斥**返回成功；对唯一的不存在名称
    /// 返回 `ERROR_FILE_NOT_FOUND`，探测函数返回 `false`。
    #[cfg(windows)]
    #[test]
    fn open_mutex_probe_distinguishes_live_mutex_from_nonexistent() {
        let live_name = test_support::unique_lock_name(r"Local\Blushift.Test.OpenProbe.");
        let lock = NamedLock::try_acquire(&live_name)
            .expect("创建活互斥不应报错")
            .expect("首次创建应成功");
        let wide_live: Vec<u16> = live_name.encode_utf16().chain(std::iter::once(0)).collect();
        assert!(
            imp::probe_existing_mutex_after_access_denied(&wide_live),
            "活互斥必须被 OpenMutexW 确认为存在"
        );
        drop(lock);

        let missing_name = test_support::unique_lock_name(r"Local\Blushift.Test.OpenProbeMissing.");
        let wide_missing: Vec<u16> = missing_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let (opened, error) = imp::open_mutex_for_probe(&wide_missing);
        assert!(!opened, "不存在的命名互斥不能被打开");
        assert_eq!(
            error,
            Some(ERROR_FILE_NOT_FOUND),
            "不存在对象必须返回 ERROR_FILE_NOT_FOUND（Object Manager 先解析名字）"
        );
        assert!(
            !imp::probe_existing_mutex_after_access_denied(&wide_missing),
            "不存在对象不得被误判为已被占用"
        );
    }

    #[test]
    fn named_lock_is_exclusive_within_process_and_released_on_drop() {
        let name = test_support::unique_lock_name(r"Local\BlushiftTest.NamedLock.InProc.");
        let first = NamedLock::try_acquire(&name)
            .expect("创建命名互斥不应报错")
            .expect("首次创建应成功");
        let second = NamedLock::try_acquire(&name).expect("第二次调用不应报错");
        assert!(second.is_none(), "同进程第二次获取必须失败（对象已存在）");
        drop(first);
        // Drop 关闭最后一个句柄 → 命名对象销毁 → 可重新创建。
        let third = NamedLock::try_acquire(&name)
            .expect("重新获取不应报错")
            .expect("Drop 后应可重新获取");
        drop(third);
    }

    #[test]
    fn cross_process_lock_is_released_when_holder_process_exits() {
        let name = test_support::unique_lock_name(r"Local\BlushiftTest.NamedLock.CrossProc.");
        {
            let _holder = test_support::HolderProcess::spawn(&name);
            // 子进程持有期间：本进程必须拿不到（None），且不报错。
            let contended = NamedLock::try_acquire(&name).expect("获取不应报错");
            assert!(
                contended.is_none(),
                "子进程持有命名互斥时，本进程获取必须失败"
            );
        } // HolderProcess::drop → 子进程 EOF 退出 → 句柄关闭 → 命名对象销毁
        // 子进程退出后内核自动释放 → 本进程可获取（不残留永久锁）。
        let acquired = NamedLock::try_acquire(&name)
            .expect("子进程退出后获取不应报错")
            .expect("子进程退出后应可获取");
        drop(acquired);
    }

    /// 子进程 helper 入口：仅当父进程设置了环境变量时执行；正常 `cargo test` 全量运行时是
    /// no-op（保证同一个测试在父/子两种角色下都安全）。
    #[test]
    fn child_holds_named_lock_for_parent() {
        let Ok(name) = std::env::var(test_support::CHILD_ENV_LOCK_NAME) else {
            return;
        };
        let ready = std::env::var_os(test_support::CHILD_ENV_READY_FILE)
            .map(std::path::PathBuf::from)
            .expect("父进程必须传 ready 文件路径");
        let lock = NamedLock::try_acquire(&name)
            .expect("子进程创建命名互斥不应报错")
            .expect("子进程首次创建应成功（父进程已确保无人持有）");
        std::fs::write(&ready, b"ready").expect("写 ready 文件");
        // 父进程保持 stdin 打开；收到 EOF（父进程 drop stdin）后返回，进程退出释放锁。
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        drop(lock);
    }

    // ── R121 边界：单实例/命名锁并发与异常路径（均带 watchdog，防测试自身挂死）──

    #[test]
    fn simultaneous_attempts_have_exactly_one_winner_without_deadlock() {
        use std::sync::{Arc, Barrier};
        let name = test_support::unique_lock_name(r"Local\BlushiftTest.NamedLock.Race.");
        let attempts = 8usize;
        let results = test_support::run_with_watchdog(
            "命名锁同时获取（8 线程）",
            Duration::from_secs(60),
            move || {
                let name = Arc::new(name);
                let barrier = Arc::new(Barrier::new(attempts));
                let release_barrier = Arc::new(Barrier::new(attempts));
                let mut handles = Vec::new();
                for _ in 0..attempts {
                    let name = Arc::clone(&name);
                    let barrier = Arc::clone(&barrier);
                    let release_barrier = Arc::clone(&release_barrier);
                    handles.push(std::thread::spawn(move || {
                        barrier.wait();
                        // 成功者的 guard 必须存活到所有尝试都结束（否则获取+立即释放会让后续
                        // 线程顺序再成功，测不出并发互斥）。
                        let lock = NamedLock::try_acquire(&name).expect("同时获取不应报错");
                        let won = lock.is_some();
                        release_barrier.wait();
                        drop(lock);
                        won
                    }));
                }
                handles
                    .into_iter()
                    .map(|handle| handle.join().expect("thread"))
                    .collect::<Vec<bool>>()
            },
        );
        assert_eq!(
            results.iter().filter(|won| **won).count(),
            1,
            "同时获取必须恰好一个成功（存在性锁）：{results:?}"
        );
    }

    #[test]
    fn holder_abrupt_kill_releases_named_lock() {
        let name = test_support::unique_lock_name(r"Local\BlushiftTest.NamedLock.Kill.");
        {
            let mut holder = test_support::HolderProcess::spawn(&name);
            // 子进程持有期间：本进程拿不到。
            assert!(
                NamedLock::try_acquire(&name)
                    .expect("获取不应报错")
                    .is_none(),
                "子进程持有期间必须获取失败"
            );
            // 模拟「首实例被强杀/崩溃」：不走优雅退出，直接 TerminateProcess。
            holder.kill_abrupt();
        }
        // 进程终止 → 内核关闭句柄 → 命名对象销毁 → 下一进程可获取（无永久残留锁）。
        let acquired = test_support::run_with_watchdog(
            "强杀持有者后重新获取命名锁",
            Duration::from_secs(60),
            move || {
                NamedLock::try_acquire(&name)
                    .expect("强杀后重新获取不应报错")
                    .expect("强杀后命名锁应由内核自动释放")
            },
        );
        drop(acquired);
    }

    #[test]
    fn invalid_mutex_name_returns_error_without_hanging() {
        // 非法命名对象名（Linux：含反斜杠但不是 Local\/Global\ 前缀）→ 创建失败；
        // 关键边界：必须**快速返回 Err**（调用方可降级），不得挂起/panic。
        let error = test_support::run_with_watchdog(
            "非法命名锁名返回错误",
            Duration::from_secs(60),
            || NamedLock::try_acquire(r"BlushiftTest\Bad\Name").expect_err("非法名称应失败"),
        );
        assert_ne!(error.raw_os_error(), None, "应携带系统错误码：{error}");
    }

    /// Linux：锁文件名必须净化掉 Win32 命名空间/分隔符，且目录 `0700`、文件 `0600`。
    #[cfg(target_os = "linux")]
    #[test]
    fn unix_lock_file_is_sanitized_and_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let name = test_support::unique_lock_name(r"Local\BlushiftTest.NamedLock.Perms.");
        let path = imp::lock_path(&name).expect("合法锁名应能计算路径");
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("锁文件名");
        assert!(
            file_name.starts_with("BlushiftTest.NamedLock.Perms."),
            "{file_name}"
        );
        assert!(file_name.ends_with(".lock"), "{file_name}");
        assert!(!file_name.contains('\\'), "{file_name}");

        let lock = NamedLock::try_acquire(&name)
            .expect("获取 Unix 文件锁不应报错")
            .expect("首次获取应成功");
        let file_mode = std::fs::metadata(&path)
            .expect("锁文件应存在")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "锁文件必须仅当前用户可读写");
        let dir_mode = std::fs::metadata(path.parent().expect("锁目录"))
            .expect("锁目录应存在")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "锁目录必须仅当前用户可进入");
        drop(lock);
    }
}
