//! CD 抓轨的 Windows Job Object 兜底（R55）。
//!
//! ## 为什么需要
//!
//! 抓轨会派生外部进程：`cyanrip.exe`（读盘）与 `flac.exe`（编码）。如果宿主进程被
//! 任务管理器强杀/崩溃，仅靠子进程自己的生命周期管理无法保证回收（尤其是 cyanrip
//! 可能派生的子孙进程）。这里用匿名 Job Object（`KILL_ON_JOB_CLOSE`）兜底：Job 的
//! **最后一个句柄关闭时**内核终止 Job 内全部进程；句柄由宿主独占持有，宿主任一方式
//! 退出（正常/RunEvent::Exit/强杀）都会关闭句柄。
//!
//! ## 用法
//!
//! - 命令层在**启动一次抓轨前**调用 [`JobScope::install`] 创建并安装当前 Job；
//! - 进程 spawn 点（`cd::cyanrip` / `cd::encoder` 的生产 runner）统一调用
//!   [`spawn_in_current_job`]：克隆当前 Job 后**立即释放全局锁**，再走
//!   [`spawn_in_job`] 的零竞态创建路径（无 Job 时安全降级）；
//! - 无法提前绑定、已经 spawn 成功的子进程仍可调用 [`bind_spawned_child`] 事后加入
//!   **当前** Job（抢占失败/无 Job 时静默降级）；
//! - **R4**：新 spawn 点必须优先用 [`spawn_in_current_job`]（或持有 `ProcessJob` 时
//!   直接 [`spawn_in_job`]）——Windows x64 上以 `CREATE_SUSPENDED` +
//!   `AssignProcessToJobObject` + `NtResumeProcess` 消除「spawn 与 assign 之间派生的
//!   worker 逃出 Job」的竞态；Linux 上同时安装独立进程组 + `PR_SET_PDEATHSIG`；
//! - 抓轨结束（成功/失败/取消）时 [`JobScope`] 被 Drop：解除全局绑定并关闭句柄 →
//!   若仍有残留子孙进程，内核立即终止它们。失败/取消路径还可显式调用
//!   [`JobScope::terminate`] 主动终止 Job 内全部进程（比等 Drop 更快）。
//!
//! ## 约束
//!
//! - 只在 Windows x64 上启用（`JOBOBJECT_EXTENDED_LIMIT_INFORMATION` 布局与指针宽度
//!   相关；项目部署目标 Win10/11 x64）。其它平台/32 位构建编译成空实现，全部降级；
//! - Job 创建/绑定失败**不影响抓轨**（只少孤儿兜底），不 panic；
//! - 本模块不读盘、不运行任何外部工具；单测只创建/关闭空 Job（不 spawn 进程）。

use std::process::Child;
use std::sync::{Arc, Mutex};

/// 全局「当前抓轨 Job」槽位（同一时间最多一次抓轨，命令层已做互斥）。
///
/// 用 `Mutex<Option<Arc<ProcessJob>>>` 而不是 `OnceLock`：每次抓轨一个新 Job，
/// 抓轨结束后清空（残留的旧 Job 由 `JobScope` 的 Drop 关闭）。
static CURRENT_JOB: Mutex<Option<Arc<ProcessJob>>> = Mutex::new(None);

/// 抓轨进程 Job 的句柄所有者（`Arc` 便于全局槽位与作用域共享）。
///
/// 句柄关闭即触发 `KILL_ON_JOB_CLOSE`，因此本类型不能在进程仍需要存活时被提前 Drop。
pub struct ProcessJob {
    inner: imp::Job,
}

impl ProcessJob {
    /// 创建匿名 Job（`KILL_ON_JOB_CLOSE`）；失败返回 Win32 错误码。
    pub fn create() -> Result<Self, u32> {
        imp::Job::create().map(|inner| Self { inner })
    }

    /// 把已 spawn 的子进程加入 Job（`child` 存活期间调用一次）。
    pub fn assign(&self, child: &Child) -> Result<(), u32> {
        self.inner.assign(child)
    }

    /// 立即终止 Job 内全部进程（取消/失败清理用；幂等）。
    pub fn terminate(&self) -> Result<(), u32> {
        self.inner.terminate()
    }
}

/// 一次抓轨的 Job 作用域：创建 Job、安装为全局当前 Job、Drop 时解除并关闭。
///
/// 创建失败（权限/旧系统）时降级为 `job = None`：不安装全局绑定，所有 bind 调用是
/// 空操作；抓轨照常进行，只是没有孤儿兜底。
pub struct JobScope {
    job: Option<Arc<ProcessJob>>,
    /// 创建失败时的 Win32 错误码（成功为 `None`；写入抓轨报告 warnings）。
    create_error: Option<u32>,
    /// 本作用域安装的 Job（Drop 时只有仍是同一个才清理，避免误清新作用域）。
    installed: bool,
}

