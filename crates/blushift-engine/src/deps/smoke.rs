//! 兼容性冒烟检查（R68：latest 实验频道安装前/后）。
//!
//! 目标：在**不访问光驱、不播放媒体**的前提下，用最小代价确认「这份上游新资产在当前
//! Blushift + 当前锁定依赖组合下大概率可用」；任一**硬性**失败都会终止安装并保留旧版本。
//!
//! 检查项（`run_smoke_checks`）：
//! 1. `required-files`：固定清单的必需文件齐全（如 mpv.exe + 两个 BD-J jar、
//!    `jre8/bin/java.exe` + `bin/server/jvm.dll`、`flac.exe/metaflac.exe/libFLAC.dll`）；
//! 2. `pe-x64`：必需 `.exe`/`.dll` 必须是 x64 PE（32 位/损坏 → 硬失败）；其它附带二进制
//!    非 x64 只记警告（不误杀包内可选的诊断小程序）；
//! 3. `version-command`：运行一次 `--version`（Java 用 `-version`）并解析版本，必须与上游
//!    release 声明一致；解析失败/超时/版本不符 → 硬失败；
//! 4. `jar-version-match`（mpv）：`libbluray-j2se-<v>.jar` 与 `libbluray-awt-j2se-<v>.jar`
//!    版本必须一致；若 `--version` 输出能解析出 libbluray 版本则再比对（mpv 当前版本输出
//!    不含 libbluray 版本时跳过该子检查并标注；jar 缺失只警告——无 BD-J 菜单仍可播放）；
//! 5. `libflac-dll`（flac）：`libFLAC.dll` 必须存在（`flac.exe` 动态依赖它）。
//!
//! 运行外部程序的安全边界：
//! - 唯一执行形态是 `<asset.exe> --version` / `java.exe -version`（无配置文件、无媒体、无光驱），
//!   超时 10s 强制 kill；输出上限 64 KiB；
//! - 单测通过 [`CommandRunner`] 注入 [`MockCommandRunner`]，**绝不**执行真实 mpv/flac/cyanrip/java；
//! - 生产实现 [`SystemCommandRunner`] 仅在本模块用于「刚下载并已通过 PE x64 + 官方 digest
//!   （若有）校验的资产」——这是 latest 频道唯一执行上游二进制的点，风险已在 UI 确认文案说明。

use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::deps::archive;
use crate::deps::manifest::ComponentSpec;
use crate::deps::pe;
use crate::deps::version::{self, Version};

/// 运行版本命令的超时（上游二进制损坏时不能挂死安装流程）。
pub const SMOKE_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// 版本命令输出上限（stdout/stderr 各 64 KiB；超出截断，不阻塞管道）。
pub const SMOKE_MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// 附带二进制扫描上限（防止异常大的包拖慢冒烟）。
pub const SMOKE_MAX_BINARY_SCAN: usize = 512;
/// 进程退出后读取管道的最小兜底时间（防「恰好卡在超时边界」导致误报读取失败）。
const SMOKE_DRAIN_GRACE: Duration = Duration::from_millis(250);
/// 管道排空线程名（诊断用）。
const SMOKE_DRAIN_THREAD_NAME: &str = "blushift-smoke-pipe";

/// 冒烟检查严重级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SmokeSeverity {
    /// 硬性失败：拒绝启用新版本（保留旧安装）。
    Hard,
    /// 警告：允许安装，但 UI/清单标注风险。
    Warn,
}

impl SmokeSeverity {
    /// 中文标签（UI 展示）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Hard => "硬性检查",
            Self::Warn => "警告",
        }
    }
}

/// 单项冒烟检查结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmokeCheck {
    /// 稳定 id（`required-files` / `pe-x64` / `version-command` / `jar-version-match` /
    /// `libflac-dll` / `pe-x64-extras`）。
    pub id: String,
    /// 中文标题。
    pub title: String,
    /// 严重级别（`hard` / `warn`）。
    pub severity: SmokeSeverity,
    /// 是否通过。
    pub ok: bool,
    /// 中文详情（失败原因/通过证据）。
    pub detail: String,
}

impl SmokeCheck {
    /// 构造硬性检查项（R82：`deps::mpv_custom` 的自定义 mpv 冒烟复用同一 `SmokeReport`）。
    pub(crate) fn hard(id: &str, title: &str, ok: bool, detail: impl Into<String>) -> Self {
        Self {
            id: id.to_string(),
            title: title.to_string(),
            severity: SmokeSeverity::Hard,
            ok,
            detail: detail.into(),
        }
    }

    /// 构造警告项（不阻断启用）。
    pub(crate) fn warn(id: &str, title: &str, ok: bool, detail: impl Into<String>) -> Self {
        Self {
            id: id.to_string(),
            title: title.to_string(),
            severity: SmokeSeverity::Warn,
            ok,
            detail: detail.into(),
        }
    }
}

/// 一次冒烟的完整报告（可 serde 给前端展示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmokeReport {
    /// 逐项检查结果（按执行顺序）。
    pub checks: Vec<SmokeCheck>,
    /// 警告文本（严重级别 `warn` 且未通过的检查）。
    pub warnings: Vec<String>,
    /// 硬性失败文本（任何一项都意味着不能启用新版本）。
    pub hard_failures: Vec<String>,
}

impl SmokeReport {
    /// 空报告（校验通过前由调用方 push）。
    pub fn new() -> Self {
        Self {
            checks: Vec::new(),
            warnings: Vec::new(),
            hard_failures: Vec::new(),
        }
    }

    /// 是否通过（无硬性失败）。
    pub fn passed(&self) -> bool {
        self.hard_failures.is_empty()
    }

