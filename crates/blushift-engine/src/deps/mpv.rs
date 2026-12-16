//! mpv 播放器探测：定位 `mpv.exe`、运行**只读**的 `mpv.exe --no-config --version`、检查同目录 BD-J jar。
//!
//! 安全边界（硬约束）：
//! - 只会执行 `mpv.exe --no-config --version`（5s 超时、`CREATE_NO_WINDOW`、线程排空 stdout/stderr），
//!   **绝不加载媒体/不访问光驱**；
//! - 不扫描大目录：候选路径都是确定性拼接（用户 deps、便携 deps、PATH、开发期 `.scratch` 单个文件）；
//! - 版本探测可通过 [`super::env::ProbeEnv::allow_version_probe`] 关闭（单测一律关闭）。

use std::io::Read;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use super::env::{self, ProbeEnv};
#[cfg(windows)]
use super::pe;
use super::version::{self, VersionStatus};
use super::{ProbeResult, ProbeState};

/// 固定版本（见 `docs/DEPENDENCIES.md`：macOS/Linux 不适用本项目，固定 Windows full 构建）。
pub const EXPECTED_VERSION: &str = "0.42.0";
/// mpv full 包自带的 libbluray BD-J jar（与 mpv.exe 同目录，libbluray 自动发现）。
pub const J2SE_JAR: &str = "libbluray-j2se-1.5.1.jar";
/// BD-J AWT 辅助 jar（部分菜单需要，随 mpv full 包分发）。
pub const AWT_JAR: &str = "libbluray-awt-j2se-1.5.1.jar";
/// jar 版本号（展示用）。
pub const JAR_VERSION: &str = "1.5.1";
/// 可执行文件名（Windows 为 `mpv.exe`；Linux 系统 mpv 为 `mpv`）。
pub const MPV_EXE: &str = if cfg!(windows) { "mpv.exe" } else { "mpv" };
/// `mpv --version` 的等待上限（正常应立即退出；超时按失败处理并强杀）。
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// 单条管道最多保留的字节数（防御异常包装器在 5s 内狂刷输出导致内存暴涨）。
///
/// stdout 保留**头部**（版本行在最前），stderr 保留**尾部**（错误信息通常在最后）；
/// 超出部分照常读走并丢弃（必须持续排空，否则子进程写阻塞会拖成超时）。
const MAX_CAPTURED_BYTES: usize = 64 * 1024;
/// 排空线程单次读取的块大小（固定栈缓冲，绝不按输出全量分配）。
const DRAIN_CHUNK_BYTES: usize = 4 * 1024;
/// `CREATE_NO_WINDOW`：不弹控制台窗口（Windows 专用）。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// mpv 的探测结果 id（前端/命令层按 id 归类）。
pub const ID: &str = "mpv";
/// 同目录 BD-J jar 的探测结果 id。
pub const JAR_ID: &str = "mpv_libbluray_j2se";

/// mpv 来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpvSource {
    /// `%LOCALAPPDATA%\Blushift\deps\mpv\<版本>\mpv.exe`（应用下载/部署）。
    Installed,
    /// `<exe>\data\deps\mpv\<版本>\mpv.exe`（便携布局）。
    Portable,
    /// PATH 中的 mpv（用户自装；通常不是 full 版，缺 jar/解密库）。
    Path,
    /// 开发期 `.scratch/mpv-full/mpv.exe`（仅 debug 构建提示，不参与发布）。
    DevHint,
}

impl MpvSource {
    /// 是否属于「应用可部署/可管理」的目录（决定 libmmbd 是否可部署）。
    pub fn is_deployable(self) -> bool {
        matches!(self, Self::Installed | Self::Portable)
    }

    /// 展示标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Installed => "应用依赖目录",
            Self::Portable => "便携依赖目录",
            Self::Path => "PATH",
            Self::DevHint => "开发期 .scratch",
        }
    }
}

/// 已定位到的 mpv。
#[derive(Debug, Clone)]
pub struct MpvLocation {
    /// `mpv.exe` 完整路径。
    pub exe: PathBuf,
    /// 来源（决定优先级与提示）。
    pub source: MpvSource,
    /// 版本目录名（如 `0.42.0`；PATH 来源为 `None`）。
    pub version_dir: Option<String>,
}

impl MpvLocation {
    /// mpv.exe 所在目录（libbluray jar / libmmbd 部署目标）。
    pub fn dir(&self) -> Option<&Path> {
        self.exe.parent()
    }
}

/// mpv 探测报告（mpv 本体 + jar 两项结果）。
#[derive(Debug)]
pub struct MpvProbeReport {
    pub location: Option<MpvLocation>,
    pub result: ProbeResult,
    pub jars: ProbeResult,
}

