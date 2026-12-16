//! 离线测试夹具：虚拟时钟 + 脚本化 makemkvcon 进程（**不 spawn 任何真实进程**）。
//!
//! 用途：在 `cargo test --lib`（无光驱/无网络/无 MakeMKV）下确定性地驱动
//! [`crate::makemkv::runner::run_command`] 与 [`crate::makemkv::rip`]：
//!
//! - [`VirtualClock`]：`Instant` 由脚本偏移推进 → 「3338 后静默 35s/120s」等时间线
//!   **不需要真的等待**；
//! - [`FakeSpawner`]/[`FakeProcess`]：按脚本在指定虚拟时刻吐出 robot 行，可配置
//!   正常退出（可选「写出产物文件」模拟 MakeMKV 落盘）或永久挂起（模拟 HK 卡死）。
//!
//! 约束：本模块只在 `#[cfg(test)]` 编译；不访问光驱、不启动外部程序、不联网。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::makemkv::command::MakemkvCommand;
use crate::makemkv::runner::{
    CancelFlag, Clock, LineDrain, MakemkvProcess, ProcessSpawner, ProcessState, ProcessWait,
    SpawnFailure,
};

/// 虚拟时钟：`now() = start + elapsed`，由脚本/读超时推进。
#[derive(Debug)]
pub struct VirtualClock {
    start: Instant,
    elapsed: Mutex<Duration>,
}

impl VirtualClock {
    /// 从 0 开始。
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            elapsed: Mutex::new(Duration::ZERO),
        }
    }

    /// 已推进的总时长。
    pub fn elapsed(&self) -> Duration {
        *lock(&self.elapsed)
    }

    /// 把时钟推进到至少 `target`（单调，不回退）。
    pub fn advance_to(&self, target: Duration) {
        let mut elapsed = lock(&self.elapsed);
        if target > *elapsed {
            *elapsed = target;
        }
    }

    /// 相对推进（叠加）。
    pub fn advance_by(&self, delta: Duration) {
        let mut elapsed = lock(&self.elapsed);
        *elapsed += delta;
    }
}