impl JobScope {
    /// 创建并安装当前抓轨 Job。
    pub fn install() -> Self {
        match ProcessJob::create() {
            Ok(job) => {
                let job = Arc::new(job);
                let mut slot = lock_current();
                *slot = Some(job.clone());
                drop(slot);
                Self {
                    job: Some(job),
                    create_error: None,
                    installed: true,
                }
            }
            Err(win32) => {
                // 降级：不打印到 GUI；抓轨命令层会把这个错误码写进报告 warnings
                //（例如权限策略禁止创建 Job 的环境）。
                eprintln!(
                    "[cd][warn] 创建抓轨 Job Object 失败（Win32 错误码 {win32}）；\
                     降级为无 Job 模式（宿主被强杀时 cyanrip/flac 可能残留孤儿，其余行为不变）"
                );
                Self {
                    job: None,
                    create_error: Some(win32),
                    installed: false,
                }
            }
        }
    }

    /// 当前 Job 是否可用（创建成功）。
    pub fn is_available(&self) -> bool {
        self.job.is_some()
    }

    /// 创建失败时的 Win32 错误码（成功为 `None`）。
    pub fn create_error(&self) -> Option<u32> {
        self.create_error
    }

    /// 立即终止 Job 内全部进程（取消/失败路径调用；成功路径不必调用，
    /// 子进程已自然退出，Drop 关闭空 Job 无副作用）。
    pub fn terminate(&self) {
        if let Some(job) = &self.job {
            let _ = job.terminate();
        }
    }

    /// 只读访问内部 Job（测试/诊断；无 Job 降级时为 `None`）。
    pub fn job(&self) -> Option<&Arc<ProcessJob>> {
        self.job.as_ref()
    }

    /// 按**作用域**显式绑定子进程（不依赖全局槽位；为 R56 多盘并发预留）。
    ///
    /// 多盘并发落地时，各任务应持有自己的 [`JobScope`] 并在 spawn 点调用本方法，
    /// 而不是共享全局 `CURRENT_JOB`。
    pub fn bind_child(&self, child: &Child) {
        if let Some(job) = &self.job {
            let _ = job.assign(child);
        }
    }
}

impl Drop for JobScope {
    fn drop(&mut self) {
        // Linux：没有内核 Job 句柄，Drop 时主动终止本作用域记录的进程组（等价于
        // Windows 的 KILL_ON_JOB_CLOSE）。子进程正常结束时 kill(-pgid) 返回 ESRCH，
        // 无副作用；失败路径/宿主崩溃仍由 PDEATHSIG + preflight 兜底。
        #[cfg(target_os = "linux")]
        if self.installed {
            if let Some(job) = &self.job {
                let _ = job.terminate();
            }
        }
        if self.installed {
            let mut slot = lock_current();
            // 只有全局槽位仍指向本作用域的 Job 才清空（正常情况下一定相同；
            // 防御命令层/测试误用导致交叉清理）。
            let should_clear = slot
                .as_ref()
                .zip(self.job.as_ref())
                .is_some_and(|(current, mine)| Arc::ptr_eq(current, mine));
            if should_clear {
                *slot = None;
            }
        }
        // self.job 在这里 Drop：若全局槽位仍持有同一 Arc，引用计数保证句柄不会提前关闭；
        // 引用计数归零时关闭句柄 → KILL_ON_JOB_CLOSE 终止任何残留子孙进程。
    }
}