/// 按候选顺序定位 mpv.exe（**纯文件系统检查，不执行 mpv**）。
///
/// 顺序（任务书约定）：应用依赖目录 → 便携依赖目录 → PATH → 开发期 hint。
pub fn locate(env: &ProbeEnv) -> Option<MpvLocation> {
    if let Some(deps_root) = env.deps_root() {
        if let Some((exe, version)) = env::newest_versioned_exe(&deps_root.join("mpv"), MPV_EXE) {
            return Some(MpvLocation {
                exe,
                source: MpvSource::Installed,
                version_dir: Some(version),
            });
        }
    }
    if let Some((exe, version)) =
        env::newest_versioned_exe(&env.portable_deps_root().join("mpv"), MPV_EXE)
    {
        return Some(MpvLocation {
            exe,
            source: MpvSource::Portable,
            version_dir: Some(version),
        });
    }
    if let Some(exe) = env::find_in_path(&env.path_dirs, MPV_EXE) {
        return Some(MpvLocation {
            exe,
            source: MpvSource::Path,
            version_dir: None,
        });
    }
    // Linux L1：系统 mpv 发现（PATH 之外再查 /usr/local/bin、/usr/bin、/bin、/snap/bin；
    // Unix 下要求可执行位。Windows 分支保持原候选顺序不变）。
    #[cfg(not(windows))]
    if let Some(found) = crate::platform::tools::find_tool(
        crate::platform::tools::Tool::Mpv,
        &crate::platform::tools::ToolEnv::from_process(),
    ) {
        return Some(MpvLocation {
            exe: found.path,
            source: MpvSource::Path,
            version_dir: None,
        });
    }
    if let Some(hint) = env.dev_mpv_hint.as_ref() {
        if hint.is_file() || crate::platform::tools::is_executable(hint) {
            return Some(MpvLocation {
                exe: hint.clone(),
                source: MpvSource::DevHint,
                version_dir: None,
            });
        }
    }
    None
}

/// 探测 mpv 本体与同目录 BD-J jar。
pub fn probe(env: &ProbeEnv) -> MpvProbeReport {
    let Some(location) = locate(env) else {
        // 平台相关提示：Linux 上不存在 %LOCALAPPDATA%，避免给出误导性的排查路径。
        #[cfg(windows)]
        let (missing_detail, jar_detail) = (
            "未找到 mpv.exe（已查：%LOCALAPPDATA%\\Blushift\\deps\\mpv\\*、\
             <exe>\\data\\deps\\mpv\\*、PATH、开发期 .scratch/mpv-full/mpv.exe）",
            "未找到 mpv.exe，无法检查同目录 libbluray BD-J jar",
        );
        #[cfg(not(windows))]
        let (missing_detail, jar_detail) = (
            "未找到 mpv（已查：应用依赖目录、<exe>/data/deps/mpv/*、$PATH、\
             /usr/local/bin、/usr/bin、/bin；请安装发行版 mpv 或设置 BLUSHIFT_MPV_PATH）",
            "未找到 mpv，无法检查同目录 libbluray BD-J jar",
        );
        return MpvProbeReport {
            location: None,
            result: ProbeResult::new(ID, ProbeState::Missing, missing_detail),
            jars: ProbeResult::new(JAR_ID, ProbeState::Missing, jar_detail),
        };
    };

    let (result, jars) = (probe_executable(env, &location), probe_jars(&location));
    MpvProbeReport {
        location: Some(location),
        result,
        jars,
    }
}