impl Default for VirtualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for VirtualClock {
    fn now(&self) -> Instant {
        self.start + self.elapsed()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 脚本结束方式。
#[derive(Debug, Clone, Default)]
pub enum FakeEnd {
    /// 正常退出（可模拟 MakeMKV 写出产物文件）；`code` 为退出码。
    Exit {
        /// 退出码。
        code: i32,
        /// 退出时「写出」的文件（相对/绝对路径；父目录自动创建，失败忽略）。
        files: Vec<PathBuf>,
    },
    /// 在虚拟时刻 `after` 之后正常退出（R70：模拟「先长静默触发停滞横幅、随后正常 EOF」
    /// 的多标题时间线；旧夹具只能立即退出）。
    ExitAfter {
        /// 相对 spawn 的虚拟偏移。
        after: Duration,
        /// 退出码。
        code: i32,
    },
    /// 永久挂起（只吐 Timeout，模拟 HK 卡死/驱动挂起，直到被 abort/kill）。
    #[default]
    Hang,
}

/// 一个 fake 进程的脚本：`(相对 spawn 的偏移, 行内容)` + 结束方式。
#[derive(Debug, Clone, Default)]
pub struct FakeScript {
    /// 定时输出的 robot 行（偏移必须单调递增；构造器会排序）。
    pub lines: Vec<(Duration, String)>,
    /// 定时「写出」的产物文件（R65：模拟 MakeMKV 已落盘、进程随后停滞不退出/被 kill）。
    pub writes: Vec<(Duration, Vec<PathBuf>)>,
    /// 结束方式。
    pub end: FakeEnd,
    /// 模拟「Windows 内核驱动 IRP 挂起、TerminateProcess 只标记不退出」：
    /// `kill()` 只计数、进程继续 Running（用于验证 runner 不会无界等待）。
    pub ignore_kill: bool,
}

impl FakeScript {
    /// 空脚本（默认挂起）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一行（`after` 是相对本进程 spawn 的虚拟偏移）。
    pub fn line(mut self, after: Duration, line: impl Into<String>) -> Self {
        self.lines.push((after, line.into()));
        self.lines.sort_by_key(|(offset, _)| *offset);
        self
    }

    /// 在虚拟时刻 `after` 「写出」产物文件（父目录自动创建）。
    ///
    /// R65：用于模拟「MakeMKV 已把 `.mkv` 完整落盘并输出保存完成消息，但进程之后停滞
    /// 不退出、被停滞 watchdog kill」的真机时间线——文件必须在进程 hang 前就存在，
    /// 而不是在 exit 时才写。
    pub fn write_at(mut self, after: Duration, files: Vec<PathBuf>) -> Self {
        self.writes.push((after, files));
        self.writes.sort_by_key(|(offset, _)| *offset);
        self
    }

    /// 正常退出。
    pub fn exit(mut self, code: i32) -> Self {
        self.end = FakeEnd::Exit {
            code,
            files: Vec::new(),
        };
        self
    }

    /// 正常退出并「写出」这些文件（模拟 MakeMKV 落盘，用于产物发现/清理测试）。
    pub fn exit_with_files(mut self, code: i32, files: Vec<PathBuf>) -> Self {
        self.end = FakeEnd::Exit { code, files };
        self
    }

    /// 在虚拟时刻 `after` 之后正常退出（R70 Major 3：先静默 ≥ 停滞阈值、随后正常 EOF）。
    pub fn exit_after(mut self, after: Duration, code: i32) -> Self {
        self.end = FakeEnd::ExitAfter { after, code };
        self
    }

    /// 永久挂起。
    pub fn hang(mut self) -> Self {
        self.end = FakeEnd::Hang;
        self
    }

    /// 模拟「kill 无法真正终止进程」（内核驱动 IRP 挂起场景）。
    pub fn ignore_kill(mut self) -> Self {
        self.ignore_kill = true;
        self
    }
}

/// 脚本化进程工厂：每次 `spawn` 消费一个脚本（按顺序）。
///
/// 脚本数量不足时返回 [`SpawnFailure`]（便于断言「计划外多跑了命令」）。
pub struct FakeSpawner {
    clock: Arc<VirtualClock>,
    scripts: Mutex<VecDeque<FakeScript>>,
    spawn_error: Option<String>,
    /// 按顺序记录每次 spawn 的命令行（诊断/断言用）。
    spawned: Mutex<Vec<MakemkvCommand>>,
    /// `kill()` 被调用的次数（断言「到点主动杀」用）。
    kill_calls: Arc<AtomicUsize>,
}

impl FakeSpawner {
    /// 用脚本队列构造。
    pub fn new(clock: Arc<VirtualClock>, scripts: Vec<FakeScript>) -> Self {
        Self {
            clock,
            scripts: Mutex::new(scripts.into()),
            spawn_error: None,
            spawned: Mutex::new(Vec::new()),
            kill_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 构造一个「spawn 总是失败」的工厂。
    pub fn failing(clock: Arc<VirtualClock>, message: impl Into<String>) -> Self {
        Self {
            clock,
            scripts: Mutex::new(VecDeque::new()),
            spawn_error: Some(message.into()),
            spawned: Mutex::new(Vec::new()),
            kill_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 已 spawn 的命令行快照。
    pub fn spawned_commands(&self) -> Vec<MakemkvCommand> {
        lock(&self.spawned).clone()
    }

    /// `kill()` 累计调用次数（所有 fake 进程）。
    pub fn kill_calls(&self) -> usize {
        self.kill_calls.load(Ordering::SeqCst)
    }
}

impl ProcessSpawner for FakeSpawner {
    fn spawn(&self, command: &MakemkvCommand) -> Result<Box<dyn MakemkvProcess>, SpawnFailure> {
        lock(&self.spawned).push(command.clone());
        if let Some(message) = &self.spawn_error {
            return Err(SpawnFailure::new(message.clone()));
        }
        let script = lock(&self.scripts)
            .pop_front()
            .ok_or_else(|| SpawnFailure::new("fake spawner 没有剩余脚本（计划外命令）"))?;
        Ok(Box::new(FakeProcess {
            script,
            index: 0,
            write_index: 0,
            base: self.clock.elapsed(),
            clock: self.clock.clone(),
            ended: false,
            killed: false,
            exit_code: None,
            kill_calls: Arc::clone(&self.kill_calls),
        }))
    }
}

/// 脚本化进程（由 [`FakeSpawner`] 创建）。
pub struct FakeProcess {
    script: FakeScript,
    index: usize,
    /// 已执行的定时写出条目下标（`FakeScript::writes`）。
    write_index: usize,
    base: Duration,
    clock: Arc<VirtualClock>,
    ended: bool,
    killed: bool,
    exit_code: Option<i32>,
    kill_calls: Arc<AtomicUsize>,
}

impl FakeProcess {
    fn finish(&mut self, code: i32, files: Vec<PathBuf>) {
        if !self.ended {
            write_fake_outputs(&files);
            self.ended = true;
            self.exit_code = Some(code);
        }
    }

    /// 执行所有已到期的「定时写出」（虚拟时钟到达偏移时写文件，模拟真实落盘）。
    fn flush_due_writes(&mut self) {
        let now = self.clock.elapsed();
        while self.write_index < self.script.writes.len() {
            let (offset, files) = self.script.writes[self.write_index].clone();
            if self.base + offset > now {
                break;
            }
            write_fake_outputs(&files);
            self.write_index += 1;
        }
    }
}

impl MakemkvProcess for FakeProcess {
    fn next_line(&mut self, timeout: Duration) -> ProcessWait {
        self.flush_due_writes();
        if self.killed {
            return ProcessWait::Eof;
        }
        if self.index < self.script.lines.len() {
            let (offset, line) = self.script.lines[self.index].clone();
            let target = self.base + offset;
            let now = self.clock.elapsed();
            if target <= now {
                self.index += 1;
                return ProcessWait::Line(line);
            }
            if target <= now + timeout {
                self.clock.advance_to(target);
                self.flush_due_writes();
                self.index += 1;
                return ProcessWait::Line(line);
            }
            self.clock.advance_to(now + timeout);
            self.flush_due_writes();
            return ProcessWait::Timeout;
        }
        match self.script.end.clone() {
            FakeEnd::Exit { code, files } => {
                self.finish(code, files);
                ProcessWait::Eof
            }
            FakeEnd::ExitAfter { after, code } => {
                let target = self.base + after;
                let now = self.clock.elapsed();
                if target <= now {
                    self.finish(code, Vec::new());
                    return ProcessWait::Eof;
                }
                if target <= now + timeout {
                    self.clock.advance_to(target);
                    self.flush_due_writes();
                    self.finish(code, Vec::new());
                    return ProcessWait::Eof;
                }
                self.clock.advance_to(now + timeout);
                self.flush_due_writes();
                ProcessWait::Timeout
            }
            FakeEnd::Hang => {
                let now = self.clock.elapsed();
                self.clock.advance_to(now + timeout);
                self.flush_due_writes();
                ProcessWait::Timeout
            }
        }
    }

    fn try_line(&mut self) -> LineDrain {
        self.flush_due_writes();
        let now = self.clock.elapsed();
        // R70 Blocking 1：终止（或被 kill）后**仍允许** drain「终止前已到期」的行——
        // 真实进程被 kill 时管道/mpsc 里可能还缓冲着 `MSG:5005` 等尾部行；旧假进程
        // 在 killed/ended 时直接 Eof，掩盖了生产 `ChildProcess::try_line` 的同款缺陷。
        // 未到期（未来）脚本行不再补投：真实进程被杀后也不会再有新输出。
        if self.index < self.script.lines.len() {
            let (offset, line) = self.script.lines[self.index].clone();
            if self.base + offset <= now {
                self.index += 1;
                return LineDrain::Line(line);
            }
        }
        if self.killed || self.ended {
            return LineDrain::Eof;
        }
        LineDrain::Empty
    }

    fn try_wait(&mut self) -> ProcessState {
        if self.ended {
            return ProcessState::Exited(self.exit_code);
        }
        ProcessState::Running
    }

    fn kill(&mut self) {
        self.kill_calls.fetch_add(1, Ordering::SeqCst);
        if self.script.ignore_kill {
            // 模拟内核 IRP 挂起：TerminateProcess 只置标记，进程仍 Running。
            return;
        }
        self.killed = true;
        self.ended = true;
    }

    fn exit_code(&mut self) -> Option<i32> {
        self.exit_code
    }
}

fn write_fake_outputs(files: &[PathBuf]) {
    for path in files {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, b"fake mkv payload");
    }
}

/// 测试用临时目录（Drop 清理；不依赖 `deps` 模块的私有 test_support）。
///
/// 与 `player.rs` 的单测临时目录同一思路：进程内唯一路径 + 失败忽略清理。
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// 创建 `<temp>/blushift-<prefix>-<pid>-<seq>`。
    pub fn new(prefix: &str) -> Self {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "blushift-{prefix}-{}-{sequence}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&path);
        Self { path }
    }

    /// 目录路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 在目录下写文件（返回绝对路径；父目录自动创建）。
    pub fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, bytes);
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 便捷 helper：构造 `H:MM:SS` 时长。
pub fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// 便捷 helper：绝对路径拼接（测试用）。
pub fn join(base: &Path, name: &str) -> PathBuf {
    base.join(name)
}

/// 常用 robot 行构造器（避免测试里手写转义）。
pub mod lines {
    /// `MSG` 行（参数自动加引号/转义）。
    pub fn msg(code: u32, flags: u32, params: &[&str], text: &str) -> String {
        let quoted_params = params
            .iter()
            .map(|param| format!("\"{}\"", param.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(",");
        let escaped_text = text.replace('\\', "\\\\").replace('"', "\\\"");
        if quoted_params.is_empty() {
            format!("MSG:{code},{flags},0,\"{escaped_text}\",\"{escaped_text}\"")
        } else {
            format!(
                "MSG:{code},{flags},{},\"{escaped_text}\",\"{escaped_text}\",{quoted_params}",
                params.len()
            )
        }
    }

    /// `PRGV` 行。
    pub fn prgv(current: u64, total: u64, max: u64) -> String {
        format!("PRGV:{current},{total},{max}")
    }

    /// `PRGC` 行。
    pub fn prgc(code: u32, id: u32, text: &str) -> String {
        format!(
            "PRGC:{code},{id},\"{}\"",
            text.replace('\\', "\\\\").replace('"', "\\\"")
        )
    }

    /// `PRGT` 行。
    pub fn prgt(code: u32, id: u32, text: &str) -> String {
        format!(
            "PRGT:{code},{id},\"{}\"",
            text.replace('\\', "\\\\").replace('"', "\\\"")
        )
    }

    /// `TINFO` 行。
    pub fn tinfo(title_id: u32, id: u32, value: &str) -> String {
        format!(
            "TINFO:{title_id},{id},0,\"{}\"",
            value.replace('\\', "\\\\").replace('"', "\\\"")
        )
    }

    /// `TCOUNT` 行（标题总数）。
    pub fn tcount(count: u32) -> String {
        format!("TCOUNT:{count}")
    }

    /// `DRV` 行（真机夹具格式：`index,visible,enabled,flags,drive name,disc name,device`）。
    pub fn drv(index: u32, name: &str, device: &str) -> String {
        format!(
            "DRV:{index},0,999,0,\"{}\",\"\",\"{}\"",
            name.replace('\\', "\\\\").replace('"', "\\\""),
            device.replace('\\', "\\\\").replace('"', "\\\"")
        )
    }

    /// `MSG:3338` HK 下载开始（真机中文文本）。
    pub fn hk_download_started() -> String {
        "MSG:3338,0,2,\"正在下载最新 HK 至 C:\\\\Users\\\\ExampleUser/.MakeMKV ...\",\"正在下载最新 %1 至 %2 ...\",\"HK\",\"C:\\\\Users\\\\ExampleUser/.MakeMKV\"".to_string()
    }

    /// `MSG:3339` HK 下载失败/被禁用（真机中文文本）。
    pub fn hk_download_failed() -> String {
        "MSG:3339,0,1,\"自动 HK 下载已禁用或者失败。\",\"自动 %1 下载已禁用或者失败。\",\"HK\""
            .to_string()
    }
}

/// 测试用取消标志（与生产 [`CancelFlag`] 同类型，这里只做便捷别名）。
pub fn cancel_flag() -> CancelFlag {
    CancelFlag::new()
}