/// 在（可选的）Job Object 约束下 spawn 子进程（**零竞态**；所有生产 spawn 点应优先用它）。
///
/// ## 为什么不能「spawn 后再 assign」
///
/// Windows 上 `CreateProcessW` 返回后，子进程的主线程已经开始运行，可以立即
/// `CreateProcessW` 派生 worker。旧实现先 spawn 再 `AssignProcessToJobObject`，子进程在
/// 这两步之间派生的 worker **不会**进入 Job（Job 只约束 assign 时刻之后的子孙）——取消/
/// 超时时 `TerminateJobObject` 收不到它们，`makemkvcon64.exe` 卡在内核 IRP 时其 worker
/// 会残留并继续占用光驱。
///
/// 本函数在 Windows x64 上用 `CREATE_SUSPENDED` 先冻结主线程：assign Job 成功后再
/// `NtResumeProcess` 恢复；此后子进程派生的全部子孙都继承 Job。
///
/// ## 平台行为
///
/// - **Windows x64**：有 Job 且能动态解析 `ntdll!NtResumeProcess` → 挂起创建 + assign +
///   resume；assign 失败只告警并继续 resume（绝不留挂起僵尸）；resume 失败立即
///   `kill + try_wait` 回收并返回错误；无 Job / 解析不到 `NtResumeProcess` → 加
///   `CREATE_NO_WINDOW` 普通创建，再尽力 assign。
/// - **Linux**：先 [`configure_child_process_group`]（独立进程组 + `PR_SET_PDEATHSIG`）再
///   spawn；有 Job 时登记顶层 pid（失败只告警）。
/// - **其它平台**：Windows 非 x64 加 `CREATE_NO_WINDOW`；spawn 后尽力 assign。
///
/// Job 绑定失败**不会**让 spawn 失败：Job 只是孤儿兜底，任务本身必须继续（失败只记
/// 诊断日志）。
///
/// # Errors
///
/// 返回 `command.spawn()` 的 IO 错误；Windows 上 `NtResumeProcess` 失败时先回收已挂起的
/// 子进程再返回 [`std::io::Error::other`]（绝不泄漏挂起进程）。
pub fn spawn_in_job(
    command: &mut std::process::Command,
    job: Option<&ProcessJob>,
) -> std::io::Result<Child> {
    #[cfg(all(windows, target_pointer_width = "64"))]
    {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;

        /// Win32 `CREATE_NO_WINDOW`：无控制台的 GUI 进程启动 console 程序时不弹黑窗。
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        /// Win32 `CREATE_SUSPENDED`：主线程挂起创建（assign Job 后再恢复）。
        const CREATE_SUSPENDED: u32 = 0x0000_0004;

        let resume = imp::nt_resume_process();
        if job.is_some() && resume.is_some() {
            command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
            let mut child = command.spawn()?;
            // Job 绑定失败只影响孤儿兜底：必须继续 resume，绝不能让子进程停在挂起态。
            if let Some(job) = job {
                if let Err(code) = job.assign(&child) {
                    eprintln!(
                        "[job_guard][warn] AssignProcessToJobObject 失败（Win32 错误码 {code}）"
                    );
                }
            }
            let resume = resume.expect("上方 resume.is_some() 已检查");
            // SAFETY: child 由本函数独占持有，进程句柄在调用期间有效；函数指针来自
            // ntdll 的 `NtResumeProcess` 导出（HANDLE → NTSTATUS）。
            let status = unsafe { resume(child.as_raw_handle() as *mut std::ffi::c_void) };
            if status < 0 {
                let _ = child.kill();
                let _ = child.try_wait();
                return Err(std::io::Error::other(format!(
                    "NtResumeProcess 失败（NTSTATUS 0x{:08X}）",
                    status as u32
                )));
            }
            return Ok(child);
        }

        command.creation_flags(CREATE_NO_WINDOW);
        let child = command.spawn()?;
        if let Some(job) = job {
            if let Err(code) = job.assign(&child) {
                eprintln!(
                    "[job_guard][warn] AssignProcessToJobObject 失败（Win32 错误码 {code}）"
                );
            }
        }
        return Ok(child);
    }

    #[cfg(target_os = "linux")]
    {
        // 必须在 spawn 前安装：setpgid + PDEATHSIG 都是 fork 后 exec 前的 pre_exec。
        configure_child_process_group(command);
        let child = command.spawn()?;
        if let Some(job) = job {
            if let Err(code) = job.assign(&child) {
                eprintln!(
                    "[job_guard][warn] 登记子进程到 Linux 进程组 Job 失败（错误码 {code}）"
                );
            }
        }
        return Ok(child);
    }

    #[cfg(not(any(all(windows, target_pointer_width = "64"), target_os = "linux")))]
    {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            /// Win32 `CREATE_NO_WINDOW`。
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command.spawn()?;
        if let Some(job) = job {
            if let Err(code) = job.assign(&child) {
                eprintln!(
                    "[job_guard][warn] AssignProcessToJobObject 失败（Win32 错误码 {code}）"
                );
            }
        }
        return Ok(child);
    }
}

/// 在**当前抓轨 Job**（若已安装）约束下 spawn 子进程（所有生产 spawn 点首选）。
///
/// 实现分两步，严格避免在持锁状态下做 `CreateProcessW`：
/// 1. 从全局槽位克隆活动 Job 的 `Arc`，**立即释放互斥锁**；
/// 2. 调用 [`spawn_in_job`] 完成平台相关创建——Windows x64 走
///    `CREATE_NO_WINDOW | CREATE_SUSPENDED` → `AssignProcessToJobObject` →
///    `NtResumeProcess`（零竞态），Linux 走独立进程组 + `PR_SET_PDEATHSIG`。
///
/// 没有活动 Job（降级/非抓轨路径）时行为与普通 spawn 一致：Windows 仍加
/// `CREATE_NO_WINDOW`，Linux 仍安装进程组 + 父死亡信号；Job 只是孤儿兜底，
/// 绝不会因为降级而拒绝启动外部工具。
///
/// # Errors
///
/// 返回 `command.spawn()` 的 IO 错误；Windows 上 `NtResumeProcess` 失败时先回收
/// 已挂起的子进程再返回（见 [`spawn_in_job`]）。
pub fn spawn_in_current_job(command: &mut std::process::Command) -> std::io::Result<Child> {
    // 只克隆 Arc，随后立即离开临界区：spawn / AssignProcessToJobObject 绝不在
    // 持锁状态下执行（多盘并发时不会把 spawn 点串行化）。
    let job = {
        let slot = lock_current();
        slot.as_ref().cloned()
    };
    spawn_in_job(command, job.as_deref())
}