fn probe_executable(env: &ProbeEnv, location: &MpvLocation) -> ProbeResult {
    let mut notes: Vec<String> = Vec::new();
    let mut version = location.version_dir.clone();
    let mut probed_ok = false;
    let mut probe_failed = false;
    #[cfg(windows)]
    let mut arch_mismatch = false;
    #[cfg(not(windows))]
    let arch_mismatch = false;

    if env.allow_version_probe {
        match read_mpv_version(&location.exe) {
            Ok(found) => {
                version = Some(found);
                probed_ok = true;
            }
            Err(error) => {
                probe_failed = true;
                notes.push(format!("无法运行 mpv --version：{error}"));
            }
        }
    } else {
        notes.push("已禁用版本命令执行（测试/受限环境），按版本目录名推断".to_string());
    }

    let (mut state, version_note) = match version.as_deref() {
        Some(found) => match version::compare_text(found, EXPECTED_VERSION) {
            VersionStatus::Matches => (ProbeState::Ok, String::new()),
            VersionStatus::Older => (
                ProbeState::Outdated,
                format!("版本 {found} 低于固定版本 {EXPECTED_VERSION}"),
            ),
            VersionStatus::Newer => (
                ProbeState::Warn,
                format!("版本 {found} 高于固定版本 {EXPECTED_VERSION}（未经测试）"),
            ),
            VersionStatus::Unknown => (
                ProbeState::Warn,
                format!("版本 {found} 无法解析（期望 {EXPECTED_VERSION}）"),
            ),
        },
        None => (
            ProbeState::Warn,
            format!("未能确定版本（期望 {EXPECTED_VERSION}）"),
        ),
    };

    // 来源提示：PATH/开发期路径虽然可运行，但不是应用管理的 full 构建。
    match location.source {
        MpvSource::Installed | MpvSource::Portable => {}
        MpvSource::Path => notes.push(
            "来自 PATH，可能不是 mpv full 构建（缺 libbluray BD-J jar/解密库），建议用依赖向导部署"
                .to_string(),
        ),
        MpvSource::DevHint => {
            notes.push("开发期路径，发布版不会使用".to_string());
        }
    }
    // 架构提示（审查 Nit）：32 位 mpv.exe 无法加载 64 位 libbluray/解密库，版本号对也不能算可用。
    // 只读 PE 头，不加载/不执行；占位文件/无法解析时保持沉默（不误报）。
    // Linux/Unix 的 mpv 是 ELF，没有 Windows PE 架构概念，整段跳过（不读 PE、不误报）。
    #[cfg(windows)]
    if let Some(arch) = pe::arch_of(&location.exe) {
        if !arch.is_x64() {
            arch_mismatch = true;
            notes.push(format!(
                "{MPV_EXE} 为 {}，本项目只支持 x64 mpv（非 x64 进程无法加载 64 位 libbluray/解密库）",
                arch.label()
            ));
        }
    }
    if !probed_ok && version.is_some() && env.allow_version_probe {
        // 仅在「允许探测但执行失败」时补一句；禁用探测的分支上面已有同样含义的提示，避免重复。
        notes.push("版本按目录名推断，未实际运行 mpv".to_string());
    }
    // 版本命令被允许但执行失败：无论目录名是什么都降级为 Warn（mpv 可能根本跑不起来）。
    if probe_failed {
        state = ProbeState::Warn;
    }
    // 非 x64 的 mpv.exe：即使 --version 能跑，64 位 libbluray/解密库也无法加载 → Warn。
    if arch_mismatch {
        state = ProbeState::Warn;
    }

    let mut detail = format!("{}：{}", location.source.label(), version_note.as_str());
    detail = detail.trim_end_matches('：').to_string();
    for note in notes {
        detail.push_str("；");
        detail.push_str(&note);
    }
    if detail.is_empty() {
        detail = format!("{} 可用", MPV_EXE);
    }

    let mut result = ProbeResult::new(ID, state, detail).with_path(location.exe.clone());
    if let Some(version) = version {
        result = result.with_version(version);
    }
    result
}

fn probe_jars(location: &MpvLocation) -> ProbeResult {
    let Some(dir) = location.dir() else {
        return ProbeResult::new(JAR_ID, ProbeState::Missing, "mpv.exe 没有父目录");
    };
    let j2se = dir.join(J2SE_JAR);
    let awt = dir.join(AWT_JAR);
    let (has_j2se, has_awt) = (j2se.is_file(), awt.is_file());
    let mut missing = Vec::new();
    if !has_j2se {
        missing.push(J2SE_JAR);
    }
    if !has_awt {
        missing.push(AWT_JAR);
    }

    if missing.is_empty() {
        ProbeResult::new(
            JAR_ID,
            ProbeState::Ok,
            format!("libbluray BD-J jar 齐备（{JAR_VERSION}，与 mpv.exe 同目录）"),
        )
        .with_version(JAR_VERSION)
        .with_path(j2se)
    } else if has_j2se || has_awt {
        ProbeResult::new(
            JAR_ID,
            ProbeState::Warn,
            format!("不完整：缺少 {}", missing.join("、")),
        )
        .with_path(dir.to_path_buf())
    } else {
        ProbeResult::new(
            JAR_ID,
            ProbeState::Missing,
            "mpv 目录缺少 libbluray BD-J jar（非 mpv full 构建；BD-J 菜单不可用）",
        )
        .with_path(dir.to_path_buf())
    }
}

/// 版本命令的固定参数：`--no-config` 避免用户 `mpv.conf` 干扰输出，`--version` 打印版本后退出。
pub const VERSION_PROBE_ARGS: &[&str] = &["--no-config", "--version"];

/// 管道排空线程名（诊断线程泄漏用）。
const DRAIN_THREAD_NAME: &str = "blushift-mpv-version-drain";

/// 运行 `mpv.exe --no-config --version` 并解析版本（**唯一允许执行的 mpv 命令**）。
///
/// 超时/非零退出/输出无法解析都返回错误字符串（由上层降级为 `Warn`，不 panic、不阻塞 UI）。
pub fn read_mpv_version(exe: &Path) -> Result<String, String> {
    let output = capture_version_output(exe, VERSION_PROBE_ARGS)?;
    if !output.status.success() {
        let tail = stderr_tail(&output.stderr, 3);
        return Err(format!(
            "mpv --version 退出码 {}；stderr: {}",
            output.status.code().unwrap_or(-1),
            tail
        ));
    }
    version::parse_mpv_version(&output.stdout).ok_or_else(|| {
        format!(
            "无法从 mpv --version 输出解析版本：{}",
            first_line_or_placeholder(&output.stdout)
        )
    })
}