    /// 是否所有检查项都通过（含警告项）。
    pub fn all_ok(&self) -> bool {
        self.checks.iter().all(|check| check.ok)
    }

    /// 记录一项检查（自动按 `ok` 与严重级别归类到 warnings/hard_failures）。
    pub fn record(&mut self, check: SmokeCheck) {
        if !check.ok {
            let line = format!("{}：{}", check.title, check.detail);
            match check.severity {
                SmokeSeverity::Hard => self.hard_failures.push(line),
                SmokeSeverity::Warn => self.warnings.push(line),
            }
        }
        self.checks.push(check);
    }

    /// 一行的中文摘要（失败错误文案用）。
    pub fn summary(&self) -> String {
        if self.passed() {
            if self.warnings.is_empty() {
                "兼容性冒烟全部通过".to_string()
            } else {
                format!(
                    "兼容性冒烟通过（{} 项警告）：{}",
                    self.warnings.len(),
                    self.warnings.join("；")
                )
            }
        } else {
            format!("兼容性冒烟失败：{}", self.hard_failures.join("；"))
        }
    }
}

impl Default for SmokeReport {
    fn default() -> Self {
        Self::new()
    }
}

/// 一次版本命令的输出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// 退出码（被信号杀死等场景为 `None`）。
    pub status_code: Option<i32>,
    /// 标准输出（UTF-8 有损解码，最多 64 KiB）。
    pub stdout: String,
    /// 标准错误（Java `-version` 写 stderr）。
    pub stderr: String,
}

impl CommandOutput {
    /// 合并 stdout + stderr（解析版本用）。
    pub fn combined(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

/// 版本命令执行器抽象（单测注入 Mock，生产用 [`SystemCommandRunner`]）。
pub trait CommandRunner {
    /// 运行 `exe args...`，最多 `timeout`；超时强制 kill。
    fn run_version(
        &self,
        exe: &Path,
        args: &[&str],
        timeout: Duration,
    ) -> io::Result<CommandOutput>;
}

/// 生产实现：`std::process::Command` + 有界输出 + 超时强杀 + 无窗口。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run_version(
        &self,
        exe: &Path,
        args: &[&str],
        timeout: Duration,
    ) -> io::Result<CommandOutput> {
        let mut command = Command::new(exe);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // 上游二进制是控制台程序：避免弹窗/接管控制台（CREATE_NO_WINDOW）。
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn().map_err(|error| {
            io::Error::new(error.kind(), format!("无法启动 {}：{error}", exe.display()))
        })?;
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_rx = spawn_pipe_reader(stdout_pipe);
        let stderr_rx = spawn_pipe_reader(stderr_pipe);

        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let status_code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => {
                    // 等待失败：必须 kill + wait 回收句柄，且不 join 管道线程（可能永久阻塞）。
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::new(
                        error.kind(),
                        format!("等待 {} 退出失败：{error}", exe.display()),
                    ));
                }
            }
        };
        if timed_out {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "运行 {} {} 超时（{}s），已强制结束",
                    exe.display(),
                    args.join(" "),
                    timeout.as_secs()
                ),
            ));
        }
        // Major R73：进程已退出后用 `mpsc::recv_timeout` 有界排空管道（同 `mpv.rs` 模式）。
        // 若孙进程继承了 stdout/stderr 写端，`JoinHandle::join()` 会永久阻塞并锁死安装入口；
        // 这里超时返回明确错误，读线程随 Receiver drop 自行结束。
        let drain_deadline = deadline.max(Instant::now() + SMOKE_DRAIN_GRACE);
        let stdout = drain_pipe_reader(stdout_rx, drain_deadline, "stdout")?;
        let stderr = drain_pipe_reader(stderr_rx, drain_deadline, "stderr")?;
        Ok(CommandOutput {
            status_code,
            stdout,
            stderr,
        })
    }
}

/// 启动一个有界读管道线程（最多 [`SMOKE_MAX_OUTPUT_BYTES`]），通过 channel 回传结果。
///
/// 用 channel 而非 `JoinHandle`：调用方可以 `recv_timeout`，避免「孙进程继承管道写端」
/// 把一次超时变成永久阻塞（Major R73）。
fn spawn_pipe_reader(pipe: Option<impl Read + Send + 'static>) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    let Some(mut pipe) = pipe else {
        // drop sender → receiver 立即 Disconnected，调用方按空输出处理。
        return receiver;
    };
    let _ = std::thread::Builder::new()
        .name(SMOKE_DRAIN_THREAD_NAME.to_string())
        .spawn(move || {
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        if buffer.len() >= SMOKE_MAX_OUTPUT_BYTES {
                            continue;
                        }
                        let take = read.min(SMOKE_MAX_OUTPUT_BYTES - buffer.len());
                        buffer.extend_from_slice(&chunk[..take]);
                    }
                    Err(_) => break,
                }
            }
            // 接收端可能已因超时 drop：send 失败可忽略（线程随即结束）。
            let _ = sender.send(String::from_utf8_lossy(&buffer).into_owned());
        });
    receiver
}

/// 在 deadline 内等待管道读取结果；超时返回错误而不是永久阻塞。
fn drain_pipe_reader(
    receiver: Receiver<String>,
    deadline: Instant,
    label: &str,
) -> io::Result<String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match receiver.recv_timeout(remaining) {
        Ok(text) => Ok(text),
        // 读线程 panic / 无管道：退化为空输出（不影响进程回收）。
        Err(mpsc::RecvTimeoutError::Disconnected) => Ok(String::new()),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "读取子进程 {label} 超时（进程已退出但管道未关闭：可能有后台子进程继承了管道句柄，\
                 已放弃等待）"
            ),
        )),
    }
}