/// 把**刚 spawn 成功**的子进程加入当前抓轨 Job（旧式事后绑定）。
///
/// 新代码请优先用 [`spawn_in_current_job`]（零竞态）；本函数只用于无法在
/// `Command` 上提前安装 Job 的既有 spawn 点。
///
/// - 没有活动 Job（降级/非抓轨路径）→ 空操作；
/// - 绑定失败（子进程已极速退出、父进程受旧式 Job 限制等）→ 静默降级（只影响兜底）。
///
/// 该函数必须尽量轻量（spawn 后立即调用，不阻塞读盘/编码）。
///
/// Linux：子进程的**独立进程组 + 父死亡信号**由 [`configure_child_process_group`] 在
/// `Command` 上安装（`pre_exec`）；本函数只登记 pid，供 `terminate()`/Drop 整组回收。
pub fn bind_spawned_child(child: &Child) {
    // Linux：spawn 点可能没有走 `configure_child_process_group`（如其他模块的
    // `Command`）；父进程在子进程 exec 前调用 `setpgid(child, child)` 仍可让它成为
    // 进程组组长。exec 后调用会返回 EACCES，忽略即可（pre_exec 路径已经设置）。
    #[cfg(target_os = "linux")]
    {
        let pid = child.id().min(i32::MAX as u32) as i32;
        if pid > 1 {
            // SAFETY: 只对刚 spawn 的子进程调用；失败（已 exec/已退出）不产生副作用。
            unsafe {
                unix_process::setpgid(pid, pid);
            }
        }
    }
    // 先克隆 Arc 并立即释放全局锁：`AssignProcessToJobObject` 是 Win32 调用，
    // 不应在持锁状态下执行（多盘并发时会把 spawn 点串行化）。
    let job = lock_current().as_ref().cloned();
    let Some(job) = job else { return };
    match job.assign(child) {
        Ok(()) => {}
        // 子进程已极速退出，或父进程已在旧式 Job 里：只影响孤儿兜底，静默降级。
        Err(ERROR_ACCESS_DENIED) => {}
        Err(code) => eprintln!(
            "[cd][warn] 把子进程加入抓轨 Job 失败（Win32 错误码 {code}）；\
             孤儿兜底降级（其余行为不变）"
        ),
    }
}

/// `ERROR_ACCESS_DENIED`（Win32 错误码 5）：`AssignProcessToJobObject` 最常见的
/// 无害失败（子进程已退出 / 父进程受旧式 Job 限制）。
const ERROR_ACCESS_DENIED: u32 = 5;

// ─────────────────────────────────────────────────────────────────────────────
// Linux：进程组 + 父死亡信号（pre_exec，异步信号安全）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
mod unix_process {
    use std::os::raw::{c_int, c_ulong};

    /// `SIGKILL`。
    pub(super) const SIGKILL: c_int = 9;
    /// `SIGTERM`。
    pub(super) const SIGTERM: c_int = 15;
    /// `PR_SET_PDEATHSIG`。
    pub(super) const PR_SET_PDEATHSIG: c_int = 1;
    /// `ESRCH`：进程/进程组不存在（幂等清理的正常分支）。
    pub(super) const ESRCH: i32 = 3;

    unsafe extern "C" {
        /// `int kill(pid_t pid, int sig)`；pid < 0 表示进程组。
        pub(super) fn kill(pid: c_int, sig: c_int) -> c_int;
        /// `int setpgid(pid_t pid, pid_t pgid)`。
        pub(super) fn setpgid(pid: c_int, pgid: c_int) -> c_int;
        /// `pid_t getppid(void)`。
        pub(super) fn getppid() -> c_int;
        /// `int prctl(int option, unsigned long arg2, ...)`。
        pub(super) fn prctl(
            option: c_int,
            arg2: c_ulong,
            arg3: c_ulong,
            arg4: c_ulong,
            arg5: c_ulong,
        ) -> c_int;
    }
}

/// 在 `Command` 上安装 Linux 子进程生命周期约束（**必须在 spawn 前调用**）。
///
/// `pre_exec` 在 fork 后、exec 前运行，只调用异步信号安全的系统调用：
/// 1. `setpgid(0, 0)`：子进程成为自己的进程组组长（pgid = pid）；cyanrip 派生的
///    flac/子孙进程继承该组，取消时 `kill(-pgid, SIGKILL)` 一次回收整组；
/// 2. `prctl(PR_SET_PDEATHSIG, SIGTERM)`：宿主进程崩溃/被强杀时内核向子进程发送
///    `SIGTERM`，避免孤儿 cyanrip/flac 继续占用光驱；
/// 3. 检查 `getppid()`：若父进程在 fork 与 prctl 之间已经退出（子进程已被 init
///    收养），PDEATHSIG 不会生效，直接返回错误让 spawn 失败而不是留下孤儿。
#[cfg(target_os = "linux")]
pub fn configure_child_process_group(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    let parent_pid = std::process::id();
    // SAFETY: pre_exec 在 fork 后的子进程上下文中执行；闭包不分配、不取锁、不调用
    // 非异步信号安全函数，只执行 setpgid/prctl/getppid 与构造 io::Error（errno 复制）。
    unsafe {
        command.pre_exec(move || {
            // SAFETY: 只传入当前子进程 pid 0；失败时 errno 由内核设置。
            if unix_process::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: PR_SET_PDEATHSIG 只影响当前子进程；参数是普通整数。
            if unix_process::prctl(
                unix_process::PR_SET_PDEATHSIG,
                unix_process::SIGTERM as _,
                0,
                0,
                0,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: getppid 无参数，只读当前进程父 pid。
            if unix_process::getppid() != parent_pid as i32 {
                return Err(std::io::Error::from_raw_os_error(unix_process::ESRCH));
            }
            Ok(())
        });
    }
}

/// 当前是否有活动抓轨 Job（诊断/测试用）。
pub fn has_active_job() -> bool {
    lock_current().is_some()
}

/// 取全局槽位锁（中毒恢复：Job 兜底不是安全边界，不因 panic 传播）。
///
/// `CURRENT_JOB` 是 `static`，因此返回值的生命周期自然为 `'static`；调用点只做
/// 短临界区（查询/换槽位），不跨 I/O 持锁。
fn lock_current() -> std::sync::MutexGuard<'static, Option<Arc<ProcessJob>>> {
    match CURRENT_JOB.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(all(windows, target_pointer_width = "64"))]