/// 子进程输出（原始字节已按 [`decode_output`] 无损替换解码）。
struct CapturedOutput {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

/// 运行命令并排空 stdout/stderr（带超时；超时强杀）。
///
/// **管道顺序是关键**：必须先起线程持续排空两条管道，再等待进程退出。Windows 匿名管道缓冲
/// 约 4 KiB——若先 `try_wait()` 再读，mpv 输出（异常告警/包装器/更长的 `--version` 构建信息）
/// 超过缓冲就会写阻塞，最终死等到超时被强杀。
///
/// 两道防线（审查 Major）：
/// 1. 排空线程**分块读取且只保留上限字节**（stdout 头 / stderr 尾），异常包装器刷 GB 级输出
///    不会把内存吃光；
/// 2. 进程退出后用 `recv_timeout(剩余 deadline)` 等排空结果，即使 PATH shim 留下继承管道写端
///    的孙进程，也不会永久阻塞（超时返回错误，线程 detach）。
fn capture_version_output(exe: &Path, args: &[&str]) -> Result<CapturedOutput, String> {
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Windows：隐藏控制台窗口（非 Windows 平台没有该 API/不需要）。
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动失败（{}）: {error}", exe.display()))?;

    let stdout_rx = match drain_pipe(child.stdout.take(), DrainPolicy::KeepHead) {
        Ok(receiver) => receiver,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("无法创建 stdout 读取线程: {error}"));
        }
    };
    let stderr_rx = match drain_pipe(child.stderr.take(), DrainPolicy::KeepTail) {
        Ok(receiver) => receiver,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("无法创建 stderr 读取线程: {error}"));
        }
    };

    let deadline = Instant::now() + VERSION_PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // 读线程通过 channel 回传，drop Receiver = detach；若子进程还留下继承管道的
                    // 孙进程，线程会自行结束，不会阻塞本函数。
                    return Err(format!(
                        "等待超时（>{VERSION_PROBE_TIMEOUT:?}），已强制结束"
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待进程退出失败: {error}"));
            }
        }
    };

    // 进程已退出：管道写端通常已关闭；仍用同一 deadline 兜底「孙进程继承管道句柄」的边界。
    let stdout = receive_drain(stdout_rx, deadline)?;
    let stderr = receive_drain(stderr_rx, deadline)?;
    Ok(CapturedOutput {
        status,
        stdout: decode_output(&stdout),
        stderr: decode_output(&stderr),
    })
}

/// 管道排空时保留哪一端：stdout 留头部（版本行在最前），stderr 留尾部（错误信息在最后）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainPolicy {
    KeepHead,
    KeepTail,
}

/// 起线程把管道读到底，按上限保留头部/尾部字节，并通过 channel 回传。
///
/// 用 channel 而非 `JoinHandle::join`：调用方可以 `recv_timeout`，避免「孙进程继承管道写端」
/// 把一次超时变成永久阻塞。
fn drain_pipe(
    pipe: Option<impl Read + Send + 'static>,
    policy: DrainPolicy,
) -> Result<Option<Receiver<Vec<u8>>>, std::io::Error> {
    let Some(mut pipe) = pipe else {
        return Ok(None);
    };
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name(DRAIN_THREAD_NAME.to_string())
        .spawn(move || {
            let mut kept: Vec<u8> = Vec::new();
            let mut chunk = [0u8; DRAIN_CHUNK_BYTES];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => keep_bytes(&mut kept, &chunk[..read], policy),
                    // 部分读取错误（如进程被强杀）也保留已读到的字节，绝不把输出静默置空。
                    Err(_) => break,
                }
            }
            if kept.len() > MAX_CAPTURED_BYTES {
                let excess = kept.len() - MAX_CAPTURED_BYTES;
                kept.drain(..excess);
            }
            // 接收端可能已因超时 drop：send 失败可忽略（线程随即自行结束）。
            let _ = sender.send(kept);
        })
        .map(|_| Some(receiver))
}

/// 保留策略实现：头部只收前 [`MAX_CAPTURED_BYTES`] 字节；尾部保留最近一段。
fn keep_bytes(kept: &mut Vec<u8>, bytes: &[u8], policy: DrainPolicy) {
    match policy {
        DrainPolicy::KeepHead => {
            if kept.len() < MAX_CAPTURED_BYTES {
                let room = MAX_CAPTURED_BYTES - kept.len();
                kept.extend_from_slice(&bytes[..bytes.len().min(room)]);
            }
        }
        DrainPolicy::KeepTail => {
            kept.extend_from_slice(bytes);
            // 摊还裁剪：超过 2×上限才搬移，避免 4 KiB 一块地做 O(n) memmove。
            if kept.len() > 2 * MAX_CAPTURED_BYTES {
                let excess = kept.len() - MAX_CAPTURED_BYTES;
                kept.drain(..excess);
            }
        }
    }
}