/// 冒烟输入（可注入目录/命令执行器/期望版本）。
pub struct SmokeInput<'a> {
    /// 固定清单组件规格（required_files / files / id）。
    pub spec: &'a ComponentSpec,
    /// 解压/落盘后的组件目录。
    pub directory: &'a Path,
    /// 上游 release 声明的版本（必须与 `--version` 输出一致）。
    pub expected_version: &'a str,
    /// 版本命令执行器（生产 [`SystemCommandRunner`]，单测 Mock）。
    pub runner: &'a dyn CommandRunner,
}

/// 本组件会执行多少项冒烟检查（进度事件 `total` 用）。
///
/// Nit R73：`latest.rs` 曾硬编码 `total: 6`，但实际项数为 4（jre8/cyanrip）或 5
/// （mpv 多 `jar-version-match`、flac 多 `libflac-dll`），进度永远到不了 100%。
/// 基础 4 项 = required-files / pe-x64 / version-command / pe-x64-extras。
pub fn expected_check_count(spec: &ComponentSpec) -> usize {
    let mut count = 4;
    if spec.id == "mpv" {
        count += 1;
    }
    if spec.id == "flac" {
        count += 1;
    }
    count
}

/// 执行全部冒烟检查；每完成一项回调一次（进度事件用）。
pub fn run_smoke_checks(
    input: &SmokeInput<'_>,
    on_check: &mut dyn FnMut(&SmokeCheck),
) -> SmokeReport {
    let mut report = SmokeReport::new();
    let mut record = |check: SmokeCheck| {
        on_check(&check);
        report.record(check);
    };

    record(check_required_files(input.spec, input.directory));
    record(check_pe_x64(input.spec, input.directory));
    let version_output = record_version_command(input, &mut record);
    if input.spec.id == "mpv" {
        record(check_jar_versions(
            input.directory,
            version_output.as_deref(),
        ));
    }
    if input.spec.id == "flac" {
        record(check_libflac(input.directory));
    }
    record(check_pe_extras(input.spec, input.directory));
    report
}

/// 1) 必需文件齐全。
fn check_required_files(spec: &ComponentSpec, directory: &Path) -> SmokeCheck {
    let missing = archive::missing_required_files(directory, &spec.required_files);
    if missing.is_empty() {
        SmokeCheck::hard(
            "required-files",
            "必需文件齐全",
            true,
            format!("{} 个必需文件全部存在", spec.required_files.len()),
        )
    } else {
        SmokeCheck::hard(
            "required-files",
            "必需文件齐全",
            false,
            format!("缺少：{}", missing.join(", ")),
        )
    }
}

/// 2) 必需 `.exe`/`.dll` 必须是 x64 PE。
fn check_pe_x64(spec: &ComponentSpec, directory: &Path) -> SmokeCheck {
    let mut failures = Vec::new();
    let mut checked = 0usize;
    for relative in &spec.required_files {
        let lower = relative.to_ascii_lowercase();
        if !(lower.ends_with(".exe") || lower.ends_with(".dll")) {
            continue;
        }
        checked += 1;
        let path = join_relative(directory, relative);
        match pe::arch_of(&path) {
            Some(arch) if arch.is_x64() => {}
            Some(arch) => failures.push(format!("{relative} 是 {}（需要 x64）", arch.label())),
            None => failures.push(format!("{relative} 不是可解析的 PE 文件")),
        }
    }
    if checked == 0 {
        return SmokeCheck::hard(
            "pe-x64",
            "PE x64 架构",
            true,
            "无需检查 PE 的组件（无 exe/dll）",
        );
    }
    if failures.is_empty() {
        SmokeCheck::hard(
            "pe-x64",
            "PE x64 架构",
            true,
            format!("{checked} 个必需二进制均为 x64 PE"),
        )
    } else {
        SmokeCheck::hard(
            "pe-x64",
            "PE x64 架构",
            false,
            format!(
                "{}：32 位/损坏二进制无法与 64 位 mpv 配合",
                failures.join("；")
            ),
        )
    }
}

/// 3) `--version` 运行 + 解析 + 与期望版本比对；返回合并输出（供 jar 检查）。
fn record_version_command(
    input: &SmokeInput<'_>,
    record: &mut dyn FnMut(SmokeCheck),
) -> Option<String> {
    let Some(exe_relative) = first_executable(input.spec) else {
        record(SmokeCheck::hard(
            "version-command",
            "运行 --version 并解析版本",
            false,
            "组件必需文件里没有可执行文件，无法做启动冒烟".to_string(),
        ));
        return None;
    };
    let exe = join_relative(input.directory, &exe_relative);
    let is_java = exe_relative.to_ascii_lowercase().ends_with("java.exe");
    let args: &[&str] = if is_java {
        &["-version"]
    } else {
        &["--version"]
    };
    let output = match input.runner.run_version(&exe, args, SMOKE_COMMAND_TIMEOUT) {
        Ok(output) => output,
        Err(error) => {
            record(SmokeCheck::hard(
                "version-command",
                "运行 --version 并解析版本",
                false,
                format!("{error}（已拒绝启用该版本）"),
            ));
            return None;
        }
    };
    let combined = output.combined();
    // Major R73：冒烟必须要求**退出码 0**——「打印版本后崩溃/被安全软件拦截」的非零退出
    // 二进制不能仅凭输出里能解析出版本就通过。
    if output.status_code != Some(0) {
        record(SmokeCheck::hard(
            "version-command",
            "运行 --version 并解析版本",
            false,
            format!(
                "进程退出码 {:?} 非 0（输出：{}）：打印版本后崩溃/被拦截的二进制不可启用",
                output.status_code,
                truncate_chars(combined.trim(), 240)
            ),
        ));
        return Some(combined);
    }
    let matched = if is_java {
        java_versions_match(&combined, input.expected_version)
    } else {
        parse_generic_version_output(&combined, &exe_relative)
            .is_some_and(|parsed| versions_match(&parsed, input.expected_version))
    };
    let parsed = if is_java {
        version::parse_java_version(&combined).map(|parsed| parsed.label)
    } else {
        parse_generic_version_output(&combined, &exe_relative)
    };
    let Some(parsed) = parsed else {
        record(SmokeCheck::hard(
            "version-command",
            "运行 --version 并解析版本",
            false,
            format!(
                "退出码 {:?} 但无法从输出解析版本：{}",
                output.status_code,
                truncate_chars(combined.trim(), 240)
            ),
        ));
        return Some(combined);
    };
    if !matched {
        record(SmokeCheck::hard(
            "version-command",
            "运行 --version 并解析版本",
            false,
            format!(
                "实际输出 v{parsed} 与上游 release 声明 v{} 不一致（可能下载错资产/包装了旧二进制）",
                input.expected_version
            ),
        ));
        return Some(combined);
    }
    record(SmokeCheck::hard(
        "version-command",
        "运行 --version 并解析版本",
        true,
        format!(
            "{exe_relative} 输出 v{parsed}（退出码 {:?}）",
            output.status_code
        ),
    ));
    Some(combined)
}