mod imp {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    /// Win32 `HANDLE`（不透明内核表值；整数表示便于 `Send + Sync`）。
    type Handle = isize;

    /// `ERROR_INVALID_HANDLE`（Win32 错误码 6）。
    pub(super) const ERROR_INVALID_HANDLE: u32 = 6;

    /// `JOBOBJECTINFOCLASS::JobObjectExtendedLimitInformation`。
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    /// 关闭 Job 最后一个句柄时终止 Job 内全部进程。
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    /// `JOBOBJECT_BASIC_LIMIT_INFORMATION`（x64 布局）。
    #[repr(C)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    /// `IO_COUNTERS`（x64 布局：6 × u64）。
    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`（`SetInformationJobObject` 入参）。
    #[repr(C)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    // 布局编译期校验：x64 上 Win32 结构为 144 字节、8 字节对齐；关键字段偏移
    // 逐项锁定（与 `mpv/process.rs` 的 Job Object 实现同一套 x64 ABI 结论）。
    const _: () = assert!(std::mem::size_of::<ExtendedLimitInformation>() == 144);
    const _: () = assert!(std::mem::align_of::<ExtendedLimitInformation>() == 8);
    const _: () = assert!(std::mem::offset_of!(BasicLimitInformation, limit_flags) == 16);
    const _: () = assert!(std::mem::offset_of!(ExtendedLimitInformation, io_info) == 64);
    const _: () =
        assert!(std::mem::offset_of!(ExtendedLimitInformation, process_memory_limit) == 112);

    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// 创建匿名 Job（`lpName = NULL`，默认安全属性 → 句柄不可继承）；失败返回 `NULL`。
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        /// 设置 Job 限制；成功返回非 0。
        fn SetInformationJobObject(
            job: *mut c_void,
            information_class: i32,
            information: *const c_void,
            information_length: u32,
        ) -> i32;
        /// 把进程加入 Job；需要进程句柄的 `PROCESS_SET_QUOTA | PROCESS_TERMINATE` 权限。
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        /// 终止 Job 内全部进程。
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        /// 关闭句柄；关闭 Job 的最后一个句柄会触发 `KILL_ON_JOB_CLOSE`。
        fn CloseHandle(object: *mut c_void) -> i32;
        /// 取当前线程最近一次 Win32 错误码。
        fn GetLastError() -> u32;
        /// 取已加载模块句柄（`ntdll.dll` 在任何用户进程中都已加载）。
        fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
        /// 取模块导出函数地址（未找到返回 `NULL`）。
        fn GetProcAddress(module: *mut c_void, procedure_name: *const u8) -> *mut c_void;
    }

    /// `ntdll!NtResumeProcess` 的函数签名（NTAPI；`NTSTATUS >= 0` 为成功）。
    pub(super) type NtResumeProcessFn = unsafe extern "system" fn(process: *mut c_void) -> i32;

    /// 动态解析 `ntdll.dll!NtResumeProcess`（**不**额外链接 ntdll；结果缓存一次）。
    ///
    /// `NtResumeProcess` 恢复被 `CREATE_SUSPENDED` 冻结的进程全部线程；对 `0` 个暂停线程
    /// 调用是无害的。解析失败（极旧系统/受限环境）时返回 `None`，调用方回退到「不挂起」
    /// 创建路径——绝不能留下永远挂起的子进程。
    pub(super) fn nt_resume_process() -> Option<NtResumeProcessFn> {
        static RESOLVED: std::sync::OnceLock<Option<NtResumeProcessFn>> =
            std::sync::OnceLock::new();
        *RESOLVED.get_or_init(|| {
            // 模块名/导出名都必须是 NUL 结尾的窄字符（UTF-16 / ASCII）。
            let module_name: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
            const PROCEDURE: &[u8] = b"NtResumeProcess\0";
            // SAFETY: 只查询已加载模块；两个名称缓冲都以 NUL 结尾且在调用期间存活。
            let module = unsafe { GetModuleHandleW(module_name.as_ptr()) };
            if module.is_null() {
                return None;
            }
            // SAFETY: 同上；PROCEDURE 是 NUL 结尾的导出名。
            let address = unsafe { GetProcAddress(module, PROCEDURE.as_ptr()) };
            if address.is_null() {
                return None;
            }
            // SAFETY: 地址来自 ntdll 的 `NtResumeProcess` 导出；x64 上 NTAPI 签名为
            // `NTSTATUS NtResumeProcess(HANDLE)`（NTSTATUS = i32，HANDLE = *mut c_void）。
            Some(unsafe { std::mem::transmute::<*mut c_void, NtResumeProcessFn>(address) })
        })
    }

    /// 匿名 Job Object 句柄所有者（`Drop` 关闭；重复关闭幂等）。
    pub(super) struct Job {
        handle: Handle,
    }

    impl Job {
        /// 创建匿名 Job 并设置 `KILL_ON_JOB_CLOSE`；任一步失败返回 Win32 错误码。
        pub(super) fn create() -> Result<Self, u32> {
            // SAFETY: 参数均为空（匿名 Job、默认安全属性、非继承）；不访问 Rust 栈数据。
            let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if raw.is_null() {
                // SAFETY: 紧跟在失败的 CreateJobObjectW 之后，取本次调用的错误码。
                return Err(unsafe { GetLastError() });
            }
            let job = Self {
                handle: raw as Handle,
            };
            // SAFETY: POD 全零位模式合法；zeroed() 同时清零对齐填充，不把未初始化
            // 栈字节跨 FFI 传给内核。
            let mut information: ExtendedLimitInformation = unsafe { std::mem::zeroed() };
            information.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let length = std::mem::size_of::<ExtendedLimitInformation>() as u32;
            // SAFETY: information 布局经编译期校验、指针在调用期间有效；句柄独占持有。
            let ok = unsafe {
                SetInformationJobObject(
                    job.handle as *mut c_void,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    std::ptr::from_ref(&information).cast(),
                    length,
                )
            };
            if ok == 0 {
                // SAFETY: 紧跟在失败调用之后；job 在返回前 Drop 关闭句柄。
                return Err(unsafe { GetLastError() });
            }
            Ok(job)
        }

        /// 把 `child` 加入 Job；成功后 child 及其后续子进程都受 Job 约束。
        pub(super) fn assign(&self, child: &Child) -> Result<(), u32> {
            if self.handle == 0 {
                return Err(ERROR_INVALID_HANDLE);
            }
            let process = child.as_raw_handle();
            // SAFETY: job 句柄由 Arc<Job> 共享只读持有、Drop 才关闭（上一行排除 0）；
            // Job 内核对象可安全地被多线程并发操作，`AssignProcessToJobObject` 只读
            // 使用该句柄。process 是 std 持有的 CreateProcessW 进程句柄，调用期间 child 存活。
            let ok = unsafe { AssignProcessToJobObject(self.handle as *mut c_void, process) };
            if ok == 0 {
                // SAFETY: 紧跟在失败调用之后。
                Err(unsafe { GetLastError() })
            } else {
                Ok(())
            }
        }

        /// 终止 Job 内全部进程（幂等；空 Job 返回成功）。
        pub(super) fn terminate(&self) -> Result<(), u32> {
            if self.handle == 0 {
                return Err(ERROR_INVALID_HANDLE);
            }
            // SAFETY: 句柄由 Arc<Job> 共享只读持有（Drop 独占关闭）；TerminateJobObject
            // 只读使用句柄，可被多线程安全调用；退出码 1 表示清理。
            let ok = unsafe { TerminateJobObject(self.handle as *mut c_void, 1) };
            if ok == 0 {
                // SAFETY: 紧跟在失败调用之后。
                Err(unsafe { GetLastError() })
            } else {
                Ok(())
            }
        }

        /// 关闭句柄（幂等）；`Drop` 自动调用。
        fn close(&mut self) {
            let handle = std::mem::replace(&mut self.handle, 0);
            if handle == 0 {
                return;
            }
            // SAFETY: 句柄来自成功的 CreateJobObjectW，归本类型独占所有；取出后已置 0。
            unsafe {
                CloseHandle(handle as *mut c_void);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            self.close();
        }
    }
}

/// Linux：无内核 Job 对象，用**进程组 + /proc 子孙扫描 + SIGKILL** 实现等价回收。
#[cfg(target_os = "linux")]
mod imp {
    use std::process::Child;
    use std::sync::Mutex;

    use super::unix_process;

    /// 每个 `JobScope` 记录的顶层子进程 `(pid, starttime_ticks)`。
    ///
    /// 记录启动时间用于防御 PID 复用：Drop/terminate 时若 `/proc/<pid>/stat` 的
    /// starttime 已变化，说明原进程已退出且 PID 被复用，**绝不**误杀无关进程。
    pub(super) struct Job {
        pids: Mutex<Vec<(u32, u64)>>,
    }

    impl Job {
        /// Linux 没有内核对象创建步骤：总是可用（空集合）。
        pub(super) fn create() -> Result<Self, u32> {
            Ok(Self {
                pids: Mutex::new(Vec::new()),
            })
        }

        /// 登记刚 spawn 的子进程（其进程组由 `pre_exec` 设为 `pid`）。
        pub(super) fn assign(&self, child: &Child) -> Result<(), u32> {
            let pid = child.id();
            if pid <= 1 {
                return Err(u32::MAX);
            }
            // 读不到 starttime（子进程已极速退出）：不登记，避免 Drop 误杀复用 PID。
            let Some(starttime) = process_starttime(pid) else {
                return Ok(());
            };
            let mut pids = self
                .pids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // 有界登记：一次抓轨只会有 cyanrip + flac 等少量顶层子进程。
            if pids.len() < 128 && !pids.iter().any(|(tracked, _)| *tracked == pid) {
                pids.push((pid, starttime));
            }
            Ok(())
        }

        /// 立即终止所有登记的进程组及其子孙（幂等；已退出返回 `ESRCH` 视为成功）。
        pub(super) fn terminate(&self) -> Result<(), u32> {
            let pids: Vec<(u32, u64)> = self
                .pids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            for (pid, recorded_starttime) in pids {
                // PID 复用防御：
                // 1. 组长仍存活且 starttime 一致 → 整组 + /proc 子孙一并清理；
                // 2. 组长已退出（process_starttime == None）但进程组仍有孤儿子孙存活：
                //    Linux 内核在进程组非空期间持有 struct pid 引用，不会把该 pgid 复用到
                //    新进程组；只清理 pgrp == pid 且 starttime >= recorded_starttime 的成员。
                match process_starttime(pid) {
                    Some(current) if current == recorded_starttime => {
                        terminate_tree(pid);
                    }
                    None => {
                        terminate_orphaned_group_members(pid, recorded_starttime);
                    }
                    Some(_) => {}
                }
            }
            Ok(())
        }
    }

    /// 读取进程启动时间（clock ticks since boot）；进程已退出返回 `None`。
    fn process_starttime(pid: u32) -> Option<u64> {
        if pid <= 1 {
            return None;
        }
        let content = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        blushift_core::linux_sys::parse_proc_pid_stat(&content).map(|stat| stat.starttime_ticks)
    }

    /// 终止一个进程组：先 `kill(-pgid)`，再逐个 SIGKILL `/proc` 子孙（防御未 setpgid 的
    /// 子进程或 heredoc 包装器），最后 `kill(pid)` 兜底。
    fn terminate_tree(root: u32) {
        if root <= 1 {
            return;
        }
        let root_pid = root as i32;
        // SAFETY: root_pid > 1；负 pid 表示“进程组 root”。ESRCH 表示已退出（幂等成功）。
        unsafe {
            unix_process::kill(-root_pid, unix_process::SIGKILL);
        }
        let descendants = descendants_of(root);
        for pid in descendants.iter().rev() {
            // SAFETY: pid 来自 /proc 且 > 1；SIGKILL 不可捕获。
            unsafe {
                unix_process::kill(*pid as i32, unix_process::SIGKILL);
            }
        }
        // SAFETY: 同上；进程组已覆盖时这里返回 ESRCH，无害。
        unsafe {
            unix_process::kill(root_pid, unix_process::SIGKILL);
        }
    }

    /// 组长已退出时清理同进程组内仍存活的孤儿子孙。
    ///
    /// Linux 在进程组仍非空时持有该 pgid 对应的 `struct pid` 引用，绝不会将其复用到
    /// 新进程组；叠加 `starttime_ticks >= recorded_starttime` 可进一步排除历史残留。
    fn terminate_orphaned_group_members(pgid: u32, recorded_starttime: u64) {
        if pgid <= 1 || pgid > i32::MAX as u32 {
            return;
        }
        let target_pgrp = pgid as i32;
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return;
        };
        let mut members: Vec<u32> = Vec::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if pid <= 1 || pid == pgid {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            let Some(stat) = blushift_core::linux_sys::parse_proc_pid_stat(&content) else {
                continue;
            };
            if stat.pgrp == target_pgrp && stat.starttime_ticks >= recorded_starttime {
                members.push(stat.pid);
                if members.len() >= 256 {
                    break;
                }
            }
        }
        for member in members {
            for descendant in descendants_of(member).into_iter().rev() {
                // SAFETY: pid 来自 /proc 且 > 1；SIGKILL 不可捕获。
                unsafe {
                    unix_process::kill(descendant as i32, unix_process::SIGKILL);
                }
            }
            // SAFETY: member 经 pgrp + starttime 双校验且 > 1。
            unsafe {
                unix_process::kill(member as i32, unix_process::SIGKILL);
            }
        }
    }

    /// 从 `/proc/<pid>/stat` 构造 ppid 表并返回 `root` 的所有子孙（有界 BFS）。
    fn descendants_of(root: u32) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut parent_pairs: Vec<(u32, u32)> = Vec::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if pid <= 1 {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            let Some(stat) = blushift_core::linux_sys::parse_proc_pid_stat(&content) else {
                continue;
            };
            parent_pairs.push((stat.pid, stat.ppid));
        }

        let mut found: Vec<u32> = Vec::new();
        let mut frontier = vec![root];
        while let Some(parent) = frontier.pop() {
            for (pid, ppid) in &parent_pairs {
                if *ppid == parent && !found.contains(pid) && found.len() < 256 {
                    found.push(*pid);
                    frontier.push(*pid);
                }
            }
        }
        found
    }
}

/// 非 Windows/Linux 构建：Job Object 空实现（始终降级）。
#[cfg(not(any(all(windows, target_pointer_width = "64"), target_os = "linux")))]
mod imp {
    use std::process::Child;

    /// 空 Job（不会创建任何内核对象）。
    pub(super) struct Job;

    impl Job {
        /// 始终返回「不可用」错误码（降级路径）。
        pub(super) fn create() -> Result<Self, u32> {
            Err(u32::MAX)
        }

        /// 空实现。
        pub(super) fn assign(&self, _child: &Child) -> Result<(), u32> {
            Err(u32::MAX)
        }

        /// 空实现。
        pub(super) fn terminate(&self) -> Result<(), u32> {
            Err(u32::MAX)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试串行化：全局 CURRENT_JOB 槽位是进程级状态，并行测试可能互相覆盖
    /// （Rust 测试默认多线程）。用独立 Mutex 把「依赖全局槽位」的用例串起来。
    fn global_slot_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        match LOCK.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    #[test]
    fn no_active_job_by_default_and_bind_is_a_noop() {
        let _guard = global_slot_lock();
        assert!(!has_active_job());
        // 没有活动 Job 时 bind 不能在无 Child 的情况下做任何事：这里只验证
        // 全局状态查询是安全的（真正的 spawn 点由 fake runner 单测覆盖，不 spawn 进程）。
    }

    #[test]
    fn job_scope_installs_and_clears_the_global_slot() {
        let _guard = global_slot_lock();
        let scope = JobScope::install();
        let available = scope.is_available();
        assert_eq!(has_active_job(), available);
        drop(scope);
        assert!(!has_active_job(), "JobScope Drop 必须解除全局绑定");
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn job_object_can_be_created_terminated_and_dropped_repeatedly() {
        let _guard = global_slot_lock();
        for _ in 0..2 {
            let job = ProcessJob::create().expect("普通用户权限即可创建匿名 Job");
            // 空 Job 终止是幂等成功（不会影响本测试进程，本进程不在该 Job 中）。
            job.terminate().expect("终止空 Job 应成功");
        }
        // Drop 后句柄关闭；再次创建不应受上次影响。
        let scope = JobScope::install();
        assert!(scope.is_available(), "Windows x64 上应能创建抓轨 Job");
        scope.terminate();
        assert!(scope.job().is_some());
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn spawn_in_job_resumes_suspended_child_via_nt_resume_process() {
        // R4：有 Job 时应走 CREATE_SUSPENDED + assign + NtResumeProcess；子进程必须能正常
        // 运行并返回退出码（若 resume 失败/遗漏，这里会挂到 deadline 后失败）。
        let job = ProcessJob::create().expect("普通用户权限即可创建匿名 Job");
        let mut command = std::process::Command::new("cmd.exe");
        command
            .args(["/C", "exit", "0"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = spawn_in_job(&mut command, Some(&job))
            .expect("CREATE_SUSPENDED + NtResumeProcess 必须能正常启动子进程");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            match child.try_wait().expect("try_wait") {
                Some(status) => break status,
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                None => {
                    let _ = child.kill();
                    panic!("NtResumeProcess 后 10s 内子进程未退出（可能仍处于挂起态）");
                }
            }
        };
        assert_eq!(status.code(), Some(0), "cmd.exe /C exit 0 必须返回退出码 0");
        job.terminate().expect("终止空 Job 应成功");
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn spawn_in_current_job_uses_installed_job() {
        // P2-7：生产 spawn 点统一走本 helper；有活动 Job 时必须走零竞态路径
        // （CREATE_SUSPENDED + assign + NtResumeProcess），子进程能正常运行退出。
        let _guard = global_slot_lock();
        let scope = JobScope::install();
        assert!(scope.is_available(), "Windows x64 上应能安装抓轨 Job");
        let mut command = std::process::Command::new("cmd.exe");
        command
            .args(["/C", "exit", "0"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = spawn_in_current_job(&mut command)
            .expect("有活动 Job 时 spawn_in_current_job 必须能正常启动子进程");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            match child.try_wait().expect("try_wait") {
                Some(status) => break status,
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                None => {
                    let _ = child.kill();
                    panic!("spawn_in_current_job 后 10s 内子进程未退出（可能仍处于挂起态）");
                }
            }
        };
        assert_eq!(status.code(), Some(0), "cmd.exe /C exit 0 必须返回退出码 0");
        scope.terminate();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_in_job_linux_sets_process_group_and_reaps_on_terminate() {
        // R4：Linux spawn 点必须安装独立进程组（pre_exec setpgid）；Job.terminate 用
        // kill(-pgid) 回收整组，随后 try_wait 能确认退出。
        let job = ProcessJob::create().expect("Linux 进程组 Job 始终可用");
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "sleep 30"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = spawn_in_job(&mut command, Some(&job)).expect("spawn /bin/sh -c sleep 30");
        let pid = child.id();
        let stat_text =
            std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("读取 /proc/<pid>/stat");
        let stat =
            blushift_core::linux_sys::parse_proc_pid_stat(&stat_text).expect("解析 /proc stat");
        assert_eq!(
            stat.pgrp, pid as i32,
            "子进程必须成为独立进程组组长（pgid == pid）"
        );

        job.terminate().expect("终止进程组应成功");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match child.try_wait().expect("try_wait") {
                Some(_) => break,
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                None => {
                    let _ = child.kill();
                    panic!("job.terminate() 后 5s 内未回收子进程");
                }
            }
        }
    }

    #[cfg(not(any(all(windows, target_pointer_width = "64"), target_os = "linux")))]
    #[test]
    fn non_windows_or_32bit_build_degrades_without_creating_a_job() {
        let _guard = global_slot_lock();
        let scope = JobScope::install();
        assert!(!scope.is_available());
        assert!(!has_active_job());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_job_scope_is_available_and_terminates_empty_group_safely() {
        // 不 spawn 任何进程：只验证 Linux 进程组回收设施本身可用/幂等。
        let _guard = global_slot_lock();
        let scope = JobScope::install();
        assert!(scope.is_available(), "Linux 进程组兜底应始终可用");
        assert!(has_active_job());
        scope.terminate();
        drop(scope);
        assert!(!has_active_job());
    }
}