/// 在 deadline 内等待排空线程结果；超时（管道被后台孙进程持有未关闭）返回错误而非永久阻塞。
fn receive_drain(
    receiver: Option<Receiver<Vec<u8>>>,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let Some(receiver) = receiver else {
        return Ok(Vec::new());
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    match receiver.recv_timeout(remaining) {
        Ok(bytes) => Ok(bytes),
        // 排空线程 panic / 被丢弃：退化为空输出（上层给 `Warn`，不影响进程回收）。
        Err(mpsc::RecvTimeoutError::Disconnected) => Ok(Vec::new()),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(
            "读取子进程输出超时（进程已退出但管道未关闭：可能有后台子进程继承了管道句柄，已放弃等待）"
                .to_string(),
        ),
    }
}

/// 把子进程原始字节解码为 String（`from_utf8_lossy`：GBK/中文代码页等非 UTF-8 输出保留
/// 替换字符，而不是整段静默置空；纯函数便于用固定字节数组做确定性单测）。
fn decode_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 取 stderr 最后 `count` 行（诊断用）。
fn stderr_tail(stderr: &str, count: usize) -> String {
    let lines: Vec<&str> = stderr.lines().rev().take(count).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join(" | ")
}

/// 输出首行（空输出给出占位符，便于错误信息诊断）。
///
/// 审查 Nit：容忍前导空行——取**第一个非空行**，而不是把 `""` 当成首行返回。
fn first_line_or_placeholder(stdout: &str) -> String {
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("(空输出)")
        .to_string()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::deps::test_support::{MACHINE_X86, TempDir, fake_pe};

    #[test]
    fn missing_mpv_returns_missing_for_both_results() {
        let root = TempDir::new("mpv-missing");
        let env = ProbeEnv::for_test(root.path());
        let report = probe(&env);
        assert!(report.location.is_none());
        assert_eq!(report.result.id, ID);
        assert_eq!(report.result.state, ProbeState::Missing);
        assert_eq!(report.result.version, None);
        assert_eq!(report.jars.state, ProbeState::Missing);
    }

    #[test]
    fn locate_prefers_installed_deps_over_portable_path_and_hint() {
        let root = TempDir::new("mpv-locate-order");
        let env = ProbeEnv::for_test(root.path());
        // 同时放入所有候选来源。
        root.write("local/Blushift/deps/mpv/0.42.0/mpv.exe", b"stub");
        root.write("app/data/deps/mpv/0.42.0/mpv.exe", b"stub");
        root.write("pathbin/mpv.exe", b"stub");
        let hint = root.write("hint/mpv.exe", b"stub");

        let location = locate(&env).unwrap();
        assert_eq!(location.source, MpvSource::Installed);
        assert_eq!(location.version_dir.as_deref(), Some("0.42.0"));

        // 去掉用户态依赖 → 便携布局。
        std::fs::remove_dir_all(root.path().join("local")).unwrap();
        let location = locate(&env).unwrap();
        assert_eq!(location.source, MpvSource::Portable);

        // 再去掉便携 → PATH。
        std::fs::remove_dir_all(root.path().join("app")).unwrap();
        let location = locate(&env).unwrap();
        assert_eq!(location.source, MpvSource::Path);
        assert_eq!(location.version_dir, None);

        // 最后 dev hint 兜底。
        let mut env = env;
        env.path_dirs.clear();
        env.dev_mpv_hint = Some(hint);
        let location = locate(&env).unwrap();
        assert_eq!(location.source, MpvSource::DevHint);
    }

    #[test]
    fn newest_version_dir_wins_inside_installed_layout() {
        let root = TempDir::new("mpv-newest");
        let env = ProbeEnv::for_test(root.path());
        for version in ["0.40.0", "0.42.0"] {
            root.write(
                &format!("local/Blushift/deps/mpv/{version}/mpv.exe"),
                b"stub",
            );
        }
        let location = locate(&env).unwrap();
        assert_eq!(location.version_dir.as_deref(), Some("0.42.0"));
        assert_eq!(
            location.exe,
            root.path().join("local/Blushift/deps/mpv/0.42.0/mpv.exe")
        );
    }

    #[test]
    fn installed_layout_without_version_probe_uses_dir_version() {
        let root = TempDir::new("mpv-probe-ok");
        let env = ProbeEnv::for_test(root.path());
        root.write("local/Blushift/deps/mpv/0.42.0/mpv.exe", b"stub");
        root.write(
            "local/Blushift/deps/mpv/0.42.0/libbluray-j2se-1.5.1.jar",
            b"jar",
        );
        root.write(
            "local/Blushift/deps/mpv/0.42.0/libbluray-awt-j2se-1.5.1.jar",
            b"jar",
        );

        let report = probe(&env);
        assert_eq!(report.result.state, ProbeState::Ok, "{:?}", report.result);
        assert_eq!(report.result.version.as_deref(), Some("0.42.0"));
        assert_eq!(
            report.result.path,
            Some(root.path().join("local/Blushift/deps/mpv/0.42.0/mpv.exe"))
        );
        assert_eq!(report.jars.state, ProbeState::Ok);
        assert_eq!(report.jars.version.as_deref(), Some(JAR_VERSION));
    }

    #[test]
    fn old_version_is_outdated_and_partial_jars_warn() {
        let root = TempDir::new("mpv-outdated");
        let env = ProbeEnv::for_test(root.path());
        root.write("local/Blushift/deps/mpv/0.41.0/mpv.exe", b"stub");
        root.write(
            "local/Blushift/deps/mpv/0.41.0/libbluray-j2se-1.5.1.jar",
            b"jar",
        );

        let report = probe(&env);
        assert_eq!(report.result.state, ProbeState::Outdated);
        assert_eq!(report.jars.state, ProbeState::Warn);
        assert!(report.jars.detail.contains(AWT_JAR));
    }

    #[test]
    fn path_mpv_without_version_dir_is_warn() {
        let root = TempDir::new("mpv-path-warn");
        let env = ProbeEnv::for_test(root.path());
        root.write("pathbin/mpv.exe", b"stub");

        let report = probe(&env);
        assert_eq!(report.result.state, ProbeState::Warn);
        assert_eq!(report.result.version, None);
        assert!(report.result.detail.contains("PATH"));
    }

    #[test]
    fn version_probe_failure_degrades_to_warn_without_panic() {
        let root = TempDir::new("mpv-probe-fail");
        let mut env = ProbeEnv::for_test(root.path());
        // 允许版本探测，但文件是空壳 → 启动失败，应降级为 Warn 而不是崩溃。
        env.allow_version_probe = true;
        root.write("local/Blushift/deps/mpv/0.42.0/mpv.exe", b"");
        let report = probe(&env);
        assert!(
            matches!(report.result.state, ProbeState::Warn),
            "{:?}",
            report.result
        );
        assert!(report.result.detail.contains("mpv --version"));
    }

    #[test]
    fn read_mpv_version_on_missing_path_is_err() {
        let root = TempDir::new("mpv-read-missing");
        let missing = root.path().join("no-such-mpv.exe");
        let error = read_mpv_version(&missing).unwrap_err();
        assert!(error.contains("启动失败"), "{error}");
    }

    /// 写一个「每行 `line`、共 `lines` 行」的大文本 fixture（`cmd /c type` 毫秒级灌满管道）。
    ///
    /// 审查 Minor：大输出回归测试不再用 `cmd.exe for /L` 逐次解释循环（数千次循环在慢机/
    /// 并发/杀软扫描下可能逼近 `VERSION_PROBE_TIMEOUT`），改为预写文件 + `type` 一次性输出。
    fn write_large_output(root: &TempDir, name: &str, line: &str, lines: usize) -> PathBuf {
        let mut content = String::with_capacity((line.len() + 2) * lines);
        for _ in 0..lines {
            content.push_str(line);
            content.push_str("\r\n");
        }
        root.write(name, content.as_bytes())
    }

    /// 把文件路径转成 `cmd.exe /c type <path>` 可用的参数（`type` 与路径分参，交给 Rust 引号处理）。
    fn type_path(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    /// 回归（Blocking ③）：先排空管道再等待退出，`>4 KiB` 输出不会写阻塞/超时。
    ///
    /// 用 `cmd.exe` 的 `type` 输出预写文本作为可控的「输出超过管道缓冲」的替身；不启动 mpv、
    /// 不访问光驱/网络（测试环境仍不执行真实依赖）。
    #[cfg(windows)]
    #[test]
    fn capture_output_drains_more_than_pipe_buffer_without_timeout() {
        let root = TempDir::new("mpv-pipe-buffer");
        let long_line = "x".repeat(120);
        // 200 行 × 122 B ≈ 24 KiB，远超 Windows 匿名管道约 4 KiB 缓冲。
        let fixture = write_large_output(&root, "large-stdout.txt", &long_line, 200);
        let fixture = type_path(&fixture);
        let output = capture_version_output(Path::new("cmd.exe"), &["/c", "type", &fixture])
            .expect("大输出不应超时");
        assert!(
            output.status.success(),
            "status={:?} stderr={:?}",
            output.status,
            output.stderr
        );
        assert!(
            output.stdout.len() > 4 * 1024,
            "应读到大输出: {} 字节",
            output.stdout.len()
        );
        assert_eq!(output.stdout.lines().count(), 200);
    }

    /// 回归（Major）：排空虽持续进行，但内存必须有上限（stdout 保留头部）。
    ///
    /// 用约 200 KiB 的预写文本（≈3 倍上限）一次性灌入管道，毫秒级完成，避免数千次
    /// `cmd.exe` 循环在慢机/并发下逼近 5s 超时（审查 Minor）。
    #[cfg(windows)]
    #[test]
    fn capture_output_keeps_stdout_memory_bounded() {
        let root = TempDir::new("mpv-stdout-head");
        let long_line = "y".repeat(200);
        // 1000 行 × 202 B ≈ 197 KiB > 2 × MAX_CAPTURED_BYTES（触发摊还裁剪 + 最终上限）。
        let fixture = write_large_output(&root, "large-head.txt", &long_line, 1_000);
        let fixture = type_path(&fixture);
        let output = capture_version_output(Path::new("cmd.exe"), &["/c", "type", &fixture])
            .expect("大输出不应超时");
        assert!(
            output.status.success(),
            "status={:?} stderr={:?}",
            output.status,
            output.stderr
        );
        assert!(
            output.stdout.len() > 4 * 1024,
            "应读到输出头部: {} 字节",
            output.stdout.len()
        );
        assert!(
            output.stdout.len() <= MAX_CAPTURED_BYTES,
            "stdout 必须被上限截断: {} 字节",
            output.stdout.len()
        );
        assert!(
            output.stdout.starts_with(&long_line),
            "stdout 保留头部（版本行在最前）"
        );
    }

    /// 回归（Major）：stderr 保留尾部（错误信息在最后），同样受内存上限约束。
    ///
    /// 同上一个测试：预写 ~244 KiB 文本并用 `1>&2` 重定向到 stderr，毫秒级完成（审查 Minor）。
    #[cfg(windows)]
    #[test]
    fn capture_output_keeps_stderr_tail_within_limit() {
        let root = TempDir::new("mpv-stderr-tail");
        let line = "e".repeat(120);
        let fixture = write_large_output(&root, "large-stderr.txt", &line, 2_000);
        let fixture = type_path(&fixture);
        let output =
            capture_version_output(Path::new("cmd.exe"), &["/c", "type", &fixture, "1>&2"])
                .expect("大量 stderr 不应超时");
        assert!(
            output.status.success(),
            "status={:?} stderr={:?}",
            output.status,
            output.stderr
        );
        assert!(
            output.stderr.len() > 4 * 1024,
            "应读到 stderr: {} 字节",
            output.stderr.len()
        );
        assert!(
            output.stderr.len() <= MAX_CAPTURED_BYTES,
            "stderr 必须被上限截断: {} 字节",
            output.stderr.len()
        );
        assert!(
            output.stderr.trim_end().ends_with(&line),
            "stderr 保留尾部（错误信息在最后）"
        );
    }

    /// 回归（Nit）：`first_line_or_placeholder` 必须跳过前导空行；全空输出给占位符。
    #[test]
    fn first_line_or_placeholder_skips_leading_blank_lines() {
        assert_eq!(
            first_line_or_placeholder("mpv 0.42.0 Copyright\nbuilt on"),
            "mpv 0.42.0 Copyright"
        );
        assert_eq!(
            first_line_or_placeholder("\n\n  mpv 0.42.0\n"),
            "mpv 0.42.0"
        );
        assert_eq!(first_line_or_placeholder(""), "(空输出)");
        assert_eq!(first_line_or_placeholder("  \n\t\n"), "(空输出)");
    }

    /// 回归（Major）：进程已退出但管道未关闭（孙进程继承写端）时必须超时返回错误，不能永久阻塞。
    #[test]
    fn receive_drain_times_out_when_pipe_stays_open() {
        /// 模拟「管道迟迟不关闭」：先睡一会儿再返回 EOF。
        struct SlowEofPipe {
            delay: Duration,
        }

        impl Read for SlowEofPipe {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(self.delay);
                Ok(0)
            }
        }

        let receiver = drain_pipe(
            Some(SlowEofPipe {
                delay: Duration::from_millis(300),
            }),
            DrainPolicy::KeepHead,
        )
        .expect("应能创建排空线程");
        let error = receive_drain(receiver, Instant::now() + Duration::from_millis(50))
            .expect_err("管道未关闭必须超时");
        assert!(error.contains("超时"), "{error}");
    }

    #[test]
    fn drain_policy_keeps_head_and_tail_within_limit() {
        // 纯函数级验证：头部策略只留前 N 字节，尾部策略只留最后 N 字节。
        let mut head = Vec::new();
        for _ in 0..1000 {
            keep_bytes(&mut head, &[b'h'; 1024], DrainPolicy::KeepHead);
        }
        assert_eq!(head.len(), MAX_CAPTURED_BYTES);
        assert!(head.iter().all(|byte| *byte == b'h'));

        let mut tail = Vec::new();
        // 50 000 × 4 B = 200 KiB > 64 KiB 上限，强制走尾部裁剪。
        for index in 0..50_000u32 {
            keep_bytes(&mut tail, &index.to_le_bytes(), DrainPolicy::KeepTail);
        }
        let mut finalized = tail;
        if finalized.len() > MAX_CAPTURED_BYTES {
            let excess = finalized.len() - MAX_CAPTURED_BYTES;
            finalized.drain(..excess);
        }
        assert_eq!(finalized.len(), MAX_CAPTURED_BYTES);
        // 尾部保留的是最后写入的字节（最后一个 u32 index）。
        let last_index = u32::from_le_bytes(finalized[finalized.len() - 4..].try_into().unwrap());
        assert_eq!(last_index, 49_999);
    }

    /// 回归（Minor）：非 UTF-8 解码必须确定性，不能依赖宿主代码页。
    #[test]
    fn decode_output_replaces_invalid_utf8_without_losing_ascii() {
        // 原始非法 UTF-8 字节（GBK `©` / 中文的尾部字节），与宿主代码页无关。
        let raw = b"mpv 0.42.0 \xa9\r\n\xd6\xd0";
        let text = decode_output(raw);
        assert_eq!(
            version::parse_mpv_version(&text),
            Some("0.42.0".to_string()),
            "text={text:?}"
        );
        assert!(
            text.contains('\u{FFFD}'),
            "非法 UTF-8 应保留替换字符: {text:?}"
        );
    }

    /// 回归（Minor）：真实管道里的非 UTF-8 字节（`cmd /c type` 原样输出文件字节）也不得丢失。
    #[cfg(windows)]
    #[test]
    fn capture_output_preserves_non_utf8_pipe_bytes() {
        let root = TempDir::new("mpv-raw-bytes");
        let fixture = root.write(
            "raw-version.txt",
            b"mpv 0.42.0 \xa9 \xd6\xd0\r\nbuilt on Nov 20 2025\r\n",
        );
        let fixture_text = fixture.to_string_lossy().into_owned();
        let output = capture_version_output(Path::new("cmd.exe"), &["/c", "type", &fixture_text])
            .expect("type 应成功结束");
        assert!(output.status.success());
        assert_eq!(
            version::parse_mpv_version(&output.stdout),
            Some("0.42.0".to_string()),
            "stdout={:?}",
            output.stdout
        );
        assert!(
            output.stdout.contains('\u{FFFD}'),
            "非 UTF-8 字节必须按替换字符保留: {:?}",
            output.stdout
        );
        assert!(
            output.stdout.contains("built on"),
            "非 UTF-8 之后的输出不得被丢弃: {:?}",
            output.stdout
        );
    }

    /// Nit：明确非 x64 的 mpv.exe 必须给架构警告（即使版本目录名是 0.42.0）。
    #[test]
    fn x86_mpv_exe_warns_about_architecture() {
        let root = TempDir::new("mpv-x86-arch");
        let env = ProbeEnv::for_test(root.path());
        root.write(
            "local/Blushift/deps/mpv/0.42.0/mpv.exe",
            &fake_pe(MACHINE_X86),
        );

        let report = probe(&env);
        assert_eq!(report.result.state, ProbeState::Warn, "{:?}", report.result);
        assert!(
            report.result.detail.contains("32 位 x86"),
            "{}",
            report.result.detail
        );
    }
}

/// Linux 专属：无 `.exe` 后缀的系统 mpv 发现；ELF 不做 Windows PE 架构校验。
#[cfg(all(test, not(windows)))]
mod linux_tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    #[test]
    fn linux_mpv_uses_no_exe_suffix_and_skips_pe_arch_validation() {
        assert_eq!(MPV_EXE, "mpv");
        let root = TempDir::new("mpv-linux-elf");
        let env = ProbeEnv::for_test(root.path());
        // ELF 头占位：若错误地按 PE 解析会得到「非 PE/架构不明」，Linux 分支必须完全跳过。
        root.write("pathbin/mpv", b"\x7fELF\x02\x01\x01-stub");

        let location = locate(&env).expect("Linux PATH 中的 mpv 应被发现");
        assert_eq!(location.source, MpvSource::Path);
        assert_eq!(location.exe, root.path().join("pathbin").join("mpv"));

        let report = probe(&env);
        assert_eq!(report.result.path.as_deref(), Some(location.exe.as_path()));
        assert!(
            !report.result.detail.contains("PE"),
            "Linux 不得套用 Windows PE 架构校验：{}",
            report.result.detail
        );
        assert!(
            !report.result.detail.contains("x64 mpv"),
            "Linux ELF 不应报 Windows PE 架构警告：{}",
            report.result.detail
        );
    }
}