/// 4) mpv：BD-J jar 版本一致性 +（可解析时）mpv 内置 libbluray 版本比对。
fn check_jar_versions(directory: &Path, version_output: Option<&str>) -> SmokeCheck {
    let jars = find_libbluray_jars(directory);
    let j2se = jars
        .iter()
        .find(|(name, _)| name.starts_with("libbluray-j2se-"));
    let awt = jars
        .iter()
        .find(|(name, _)| name.starts_with("libbluray-awt-j2se-"));
    let Some((j2se_name, j2se_version)) = j2se else {
        return SmokeCheck::warn(
            "jar-version-match",
            "libbluray BD-J jar 版本一致",
            false,
            "包内未找到 libbluray-j2se-*.jar：BD-J 菜单将不可用（仍可播放 HDMV 菜单/直接播放）",
        );
    };
    let Some((awt_name, awt_version)) = awt else {
        return SmokeCheck::warn(
            "jar-version-match",
            "libbluray BD-J jar 版本一致",
            false,
            format!("找到 {j2se_name} 但缺少 libbluray-awt-j2se-*.jar（AWT 菜单可能异常）"),
        );
    };
    if j2se_version != awt_version {
        return SmokeCheck::hard(
            "jar-version-match",
            "libbluray BD-J jar 版本一致",
            false,
            format!("{j2se_name} 与 {awt_name} 版本不一致，BD-J 加载必失败"),
        );
    }
    if let Some(bundled) = version_output.and_then(parse_libbluray_version) {
        if bundled != *j2se_version {
            return SmokeCheck::hard(
                "jar-version-match",
                "libbluray BD-J jar 版本一致",
                false,
                format!(
                    "mpv --version 显示内置 libbluray v{bundled}，但包内 jar 为 v{j2se_version}：\
                     版本必须严格一致（否则 BD-J 崩溃/白屏）"
                ),
            );
        }
        return SmokeCheck::hard(
            "jar-version-match",
            "libbluray BD-J jar 版本一致",
            true,
            format!("jar 与 mpv 内置 libbluray 均为 v{bundled}"),
        );
    }
    SmokeCheck::hard(
        "jar-version-match",
        "libbluray BD-J jar 版本一致",
        true,
        format!(
            "jar 版本一致（v{j2se_version}）；mpv --version 未暴露内置 libbluray 版本，跳过交叉比对"
        ),
    )
}

/// 5) flac：动态依赖 `libFLAC.dll` 必须存在。
fn check_libflac(directory: &Path) -> SmokeCheck {
    let path = directory.join("libFLAC.dll");
    if path.is_file() {
        SmokeCheck::hard(
            "libflac-dll",
            "flac 动态依赖 libFLAC.dll",
            true,
            "libFLAC.dll 与 flac.exe 同目录".to_string(),
        )
    } else {
        SmokeCheck::hard(
            "libflac-dll",
            "flac 动态依赖 libFLAC.dll",
            false,
            "缺少 libFLAC.dll：flac.exe 运行时会因 DLL 加载失败而崩溃".to_string(),
        )
    }
}

/// 6) 附带二进制（非必需）非 x64 → 仅警告，不阻断（包内可选的诊断程序不应误杀）。
fn check_pe_extras(spec: &ComponentSpec, directory: &Path) -> SmokeCheck {
    let mut binaries = Vec::new();
    collect_binaries(directory, 0, &mut binaries, SMOKE_MAX_BINARY_SCAN);
    // Minor R73：必须按**完整相对路径**排除必需文件。旧实现用 `relative.ends_with(&name)`
    // 会把 `m.dll`/`a.exe` 这类后缀撞名的附带文件误判为「必需文件」而跳过架构检查。
    let required: Vec<String> = spec
        .required_files
        .iter()
        .map(|relative| normalize_relative_path(relative))
        .collect();
    let mut issues = Vec::new();
    for path in binaries {
        let Some(relative) = relative_path_lower(directory, &path) else {
            continue;
        };
        if required.iter().any(|required| required == &relative) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        match pe::arch_of(&path) {
            Some(arch) if arch.is_x64() => {}
            Some(arch) => issues.push(format!("{name} 为 {}", arch.label())),
            None => issues.push(format!("{name} 不是 PE")),
        }
    }
    if issues.is_empty() {
        SmokeCheck::warn(
            "pe-x64-extras",
            "附带二进制架构",
            true,
            "附带 exe/dll 均为 x64（或不存在）",
        )
    } else {
        SmokeCheck::warn(
            "pe-x64-extras",
            "附带二进制架构",
            false,
            format!(
                "包内附带文件不是 x64（若运行到它们可能失败）：{}",
                issues.join("；")
            ),
        )
    }
}

/// 必需文件里第一个可执行文件（mpv.exe / flac.exe / cyanrip.exe / java.exe）。
fn first_executable(spec: &ComponentSpec) -> Option<String> {
    spec.required_files
        .iter()
        .find(|relative| relative.to_ascii_lowercase().ends_with(".exe"))
        .cloned()
}

/// 通用版本命令输出解析：优先 `mpv <v>`，否则取第一个版本 token（`flac 1.5.0` /
/// `cyanrip 0.9.3.1` / `flac 1.5.0 ...`）。
pub fn parse_generic_version_output(output: &str, exe_name: &str) -> Option<String> {
    if exe_name.to_ascii_lowercase().contains("mpv")
        && let Some(version) = version::parse_mpv_version(output)
    {
        return Some(version);
    }
    // 逐行找 `--version` 的典型行：`<tool> <version>`；否则取全文第一个版本 token。
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let first = line.split_whitespace().next().unwrap_or(line);
        if first.to_ascii_lowercase().contains("version") {
            continue;
        }
        // `flac 1.5.0`、`cyanrip version 0.9.3.1`、`flac 1.5.0 (… )`。
        // Minor R73：通用解析优先要求**至少两段数字**（`1.5.0`），避免把 `2025`/`64-bit`
        // 这类年份/位数标记误当版本；单段数字版本由调用方（Java/mpv 专门解析）处理。
        if let Some(token) = line
            .split_whitespace()
            .find(|token| Version::parse(token).is_some_and(|version| version.parts.len() >= 2))
        {
            return Version::parse(token).map(|version| numeric_version(&version));
        }
    }
    version::parse_version_token(output)
        .filter(|parsed| Version::parse(parsed).is_some_and(|version| version.parts.len() >= 2))
}

/// 版本是否一致（数字段相等；无法解析 → 不一致）。
pub fn versions_match(parsed: &str, expected: &str) -> bool {
    match (Version::parse(parsed), Version::parse(expected)) {
        (Some(parsed), Some(expected)) => {
            parsed.cmp_numeric(&expected) == std::cmp::Ordering::Equal
        }
        _ => false,
    }
}

/// Java 版本文本是否与期望一致（主版本 + 更新号；`1.8.0_522` 与 `8u522` 视为相同）。
pub fn java_versions_match(output: &str, expected: &str) -> bool {
    let (Some(actual), Some(expected)) = (
        version::parse_java_version(output),
        version::parse_java_version(expected),
    ) else {
        return false;
    };
    if actual.major != expected.major {
        return false;
    }
    match (actual.update, expected.update) {
        (Some(actual), Some(expected)) => actual == expected,
        // 期望没有更新号（如 `8`）时只比较主版本；实际没有更新号同理。
        _ => true,
    }
}

/// 从 `mpv --version` 输出里解析 libbluray 版本（`libbluray 1.5.1` / `libbluray-1.5.1`）。
pub fn parse_libbluray_version(output: &str) -> Option<String> {
    let lower = output.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(offset) = lower[search_from..].find("libbluray") {
        let start = search_from + offset + "libbluray".len();
        search_from = start;
        let rest = output[start..].trim_start_matches([' ', '\t', ':', '=', '-', '/', 'v', 'V']);
        let token: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
            .collect();
        let token = token.trim_end_matches('.');
        if let Some(version) = Version::parse(token) {
            return Some(numeric_version(&version));
        }
    }
    None
}

/// 目录内（浅层）匹配 `libbluray-j2se-<ver>.jar` / `libbluray-awt-j2se-<ver>.jar`。
///
/// R82：`deps::mpv_custom` 的自定义 mpv 冒烟复用同一扫描（返回 `(文件名, 小写版本)`）。
pub(crate) fn find_libbluray_jars(directory: &Path) -> Vec<(String, String)> {
    let mut jars = Vec::new();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return jars;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".jar") {
            continue;
        }
        let version = if let Some(rest) = lower
            .strip_prefix("libbluray-j2se-")
            .and_then(|rest| rest.strip_suffix(".jar"))
        {
            rest.to_string()
        } else if let Some(rest) = lower
            .strip_prefix("libbluray-awt-j2se-")
            .and_then(|rest| rest.strip_suffix(".jar"))
        {
            rest.to_string()
        } else {
            continue;
        };
        if !version.is_empty() {
            jars.push((name, version));
        }
    }
    jars
}

/// 递归收集 exe/dll（深度 ≤ 2；数量上限防异常包）。
fn collect_binaries(directory: &Path, depth: usize, out: &mut Vec<PathBuf>, limit: usize) {
    if depth > 2 || out.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= limit {
            return;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            collect_binaries(&path, depth + 1, out, limit);
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".exe") || lower.ends_with(".dll") {
            out.push(path);
        }
    }
}

/// `root/relative`（`/` 分隔，沿用 archive 的语义；不做 canonicalize）。
fn join_relative(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for segment in relative
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
    {
        path.push(segment);
    }
    path
}

/// 相对路径规范化（`\` → `/`、去首尾分隔符、小写；用于精确匹配必需文件）。
fn normalize_relative_path(relative: &str) -> String {
    relative
        .replace('\\', "/")
        .trim_matches('/')
        .to_ascii_lowercase()
}

/// 文件相对 `root` 的规范化路径（不在 root 下 → `None`）。
fn relative_path_lower(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    Some(normalize_relative_path(&relative.to_string_lossy()))
}

/// 数字版本规范文本（`Version.parts` 用 `.` 拼接）。
fn numeric_version(version: &Version) -> String {
    version
        .parts
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// 截断文本（UTF-8 安全）。
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max).collect();
    format!("{truncated}…")
}

impl fmt::Display for SmokeReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.summary())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::manifest::{Acquisition, AssetUrl, AssetUrlRole, TargetRoot};
    use crate::deps::test_support::{MACHINE_X64, MACHINE_X86, TempDir, fake_pe};
    use std::cell::RefCell;

    /// 预置输出的 Mock runner（记录调用参数）。
    struct MockCommandRunner {
        output: Result<CommandOutput, String>,
        calls: RefCell<Vec<(String, Vec<String>)>>,
    }

    impl MockCommandRunner {
        fn ok(stdout: &str) -> Self {
            Self {
                output: Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: stdout.to_string(),
                    stderr: String::new(),
                }),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn stderr_ok(stderr: &str) -> Self {
            Self {
                output: Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: String::new(),
                    stderr: stderr.to_string(),
                }),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn error(message: &str) -> Self {
            Self {
                output: Err(message.to_string()),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for MockCommandRunner {
        fn run_version(
            &self,
            exe: &Path,
            args: &[&str],
            _timeout: Duration,
        ) -> io::Result<CommandOutput> {
            self.calls.borrow_mut().push((
                exe.display().to_string(),
                args.iter().map(|arg| arg.to_string()).collect(),
            ));
            self.output.clone().map_err(std::io::Error::other)
        }
    }

    fn spec(id: &str, required: &[&str]) -> ComponentSpec {
        ComponentSpec {
            id: id.to_string(),
            version: Some("1.0.0".to_string()),
            acquisition: Acquisition::OnlineArchive,
            urls: vec![AssetUrl {
                url: "https://example.test/a.zip".to_string(),
                role: AssetUrlRole::Upstream,
                enabled: true,
            }],
            size: Some(1),
            sha256: Some("0".repeat(64)),
            target: format!("{id}/1.0.0"),
            target_root: TargetRoot::Deps,
            license: "MIT".to_string(),
            files: Vec::new(),
            required_files: required.iter().map(|file| file.to_string()).collect(),
            source_urls: Vec::new(),
            pinned_binaries: std::collections::BTreeMap::new(),
            note: String::new(),
        }
    }

    fn mpv_spec() -> ComponentSpec {
        spec(
            "mpv",
            &[
                "mpv.exe",
                "libbluray-j2se-1.5.1.jar",
                "libbluray-awt-j2se-1.5.1.jar",
            ],
        )
    }

    fn write_mpv_dir(root: &TempDir, x64: bool) -> PathBuf {
        let dir = root.mkdir("mpv");
        let machine = if x64 { MACHINE_X64 } else { MACHINE_X86 };
        root.write("mpv/mpv.exe", &fake_pe(machine));
        root.write("mpv/libbluray-j2se-1.5.1.jar", b"jar");
        root.write("mpv/libbluray-awt-j2se-1.5.1.jar", b"jar");
        dir
    }

    #[test]
    fn smoke_passes_for_consistent_mpv_package() {
        let root = TempDir::new("smoke-mpv-pass");
        let dir = write_mpv_dir(&root, true);
        let runner = MockCommandRunner::ok("mpv 0.43.0 Copyright © 2000-2026\nlibbluray 1.5.1\n");
        let spec = mpv_spec();
        let mut seen = Vec::new();
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "0.43.0",
                runner: &runner,
            },
            &mut |check| seen.push(check.id.clone()),
        );
        assert!(report.passed(), "{}", report.summary());
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(seen.contains(&"required-files".to_string()));
        assert!(seen.contains(&"version-command".to_string()));
        assert!(seen.contains(&"jar-version-match".to_string()));
        // 记录命令参数：必须只运行 `--version`。
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].0.ends_with("mpv.exe"), "{:?}", calls[0]);
        assert_eq!(calls[0].1, vec!["--version".to_string()]);
    }

    #[test]
    fn pe_x86_required_binary_is_hard_failure() {
        let root = TempDir::new("smoke-pe-x86");
        let dir = write_mpv_dir(&root, false);
        let runner = MockCommandRunner::ok("mpv 0.43.0\n");
        let spec = mpv_spec();
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "0.43.0",
                runner: &runner,
            },
            &mut |_| {},
        );
        assert!(!report.passed());
        assert!(
            report
                .hard_failures
                .iter()
                .any(|line| line.contains("PE x64")),
            "{:?}",
            report.hard_failures
        );
        assert!(
            report
                .hard_failures
                .iter()
                .any(|line| line.contains("32 位 x86"))
        );
    }

    #[test]
    fn version_mismatch_and_command_failure_are_hard_failures() {
        let root = TempDir::new("smoke-version");
        let dir = write_mpv_dir(&root, true);
        let spec = mpv_spec();

        let wrong = MockCommandRunner::ok("mpv 0.42.0\n");
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "0.43.0",
                runner: &wrong,
            },
            &mut |_| {},
        );
        assert!(!report.passed());
        assert!(
            report
                .hard_failures
                .iter()
                .any(|line| line.contains("0.42.0"))
        );

        let unparseable = MockCommandRunner::ok("hello world\n");
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "0.43.0",
                runner: &unparseable,
            },
            &mut |_| {},
        );
        assert!(!report.passed());
        assert!(
            report
                .hard_failures
                .iter()
                .any(|line| line.contains("无法从输出解析版本"))
        );

        let failure = MockCommandRunner::error("spawn failed");
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "0.43.0",
                runner: &failure,
            },
            &mut |_| {},
        );
        assert!(!report.passed());
        assert!(
            report
                .hard_failures
                .iter()
                .any(|line| line.contains("spawn failed"))
        );
    }

    #[test]
    fn jar_version_mismatch_and_bundled_libbluray_mismatch_are_hard_failures() {
        let root = TempDir::new("smoke-jars");
        let dir = write_mpv_dir(&root, true);
        // 两个 jar 内版本不一致。
        std::fs::remove_file(dir.join("libbluray-awt-j2se-1.5.1.jar")).unwrap();
        root.write("mpv/libbluray-awt-j2se-1.5.0.jar", b"jar");
        let runner = MockCommandRunner::ok("mpv 0.43.0\n");
        let spec = mpv_spec();
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "0.43.0",
                runner: &runner,
            },
            &mut |_| {},
        );
        assert!(!report.passed());
        assert!(
            report
                .hard_failures
                .iter()
                .any(|line| line.contains("版本不一致"))
        );

        // jar 一致，但 --version 暴露的 libbluray 版本不一致 → 硬失败。
        std::fs::remove_file(dir.join("libbluray-awt-j2se-1.5.0.jar")).unwrap();
        root.write("mpv/libbluray-awt-j2se-1.5.1.jar", b"jar");
        let runner = MockCommandRunner::ok("mpv 0.43.0\nlibbluray 1.4.0\n");
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "0.43.0",
                runner: &runner,
            },
            &mut |_| {},
        );
        assert!(!report.passed());
        assert!(
            report
                .hard_failures
                .iter()
                .any(|line| line.contains("内置 libbluray")),
            "{:?}",
            report.hard_failures
        );
    }

    #[test]
    fn missing_bdj_jars_only_warns() {
        let root = TempDir::new("smoke-jar-missing");
        let dir = root.mkdir("mpv");
        root.write("mpv/mpv.exe", &fake_pe(MACHINE_X64));
        // 必需文件里声明了 jar 但目录没有 → required-files 硬失败（清单要求）；
        // 这里模拟「必需文件不含 jar」的宽松场景：jar 缺失只警告。
        let mut spec = spec("mpv", &["mpv.exe"]);
        spec.version = Some("0.43.0".to_string());
        let runner = MockCommandRunner::ok("mpv 0.43.0\n");
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "0.43.0",
                runner: &runner,
            },
            &mut |_| {},
        );
        assert!(report.passed(), "{}", report.summary());
        assert!(
            report.warnings.iter().any(|line| line.contains("BD-J")),
            "{:?}",
            report.warnings
        );
    }

    #[test]
    fn flac_requires_libflac_dll() {
        let root = TempDir::new("smoke-flac");
        let dir = root.mkdir("flac");
        root.write("flac/flac.exe", &fake_pe(MACHINE_X64));
        root.write("flac/metaflac.exe", &fake_pe(MACHINE_X64));
        let spec = spec("flac", &["flac.exe", "metaflac.exe", "libFLAC.dll"]);
        let runner = MockCommandRunner::ok("flac 1.6.0\nCopyright (C) 2000-2025 Josh Coalson\n");

        let missing = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "1.6.0",
                runner: &runner,
            },
            &mut |_| {},
        );
        assert!(!missing.passed());
        assert!(
            missing
                .hard_failures
                .iter()
                .any(|line| line.contains("libFLAC.dll"))
        );

        root.write("flac/libFLAC.dll", &fake_pe(MACHINE_X64));
        let ok = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "1.6.0",
                runner: &runner,
            },
            &mut |_| {},
        );
        assert!(ok.passed(), "{}", ok.summary());
        assert!(
            ok.checks
                .iter()
                .any(|check| check.id == "libflac-dll" && check.ok)
        );
    }

    #[test]
    fn java_version_uses_dash_version_and_stderr() {
        let root = TempDir::new("smoke-java");
        let dir = root.mkdir("jre");
        root.write("jre/bin/java.exe", &fake_pe(MACHINE_X64));
        root.write("jre/bin/server/jvm.dll", &fake_pe(MACHINE_X64));
        let spec = spec("jre8", &["bin/java.exe", "bin/server/jvm.dll"]);
        let runner = MockCommandRunner::stderr_ok(
            "openjdk version \"1.8.0_522\"\nOpenJDK Runtime Environment\n",
        );
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "8u522",
                runner: &runner,
            },
            &mut |_| {},
        );
        assert!(report.passed(), "{}", report.summary());
        let calls = runner.calls.borrow();
        assert_eq!(calls[0].1, vec!["-version".to_string()]);
    }

    #[test]
    fn extras_scan_only_warns_for_non_x64_helpers() {
        let root = TempDir::new("smoke-extras");
        let dir = write_mpv_dir(&root, true);
        root.write("mpv/helper32.exe", &fake_pe(MACHINE_X86));
        let runner = MockCommandRunner::ok("mpv 0.43.0\n");
        let spec = mpv_spec();
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "0.43.0",
                runner: &runner,
            },
            &mut |_| {},
        );
        assert!(report.passed(), "{}", report.summary());
        assert!(
            report
                .warnings
                .iter()
                .any(|line| line.contains("helper32.exe"))
        );
    }

    #[test]
    fn libbluray_version_parser_is_conservative() {
        assert_eq!(
            parse_libbluray_version("libbluray 1.5.1").as_deref(),
            Some("1.5.1")
        );
        assert_eq!(
            parse_libbluray_version("  libbluray-1.4.0 build").as_deref(),
            Some("1.4.0")
        );
        assert_eq!(parse_libbluray_version("no library info").as_deref(), None);
        assert_eq!(
            parse_generic_version_output("flac 1.5.0\n", "flac.exe").as_deref(),
            Some("1.5.0")
        );
        assert_eq!(
            parse_generic_version_output("cyanrip 0.9.3.1 (build abc)\n", "cyanrip.exe").as_deref(),
            Some("0.9.3.1")
        );
        assert!(versions_match("0.43.0", "0.43"));
        assert!(!versions_match("0.43.0", "0.44.0"));
    }

    // ── R73 复审回归 ──────────────────────────────────────────────────────

    /// Nit R73：冒烟进度总数必须按实际检查项计算（mpv/flac=5，其它=4），不能硬编码 6。
    #[test]
    fn expected_check_count_matches_actual_checks() {
        assert_eq!(expected_check_count(&mpv_spec()), 5);
        assert_eq!(expected_check_count(&spec("flac", &["flac.exe"])), 5);
        assert_eq!(expected_check_count(&spec("jre8", &["bin/java.exe"])), 4);
        assert_eq!(expected_check_count(&spec("cyanrip", &["cyanrip.exe"])), 4);

        // 实际执行的次数必须与声明一致（否则进度永远到不了 100%）。
        for (id, required) in [
            ("mpv", vec!["mpv.exe"]),
            ("flac", vec!["flac.exe"]),
            ("jre8", vec!["bin/java.exe"]),
            ("cyanrip", vec!["cyanrip.exe"]),
        ] {
            let root = TempDir::new(&format!("smoke-count-{id}"));
            let directory = root.mkdir(id);
            let component_spec = spec(id, &required);
            let runner = MockCommandRunner::ok(&format!("{id} 1.2.3\n"));
            let mut seen = 0usize;
            let report = run_smoke_checks(
                &SmokeInput {
                    spec: &component_spec,
                    directory: &directory,
                    expected_version: "1.2.3",
                    runner: &runner,
                },
                &mut |_| seen += 1,
            );
            assert_eq!(seen, expected_check_count(&component_spec), "{id}");
            assert_eq!(report.checks.len(), seen, "{id}");
        }
    }

    /// Major R73：`--version` 输出可解析但退出码非 0 → 必须硬失败。
    #[test]
    fn nonzero_exit_code_is_hard_failure_even_with_parseable_version() {
        let root = TempDir::new("smoke-nonzero");
        let dir = write_mpv_dir(&root, true);
        let runner = MockCommandRunner {
            output: Ok(CommandOutput {
                status_code: Some(1),
                stdout: "mpv 0.43.0 Copyright\n".to_string(),
                stderr: "fatal: crashed after printing version".to_string(),
            }),
            calls: RefCell::new(Vec::new()),
        };
        let spec = mpv_spec();
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "0.43.0",
                runner: &runner,
            },
            &mut |_| {},
        );
        assert!(!report.passed());
        assert!(
            report
                .hard_failures
                .iter()
                .any(|line| line.contains("退出码")),
            "{:?}",
            report.hard_failures
        );
    }

    /// Major R73：孙进程继承管道写端时，排空必须有界超时而不是永久阻塞。
    #[test]
    fn pipe_drain_times_out_instead_of_blocking_on_inherited_handle() {
        let (sender, receiver) = mpsc::channel::<String>();
        let started = Instant::now();
        // sender 未 drop：等价于「孙进程仍持有管道写端」。
        let error = drain_pipe_reader(
            receiver,
            Instant::now() + Duration::from_millis(50),
            "stdout",
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "排空不得永久阻塞（实际 {:?}）",
            started.elapsed()
        );
        drop(sender);
    }

    /// 管道读取正常路径 + 无管道退化为空输出。
    #[test]
    fn pipe_drain_reads_output_and_handles_missing_pipe() {
        let (sender, receiver) = mpsc::channel::<String>();
        sender.send("mpv 0.43.0\n".to_string()).unwrap();
        assert_eq!(
            drain_pipe_reader(receiver, Instant::now() + Duration::from_secs(1), "stdout").unwrap(),
            "mpv 0.43.0\n"
        );
        let empty = spawn_pipe_reader(None::<std::io::Empty>);
        assert_eq!(
            drain_pipe_reader(empty, Instant::now() + Duration::from_secs(1), "stdout").unwrap(),
            ""
        );
    }

    /// Minor R73：附带二进制排除必须按完整相对路径，不能 `ends_with` 文件名后缀撞名。
    #[test]
    fn extras_scan_matches_required_files_by_full_relative_path() {
        let root = TempDir::new("smoke-extras-relative");
        let dir = root.mkdir("pkg");
        root.write("pkg/core/m.dll", &fake_pe(MACHINE_X64));
        // 根目录的 `m.dll` 与必需文件 `core/m.dll` 后缀撞名：不得被误跳过。
        root.write("pkg/m.dll", &fake_pe(MACHINE_X86));
        let spec = spec("mpv", &["core/m.dll"]);
        let report = run_smoke_checks(
            &SmokeInput {
                spec: &spec,
                directory: &dir,
                expected_version: "1.2.3",
                runner: &MockCommandRunner::ok("1.2.3\n"),
            },
            &mut |_| {},
        );
        assert!(
            report.warnings.iter().any(|line| line.contains("m.dll")),
            "根目录 m.dll 为 32 位必须被识别为附带问题：{:?}",
            report.warnings
        );
    }

    /// Minor R73：通用版本解析不得把年份/位数等单段数字当版本。
    #[test]
    fn generic_version_parser_rejects_single_segment_numbers() {
        assert_eq!(
            parse_generic_version_output("cyanrip 2025 build 64-bit\n", "cyanrip.exe").as_deref(),
            None
        );
        assert_eq!(
            parse_generic_version_output("tool 2025\nflac 1.5.0\n", "flac.exe").as_deref(),
            Some("1.5.0")
        );
    }
}
