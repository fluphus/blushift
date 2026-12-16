//! cyanrip 抓轨后端（CD 后端一期）：把 `cyanrip.exe` 当**独立外部进程**调用。
//!
//! ## 一期定位
//!
//! 许可上只以独立可执行文件分发/调用（不链接、不随包静默捆绑）；Rust 侧负责
//! TOC/偏移/AR 校验/CUE/log/UI。本文件实现 [`RippingBackend`] 的 cyanrip 适配：
//! 命令构造 → 进程/进度/取消 → 退出码与 stdout/stderr 错误映射 → 输出产物发现 →
//! RIFF/WAVE PCM 回读 → [`CapturedDisc`]。
//!
//! 单次读盘语义：cyanrip 只读一次盘并把音频写成每轨 FLAC（临时目录）；cyanrip
//! 退出后本后端用 bundled `flac.exe` 把每轨 FLAC 解码成 WAV，再把 WAV 的 PCM
//! 读回内存并**删除临时目录**，上层（分轨/整轨 FLAC、CUE、AR/CTDB 校验）全部
//! 从这份内存 PCM 派生，不再读盘。
//!
//! ## 命令构造（参数依据：cyanrip master `README.md` + `src/cyanrip_main.c`）
//!
//! | 参数 | 值 | 依据 |
//! |---|---|---|
//! | `-d` | 调用方传入的 `drive` | `-d <path or name>`；**必须**用调用方探测到的设备，不自省盘符 |
//! | `-s` | `settings.read_offset` | **总是传**（含 `-s 0`）：cyanrip 在未显式给 `-s` 时会报 `Offset is unset!` 并退出 1（`main()` 有 `offset_set` 检查） |
//! | `-P` | `settings.paranoia_level`（0..=3） | README「Paranoia level」，>3 返回 `NotSupported` |
//! | `-r` | `settings.max_retries` | 「retry a frame/ripping if it fails」，默认 10。**R96 语义修正**：不是 SCSI 单命令重试次数，而是 libcdio-paranoia 的「连续无进展验证轮次」上限（检查发生在 `retry_count % 5 == 0`，实际粒度 5 的倍数）；cyanrip 同时用它限制 `-Z` 的总重复轮数 |
//! | `-Z` | `settings.repeat_rips`（`0` 或 `2..=5`；`0` = 关闭） | R96：`-Z N` = 整轨重复抓取直到连续 N 次 EAC CRC 一致（0.9.2+；当前 v0.9.3.1 支持）；`<2` 时不传（关闭）。**R225：`0` = 显式禁用多遍重复读（单遍校验，适配无法多读的 USB 光驱；产品层拒绝 `1`）** |
//! | `-S` | `settings.read_speed`（`Some` 时） | `-S N` = 设置驱动读速度（R96：README「Sets the drive speed if possible」）；只在重抓轮降速时传，首轮不传（驱动默认） |
//! | `-O` | `settings.overread_leadin_leadout` | 允许 overread lead-in/out |
//! | `-l` | 仅当 TOC 存在数据轨（混合盘） | 只抓音频轨：`cyanrip -l <列表>` 选择轨道；纯 Audio CD 不传。数据轨由 Rust 侧 TOC 校验拒绝/过滤，**cyanrip 0.9.3.1 没有 `-X` 选项**（R80 真机修） |
//! | `-p 1=track` | 仅当 `capture_htoa` 且 TOC 有 HTOA 候选 | 把 Track 01 pregap 拆成独立 track 0 文件（README「Splitting off track 1's pregap… gives it its own file as track 0」） |
//! | `-N -A -U -G -K` | 恒定 | 关闭网络元数据/在线校验：`-N` MusicBrainz、`-A` AccurateRip、`-U` Cover Art DB、`-G` 封面嵌入、`-K` ReplayGain（省内存）。元数据/AR 全部由 Rust 侧负责。**cyanrip 0.9.3.1 没有 `-B`（AcoustID）选项**（R80 真机修） |
//! | `-W` | 恒定 | 关闭 cyanrip 自动去加重：保留原始 PCM（AccurateRip/CTDB 校验必须按原始音频；去加重由 Rust 侧按 `pre_emphasis_tracks` 决定） |
//! | `-o` | `flac` | cyanrip 0.9.3（063d848）的 `-o` 只支持 `flac/opus/mp3/vorbis/aac/alac`，**不支持 `wav`**（`-o wav` → `Invalid format "wav"` 退出 1，R83 真机 Audio CD 暴露）；FLAC 由本后端用 bundled `flac.exe -d -f -s -o <wav> <flac>` 逐轨解码回 16-bit LE stereo 44.1 kHz WAV 后回读 PCM |
//! | `-D` `-F` `-L` `-M` | `pcm` / `{track}` / `cyanrip` / `cyanrip` | 固定目录与文件名，产物可预测（[[`PCM_DIR_NAME`]] 等常量） |
//!
//! ## FLAC → WAV 解码（R83）
//!
//! cyanrip 0.9.3（063d848）的 `-o` **只支持** `flac/opus/mp3/vorbis/aac/alac`，
//! 不支持 `wav/pcm/wave/raw`；R80 真机验收时后端仍假设 WAV 可用，于是 `-o wav`
//! 直接以 `Invalid format "wav"` 退出 1，整盘抓轨失败。因此本后端固定 `-o flac`，
//! 并在 cyanrip 退出码 0 且 stdout 无读错误后增加一步**本地解码**：
//!
//! 1. `discover_products(pcm_dir)` 找出 `pcm/*.flac`（`-F {track}`；HTOA 为 `0.flac`）；
//! 2. 逐轨执行 bundled `flac.exe -d -f -s -o <同目录同名>.wav <flac>`；
//! 3. 用 [`wav_pcm_from_file`] 回读 WAV 的 `data` chunk，按 TOC 帧数×2352 严格校验
//!    长度；**不二次读盘**（整轨/分轨/AR/CTDB 全部来自这份内存 PCM）。
//!
//! `flac.exe` 路径解析（见 [`resolve_default_flac_executable`]）：显式注入
//! [`CyanripBackend::with_flac_executable`] → `BLUSHIFT_FLAC_EXE` → 用户态 deps 根
//! → 便携 `<exe>\data\deps`。找不到 flac 时在**启动 cyanrip 之前**返回带安装指引的
//! `Internal` 错误（不白读整盘）；解码失败映射为 `Internal`（含 flac.exe 退出码与
//! stderr 尾部），WAV 解析/长度不符仍映射 `ReadError`。
//!
//! 解码步骤通过 [`FlacToWavDecoder`] 注入：生产 = [`FlacExecutableDecoder`]（真实
//! `flac.exe`），单测 = fake 解码器（不依赖真实 FLAC 文件、不运行外部程序）。
//!
//! 未映射/不支持的字段：
//! `ReadSettings::c2_pointers`（cyanrip 无 C2 开关，完全交给 cd-paranoia/驱动）、
//! `ReadSettings::fill_missing_with_silence`（cyanrip 恒以静音补失败扇区）、
//! `ReadSettings::max_retries` 的精确语义（见上表 R96 修正：它是 paranoia 验证轮次上限，
//! 不是 SCSI 重试次数）。R96 起 `repeat_rips`（`-Z`）与 `read_speed`（`-S`）已映射；
//! 仍没有超时字段。
//!
//! ## 进度解析与取消
//!
//! cyanrip 无 JSON/IPC，进度只有 stdout 的 `\r` 刷新行（见 `cd::cyanrip_parse`
//! 模块文档）；本后端用独立读线程解析 stdout，主线程每 50 ms 轮询事件/子进程
//! 状态，并在同一轮询里检查 `is_cancelled`；取消时**有界** kill + 回收
//! （[`kill_child_bounded`]；D-state 进程绝不无界 `wait()`），返回
//! [`BackendErrorKind::Cancelled`]。
//!
//! **stdout 提前断开**（子进程关闭管道、读线程异常退出）不会退回无界
//! `child.wait()`：轮询循环把 `stdout_open` 置 `false` 后继续每 50 ms
//! `try_wait()` + 检查取消，因此取消契约仍然有效，不会永久挂死抓轨线程。
//!
//! ## R134：读盘停滞检测与有界恢复（盘尾 `-O` overread 忙等）
//!
//! 真机复现：`-s 667 -O` 抓最后一轨时 cyanrip 停在 16692/16761 帧（末尾 ~69 帧），
//! `errors 0`、CPU 100%、无 I/O、无 stdout 输出；libcdio-paranoia/驱动在 lead-out
//! 读取上忙等（cyanrip README 对 `-O` 明确写 “may freeze if unsupported by drive”；
//! 上游 issue #63/#97/#169 同源，维护者亦表示只能“检测”）。因此本后端在主轮询里
//! 维护 [`StallWatchdog`]：**原始进度/重复校验签名变化才算活动**（R227，见下），
//! `ReadStallPolicy::stall_timeout`（默认 120s，
//! `BLUSHIFT_CD_STALL_TIMEOUT_SECS` 可覆盖）内**没有任何新原始输出**且进程仍活 →
//! 判定停滞。
//!
//! R227：`-Z` 多遍重读同一轨时 cyanrip 的 percent 会从 100% 回到 0% 再爬升，
//! `RepeatCheck` 的 matches/CRC 也会推进；编排层为 UI 单调性把每轨帧数钳制在
//! 历史最大值，导致 `RipProgress` 数值在重复读期间不再变化。看门狗因此按**原始
//! stdout 进度/重复校验签名**判活动：只有签名真正变化才刷新活动时间（`-Z` 重读
//! 永远有真实变化，不会被误杀）；同一行被卡死进程反复原样打印**不再**刷新活动
//! 时间，仍能在 `stall_timeout` 内捕获。真实 `-O` lead-out 忙等完全不产生进度
//! 行，同样会被捕获；归一化 `RipProgress` 仅用于保留最后一条有意义的进度。
//!
//! 硬超时之前还会按 `stall_timeout` 的 1/4（封顶 30s、至少 50ms）开始发
//! `stall_seconds` 心跳（最多每 `stall_timeout/24`、封顶 5s、至少 50ms 一次），
//! 让 `cd_job_status`/UI 在等待期间就能看到停滞秒数增长，而不是直到硬超时才报。
//!
//! 停滞处理**有界**：`kill_child_bounded()`（kill + ≤5s 有界回收，未确认则如实标注）
//! → 若策略允许且首轮用了 `-O`（R226 起默认不传 `-O`，仅显式开启时可能），则以
//! 「关闭 `-O`」重试**一次**（末轨末尾 |offset| samples 以静音补齐，EAC 默认行为）；
//! 恢复成功把 [`ReadStallRecovery`] 挂到 `CapturedDisc` 上由编排层写 warning/log/DTO
//! （绝不静默成功），两轮都失败则返回 `BackendErrorKind::ReadStall`（编排层 →
//! `CD_READ_STALL`、不生成成功清单）。
//! 另设单次读盘总时长上限（默认 6h，`BLUSHIFT_CD_READ_TOTAL_TIMEOUT_SECS` 可覆盖）
//! 兜底“有进度但极慢”的无界等待。
//!
//! ## 错误映射（退出码）
//!
//! cyanrip 以 `!!total_error_count` 作为退出码，`SKIP` 等 paranoia 回调独立计数。
//! 非 0 一律映射为错误，附 stdout 诊断行、stderr 尾部与汇总计数。已知前缀按
//! `DeviceBusy > Metadata > Internal(-s 契约) > Io > ReadError` 的**显式优先级**
//! 归类（不是行出现顺序）。**退出码为 0 时也要核验 stdout 报告的错误**：若出现
//! `Frame read failed` / `Ripping errors: N>0` / 某轨 `with errors` / 正数 `SKIP`，
//! 或 `-P 0/1` 下出现正数 `READERR`，按 `ReadError` 拒绝该次产物。缺少结尾
//! `Ripping errors` 汇总时也不能把未收到的计数当成零。
//! 已知限制：音频轨的 `Frame read failed!` 不带 LSN，无法填
//! [`TrackReadError::sector_lba`]，所以一期把错误整体映射成 `BackendError`，
//! 不返回「带错误的 `CapturedDisc`」。
//!
//! R103：错误消息额外附带**按读盘进度估算**的每轨错误位置（`errors - N` 首次
//! 出现时的已读帧数 → 绝对 LBA，±1 帧量级；见 [`ESTIMATED_ERROR_POSITION_MARKER`]）。
//! 这不是精确扇区号，编排层展示时必须保留「估算」措辞；同时新增 cyanrip `-Z`
//! 整轨重复读取（test&copy 多读）CRC 一致性观测，写入
//! [`CapturedTrack::read_verification`]（不改 R95 的整盘重抓语义）。
//!
//! ## 进程启动策略（不经过 shell）
//!
//! 生产构建只接受 `.exe` 并直接 `CreateProcess`（`Command::new`），**拒绝**
//! `.cmd`/`.bat` 等经 shell 解释的路径（避免 BatBadBut 元字符注入与引号语义）；
//! 只有 `#[cfg(test)]` 的单元测试允许把假 `cyanrip.cmd` 交给 `cmd.exe /C`。
//!
//! ## 真实运行测试
//!
//! 单测全部使用临时目录里的假 `cyanrip.cmd` + fake 解码器（不运行真实
//! cyanrip/flac.exe、不访问光驱、不联网；`.cmd` 包装只在测试构建启用）；
//! 真实进程测试是 `#[ignore]`：cyanrip 真机冒烟由
//! `BLUSHIFT_CYANRIP_EXE` / `BLUSHIFT_CD_DRIVE` / `BLUSHIFT_CD_TOC`（+ 可选
//! `BLUSHIFT_FLAC_EXE`，解码 FLAC 产物用）门禁；flac.exe 编解码回归由
//! `BLUSHIFT_FLAC_EXE` 门禁。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::cd::backend::{
    BackendError, BackendErrorKind, CapturedDisc, CapturedTrack, ReadFailure, ReadSettings,
    ReadStall, ReadStallFallback, ReadStallPolicy, ReadStallRecovery, RepeatReadVerification,
    RipProgress, RippingBackend,
};
use crate::cd::cyanrip_output::{
    BYTES_PER_SECTOR, CyanripProduct, ProductKind, discover_products, wav_pcm_from_file,
};
use crate::cd::cyanrip_parse::{
    CyanripEvent, CyanripStdoutParser, DiagnosticLevel, DiagnosticLine, PreemphasisKind,
    RepeatRipCheck, RepeatRipKind, TrackProgress,
};
use crate::cd::toc::{SESSION_GAP_FRAMES, Toc};

/// cyanrip 支持的 paranoia 级别上限（README：`-P 0..3`，`3`/`max` 等价）。
pub const CYANRIP_MAX_PARANOIA_LEVEL: u8 = 3;
/// cyanrip `-Z` 重复校验次数允许下限（R95/R96：2 = 至少两次 EAC CRC 一致）。
///
/// R225：产品层另外接受 `repeat_rips = 0`（显式禁用 `-Z`、单遍读取），`1` 仍非法；
/// 本后端按 `< CYANRIP_MIN_REPEAT_RIPS` 一律不传 `-Z`。
pub const CYANRIP_MIN_REPEAT_RIPS: u8 = 2;
/// cyanrip `-Z` 重复校验次数允许上限（避免坏盘时间不可控地暴涨）。
pub const CYANRIP_MAX_REPEAT_RIPS: u8 = 5;
/// cyanrip `-S` 读速度上限（CD 读速；更高值会被驱动钳制，这里只做安全兜底）。
pub const CYANRIP_MAX_READ_SPEED: u16 = 72;

/// 音频输出目录名（相对抓轨工作目录；`-D pcm`）。
pub const PCM_DIR_NAME: &str = "pcm";
/// 固定日志文件名（无扩展名；cyanrip 附加 `.log`）。
pub const LOG_NAME: &str = "cyanrip";
/// 固定 CUE 文件名（无扩展名；cyanrip 附加 `.cue`）。
pub const CUE_NAME: &str = "cyanrip";
/// 固定轨道文件名方案（`-F`）：只输出前导数字，产物发现据此解析轨道号。
pub const TRACK_NAME_SCHEME: &str = "{track}";

/// 轮询间隔：取消响应延迟上限（同时决定进度回调的最大批处理延迟）。
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// R134：停滞 kill 后等待进程退出的上限（有界回收；超时则如实标注 kill 未确认）。
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(5);
/// 子进程退出后等待读线程收尾的上限（防止子进程 grandchild 持有管道时永久挂起）。
const READER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
/// 收集诊断行上限（超长损坏盘的 `Frame read failed!` 会刷屏）。
const MAX_DIAGNOSTICS: usize = 64;
/// 默认临时目录分配的最大尝试次数（PID 复用/残留目录冲突时递增序号重试）。
const MAX_SCRATCH_ATTEMPTS: u32 = 32;
/// 读失败 LSN 最多记录条数（仅数据轨能给出 LSN；混合盘通过 `-l` 只抓音频轨，通常为空）。
const MAX_READ_FAILURE_LSNS: usize = 16;
/// R103：每轨「按进度估算的错误位置」最多记录条数（错误消息/日志有界）。
const MAX_ESTIMATED_ERROR_LBAS: usize = 8;
/// stderr 尾部保留上限。
const STDERR_TAIL_LIMIT: usize = 64 * 1024;
/// 错误消息里单行/整体截断上限。
const MESSAGE_LINE_LIMIT: usize = 400;
const MESSAGE_STDERR_LIMIT: usize = 400;
/// 错误消息里附带的 stderr 尾部行数（取**最后**几行，最接近真实失败点）。
const MESSAGE_STDERR_LINES: usize = 3;

/// cyanrip 输出编码。
///
/// cyanrip 0.9.3（063d848）的 `-o` **只支持** `flac/opus/mp3/vorbis/aac/alac`，
/// **不支持** `wav/pcm/wave/raw`（`-o wav` → `Invalid format "wav"` 退出 1）。
/// 因此 trait 的「单次读盘 → 内存 PCM」路径固定用 [`CyanripFormat::Flac`]：
/// cyanrip 写 `pcm/*.flac`，本后端再用 bundled `flac.exe` 解码回 WAV 并回读 PCM。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CyanripFormat {
    /// FLAC（cyanrip `-o flac`；随后本地解码为 WAV 供回读 PCM）。
    Flac,
}

impl CyanripFormat {
    /// cyanrip `-o` 参数值。
    pub fn as_arg(self) -> &'static str {
        match self {
            CyanripFormat::Flac => "flac",
        }
    }

    /// 产物文件扩展名（不含点）。
    pub fn extension(self) -> &'static str {
        self.as_arg()
    }
}

/// 一次 cyanrip 调用的完整描述（纯数据，可直接断言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CyanripInvocation {
    /// 可执行文件路径（调用方/依赖部署给出的 `.exe`；测试替身为假 `.cmd`）。
    ///
    /// 真正的启动方式由 [`command_for`]/[`build_command`] 决定：生产构建直接
    /// `CreateProcess` 并拒绝 shell 脚本，测试构建才允许 `.cmd` → `cmd.exe /C`。
    pub program: PathBuf,
    /// 参数列表（顺序稳定，测试逐项断言）。
    pub args: Vec<String>,
    /// 子进程工作目录（= 临时抓轨根目录，真正产物在其下 `pcm/`）。
    pub working_dir: PathBuf,
    /// WAV/FLAC 产物目录（`working_dir/pcm`）。cyanrip `-o flac` 先写 `*.flac`，
    /// 后端随后在同目录解码出 `*.wav` 供回读 PCM。
    pub pcm_dir: PathBuf,
    /// 输出编码。
    pub format: CyanripFormat,
}

/// R125：cyanrip 子进程的自有子进程登记信息（drive/kind/jobId；供 preflight 按盘清理/诊断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedChildTarget {
    /// 目标光驱（可映射时；`None` = 不登记，避免误归属）。
    pub drive: Option<char>,
    /// 操作类型（抓取 = `CdRip`；读偏移校准 = `CdCalibration`）。
    pub kind: crate::child_registry::ChildKind,
    /// 抓轨/校准任务 id（诊断用）。
    pub job_id: Option<String>,
}

/// cyanrip 抓轨后端。
///
/// `executable` 由依赖管理模块部署/校验；`scratch_root` 是**本次抓轨独占**的
/// 临时目录（测试可注入；默认在系统临时目录下按 pid+序号生成，`read_disc`
/// 返回前删除）。cyanrip 产物为 FLAC，回读 PCM 前需要 bundled `flac.exe` 解码
/// （见模块文档「FLAC → WAV 解码」）。
///
/// R94：`track_selection` 非空时只抓取指定轨道（cyanrip `-l <列表>`），供
/// **读偏移校准**只读 1–2 轨使用；默认 `None` = 正常整盘抓轨。
pub struct CyanripBackend {
    /// cyanrip 可执行文件路径（Windows 常为 `cyanrip.exe`；测试用假 `.cmd`）。
    executable: PathBuf,
    /// 显式指定的 bundled `flac.exe`（cyanrip `-o flac` 产物解码用）；`None` 时
    /// 由 [`resolve_default_flac_executable`] 按 deps/环境变量顺序解析。
    flac_executable: Option<PathBuf>,
    /// 自定义 FLAC→WAV 解码器（单测/集成测试注入；优先于 `flac_executable`）。
    decoder: Option<Box<dyn FlacToWavDecoder>>,
    /// 测试注入的临时根目录；`None` 时每次抓轨在系统临时目录新建。
    scratch_root: Option<PathBuf>,
    /// R94：只抓取这些 TOC 轨道号（`None`/空 = 全盘；校准路径用）。
    track_selection: Option<Vec<u8>>,
    /// R125：cyanrip 子进程登记到 R126 自有子进程注册表的身份（drive/jobId）。
    owned_child: Option<OwnedChildTarget>,
}

impl CyanripBackend {
    /// 创建后端。
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            flac_executable: None,
            decoder: None,
            scratch_root: None,
            track_selection: None,
            owned_child: None,
        }
    }

    /// R125：登记 cyanrip 子进程（R126 自有子进程注册表；preflight 按盘清理/诊断用）。
    ///
    /// `drive = None` 时不登记（无法映射光驱 → 宁可不登记，绝不跨盘误归属）。
    pub fn with_owned_child(
        mut self,
        drive: Option<char>,
        kind: crate::child_registry::ChildKind,
        job_id: Option<String>,
    ) -> Self {
        self.owned_child = drive.map(|drive| OwnedChildTarget {
            drive: Some(drive),
            kind,
            job_id,
        });
        self
    }

    /// R94：只抓指定 TOC 轨道号（校准向导用；`-l <列表>`）。
    ///
    /// 空列表等价于 `None`（全盘）。非法轨道号/重复项在启动前由
    /// [`validate_track_selection`] 拒绝（不启动 cyanrip、不创建临时目录）。
    pub fn with_track_selection(mut self, tracks: Vec<u8>) -> Self {
        let mut sorted = tracks;
        sorted.sort_unstable();
        sorted.dedup();
        self.track_selection = (!sorted.is_empty()).then_some(sorted);
        self
    }

    /// 当前轨道选择（`None` = 全盘；测试/诊断用）。
    pub fn track_selection(&self) -> Option<&[u8]> {
        self.track_selection.as_deref()
    }

    /// 指定抓轨临时根目录（**由后端独占并在 `read_disc` 返回前递归删除**；
    /// 主要给集成测试用，便于断言清理行为）。
    pub fn with_scratch_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.scratch_root = Some(root.into());
        self
    }

    /// 显式指定 bundled `flac.exe`（cyanrip `-o flac` 产物解码回 WAV 用）。
    ///
    /// 生产命令层已解析过 flac 路径，可在此注入避免重复解析；不注入时按
    /// [`resolve_default_flac_executable`] 的 deps/环境变量顺序自动解析。
    pub fn with_flac_executable(mut self, flac: impl Into<PathBuf>) -> Self {
        self.flac_executable = Some(flac.into());
        self
    }

    /// 注入自定义 FLAC→WAV 解码器（单测 fake；生产默认 [`FlacExecutableDecoder`]）。
    pub fn with_decoder(mut self, decoder: Box<dyn FlacToWavDecoder>) -> Self {
        self.decoder = Some(decoder);
        self
    }

    /// cyanrip 可执行文件路径。
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// 解析本次抓轨使用的生产解码器：显式注入的 flac.exe 优先，否则按 deps 顺序解析。
    ///
    /// 找不到/路径不是文件时返回带安装指引的 `Internal` 错误；由 `execute_rip`
    /// 在**启动 cyanrip 之前**调用（缺 flac 不应等整盘读完后才失败）。
    fn production_decoder(&self) -> Result<FlacExecutableDecoder, BackendError> {
        let path = match &self.flac_executable {
            Some(path) => path.clone(),
            None => resolve_default_flac_executable().ok_or_else(|| missing_flac_error(None))?,
        };
        if !path.is_file() {
            return Err(missing_flac_error(Some(&path)));
        }
        Ok(FlacExecutableDecoder::new(path))
    }

    /// 构造一次性抓轨调用（不启动进程、不触碰文件系统，便于单测断言参数）。
    ///
    /// `output_root` 是子进程工作目录（`read_disc` 传临时根目录）；产物写入
    /// `output_root/pcm`。错误：空 `drive`、`paranoia_level > 3` 返回错误。
    pub fn build_invocation(
        &self,
        drive: &str,
        toc: &Toc,
        settings: &ReadSettings,
        output_root: &Path,
        format: CyanripFormat,
    ) -> Result<CyanripInvocation, BackendError> {
        // 契约：drive 必须由调用方探测传入，后端不得自省/猜测盘符。
        if drive.trim().is_empty() {
            return Err(BackendError::new(
                BackendErrorKind::Internal,
                "cyanrip 后端需要非空 drive 参数（必须由调用方探测光驱后传入，不得自省盘符）",
            ));
        }
        if settings.paranoia_level > CYANRIP_MAX_PARANOIA_LEVEL {
            return Err(BackendError::not_supported(format!(
                "cyanrip 仅支持 paranoia 级别 0..={CYANRIP_MAX_PARANOIA_LEVEL}（收到 {}）",
                settings.paranoia_level
            )));
        }
        // R94：显式轨道选择（校准只读 1–2 轨）必须在启动前校验。
        let selection = validate_track_selection(toc, self.track_selection.as_deref())?;
        validate_audio_region(toc, selection.as_deref())?;

        // Linux：cyanrip 的 `-d` 需要 `/dev/srN`（不是 Windows 盘符/槽位字符）；
        // 其它平台原样透传调用方探测到的设备名（后端不自省盘符）。
        let drive_argument = cyanrip_drive_argument(drive);

        let mut args = Vec::new();
        // 设备与读取参数
        args.push("-d".to_string());
        args.push(drive_argument);
        // 必须显式传 -s（含 0）：cyanrip 未给 -s 时会以 "Offset is unset!" 退出 1。
        args.push("-s".to_string());
        args.push(settings.read_offset.to_string());
        args.push("-P".to_string());
        args.push(settings.paranoia_level.to_string());
        args.push("-r".to_string());
        // M2/P2-4：`-Z N` 需要至少 N+1 轮验证读取；`-r` 小于 repeat_rips+1 时 cyanrip
        // 会在完成必需的重复读之前中止。这里防御性钳制下限（编排层亦会提升并告警）。
        let effective_max_retries = if settings.repeat_rips >= CYANRIP_MIN_REPEAT_RIPS {
            settings
                .max_retries
                .max(u32::from(settings.repeat_rips).saturating_add(1))
        } else {
            settings.max_retries
        };
        args.push(effective_max_retries.to_string());
        // R96：整轨重复抓取直到连续 N 次 EAC CRC 一致（-Z；<2 = 关闭，不传选项）。
        if settings.repeat_rips >= CYANRIP_MIN_REPEAT_RIPS {
            args.push("-Z".to_string());
            args.push(
                settings
                    .repeat_rips
                    .min(CYANRIP_MAX_REPEAT_RIPS)
                    .to_string(),
            );
        }
        // R96：重抓轮降速（-S；首轮 None = 驱动默认/最大速度）。
        if let Some(speed) = settings.read_speed {
            args.push("-S".to_string());
            args.push(speed.clamp(1, CYANRIP_MAX_READ_SPEED).to_string());
        }
        if settings.overread_leadin_leadout {
            args.push("-O".to_string());
        }
        // R94：显式轨道选择优先（校准只读 1–2 轨）；否则保持原整盘/混合盘语义。
        if let Some(selection) = &selection {
            let list = selection
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(",");
            args.push("-l".to_string());
            args.push(list);
        } else if toc.data_track_count() > 0 {
            // 混合盘（含数据轨）只抓音频轨：cyanrip 0.9.3.1 没有 `-X`（数据轨不抓）选项，
            // 用 `-l <音频轨列表>` 选择轨道；纯 Audio CD 不传，避免影响 HTOA track 0。
            //
            // M6②：混合模式显式 `-l` 会排除 HTOA Track 0；有真实候选时必须把
            // `0` 一并列入，否则 `-p 1=track` 生成了 track 0 却不会被抓取。
            let mut numbers: Vec<String> = Vec::new();
            if settings.capture_htoa && toc.htoa_candidate().is_some() {
                numbers.push("0".to_string());
            }
            numbers.extend(toc.audio_tracks().map(|track| track.number.to_string()));
            let audio_list = numbers.join(",");
            if !audio_list.is_empty() {
                args.push("-l".to_string());
                args.push(audio_list);
            }
        }
        // HTOA：把 Track 01 pregap 拆成独立 track 0 文件。
        if settings.capture_htoa && toc.htoa_candidate().is_some() {
            args.push("-p".to_string());
            args.push("1=track".to_string());
        }
        // 关闭网络元数据/在线校验/附带处理：由 Rust 编排层统一负责。
        // 注意：cyanrip 0.9.3.1 的帮助里没有 `-B`，传了会直接 `unknown option -- B`。
        for flag in ["-N", "-A", "-U", "-G", "-K"] {
            args.push(flag.to_string());
        }
        // 保留原始 PCM（不自动去加重）；去加重由 Rust 侧按 pre_emphasis_tracks 决定。
        args.push("-W".to_string());
        // 输出：编码格式 + 固定目录/文件名方案。
        args.push("-o".to_string());
        args.push(format.as_arg().to_string());
        args.push("-D".to_string());
        args.push(PCM_DIR_NAME.to_string());
        args.push("-F".to_string());
        args.push(TRACK_NAME_SCHEME.to_string());
        args.push("-L".to_string());
        args.push(LOG_NAME.to_string());
        args.push("-M".to_string());
        args.push(CUE_NAME.to_string());

        Ok(CyanripInvocation {
            program: self.executable.clone(),
            args,
            working_dir: output_root.to_path_buf(),
            pcm_dir: output_root.join(PCM_DIR_NAME),
            format,
        })
    }

    /// 分配并**独占创建**本次抓轨的临时根目录。
    ///
    /// - 默认目录带 pid + 毫秒时间戳 + 序号，用 `fs::create_dir` **独占创建**；
    ///   遇 `AlreadyExists`（PID 复用/残留）递增序号重试，绝不静默复用崩溃残留
    ///   的旧 `pcm/*.flac`（否则 `discover_products` 会扫到旧产物）。
    /// - 注入的 `scratch_root` 契约上由后端独占：先删除残留再重建，行为与默认
    ///   目录一致（测试断言清理行为用）。
    fn allocate_scratch_root(&self) -> Result<PathBuf, BackendError> {
        static NEXT_SCRATCH: AtomicU64 = AtomicU64::new(0);
        if let Some(root) = &self.scratch_root {
            if root.exists() {
                fs::remove_dir_all(root).map_err(|error| {
                    BackendError::new(
                        BackendErrorKind::Io,
                        format!(
                            "清理 cyanrip 抓轨临时目录失败（{}）：{error}",
                            root.display()
                        ),
                    )
                })?;
            }
            fs::create_dir_all(root).map_err(|error| {
                BackendError::new(
                    BackendErrorKind::Io,
                    format!(
                        "创建 cyanrip 抓轨临时目录失败（{}）：{error}",
                        root.display()
                    ),
                )
            })?;
            return Ok(root.clone());
        }

        let base = std::env::temp_dir();
        let pid = std::process::id();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let mut last_error = None;
        for _ in 0..MAX_SCRATCH_ATTEMPTS {
            let seq = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("blushift-cyanrip-{pid}-{stamp}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(candidate),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    last_error = Some(error);
                }
                Err(error) => {
                    return Err(BackendError::new(
                        BackendErrorKind::Io,
                        format!(
                            "创建 cyanrip 抓轨临时目录失败（{}）：{error}",
                            candidate.display()
                        ),
                    ));
                }
            }
        }
        Err(BackendError::new(
            BackendErrorKind::Io,
            format!(
                "无法分配 cyanrip 抓轨临时目录（{MAX_SCRATCH_ATTEMPTS} 次重试仍冲突）：{}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "原因未知".to_string())
            ),
        ))
    }

    /// 抓轨主流程：建临时目录 → 起进程/收进度 → 校验退出 → 回读 PCM → 清理。
    ///
    /// **R134 有界恢复**：每次尝试独立临时目录（被 kill 的半成品 FLAC 绝不复用）。
    /// 若某次尝试判定「读盘停滞」（`BackendErrorKind::ReadStall`），且策略允许，
    /// 则自动以「关闭 `-O` lead-out overread」重试（次数由
    /// [`ReadStallPolicy::max_recovery_attempts`] 限制）。恢复成功时把
    /// [`ReadStallRecovery`] 挂到 `CapturedDisc` 上，由编排层写 warning/log/DTO，
    /// **绝不静默成功**；恢复仍失败则原样返回 `ReadStall` 错误（不重试、不伪造）。
    ///
    /// 临时目录（WAV/CUE/log）在**所有路径**（成功/失败/取消/恢复）都递归删除；
    /// 成功时 PCM 已复制进内存。
    fn rip_with_callbacks(
        &mut self,
        drive: &str,
        toc: &Toc,
        settings: &ReadSettings,
        progress: &mut dyn FnMut(RipProgress),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<CapturedDisc, BackendError> {
        if !self.executable.is_file() {
            return Err(BackendError::new(
                BackendErrorKind::Io,
                format!("cyanrip 可执行文件不存在：{}", self.executable.display()),
            ));
        }
        // 尝试计划：首轮原参数；允许时追加「关闭 -O」恢复轮（有界，绝无循环）。
        let plans = read_attempt_plans(settings);
        let mut stalls: Vec<ReadStall> = Vec::new();
        let mut last_error: Option<BackendError> = None;
        for (index, plan) in plans.iter().enumerate() {
            if is_cancelled() {
                return Err(BackendError::cancelled());
            }
            let attempt = u8::try_from(index + 1).unwrap_or(u8::MAX);
            // 每次尝试独立临时根目录：上一次被 kill 的残留产物不得被扫描/复用。
            let scratch_root = self.allocate_scratch_root()?;
            let result = self.execute_rip(
                drive,
                toc,
                &plan.settings,
                &scratch_root,
                attempt,
                progress,
                is_cancelled,
            );
            let _ = fs::remove_dir_all(&scratch_root);
            match result {
                Ok(mut disc) => {
                    if let Some(fallback) = plan.fallback {
                        disc.stall_recovery = Some(ReadStallRecovery {
                            stalls: stalls.clone(),
                            fallback,
                            attempts: attempt,
                        });
                    }
                    return Ok(disc);
                }
                Err(error) => {
                    let stall_error = error.kind == BackendErrorKind::ReadStall;
                    if stall_error {
                        if let Some(stall) = error.stall.clone() {
                            stalls.push(stall);
                        }
                    }
                    last_error = Some(error);
                    if !stall_error {
                        return Err(last_error.expect("last_error 已赋值"));
                    }
                    // 还有恢复计划 → 先上报「停滞 + 即将回退」事件再继续；否则如实失败。
                    if let Some(next) = plans.get(index + 1) {
                        if let Some(fallback) = next.fallback {
                            emit_stall_progress(progress, stalls.last(), fallback);
                            continue;
                        }
                    }
                    return Err(last_error.expect("last_error 已赋值"));
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            BackendError::new(
                BackendErrorKind::Internal,
                "cyanrip 读盘尝试计划为空（后端契约异常）",
            )
        }))
    }

    /// 在已分配的临时根目录里跑一次 cyanrip（错误由调用方清理目录后返回）。
    fn execute_rip(
        &self,
        drive: &str,
        toc: &Toc,
        settings: &ReadSettings,
        scratch_root: &Path,
        attempt: u8,
        progress: &mut dyn FnMut(RipProgress),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<CapturedDisc, BackendError> {
        // 临时根目录已由 `allocate_scratch_root` 独占创建（含注入路径），
        // 这里不再 `create_dir_all` 静默复用。
        let invocation =
            self.build_invocation(drive, toc, settings, scratch_root, CyanripFormat::Flac)?;

        // 解码器必须在启动 cyanrip **之前**解析：cyanrip 0.9.3 不支持 `-o wav`，
        // 产物是 FLAC，缺 flac.exe 就要白读整盘 —— 因此先快速失败。
        let production_decoder;
        let decoder: &dyn FlacToWavDecoder = match self.decoder.as_deref() {
            Some(decoder) => decoder,
            None => {
                production_decoder = self.production_decoder()?;
                &production_decoder
            }
        };

        let mut process = RipProcess::spawn(&invocation, toc, self.owned_child.as_ref())?;
        // R134：主轮询循环内带停滞看门狗；停滞时 kill + 有界回收后返回 ReadStall。
        let pump_result = process.pump(&settings.read_stall, attempt, progress, is_cancelled);
        // 无论成功/失败/取消都先有界回收 stderr（诊断信息不丢，进程不残留）。
        let run = process.into_run_output();
        let status = match pump_result {
            Ok(status) => status,
            Err(mut error) => {
                if error.kind == BackendErrorKind::ReadStall {
                    append_stall_diagnostics(&mut error.message, &run);
                }
                return Err(error);
            }
        };

        if !status.success() {
            return Err(classify_exit_failure(status.code(), &run));
        }

        // 产物与重复读 CRC 进入后续校验之前，先检查 cyanrip 和 paranoia 的读错报告。
        if let Some(error) = classify_success_with_reported_errors(&run, settings.paranoia_level) {
            return Err(error);
        }

        // FLAC 扫描限定在 `pcm/`（`-D pcm`），不扫工作目录根，避免 `-L/-M` 或
        // 外部遗留文件被当成轨道产物。
        let products = discover_products(&invocation.pcm_dir).map_err(|error| {
            BackendError::new(
                BackendErrorKind::Io,
                format!(
                    "扫描 cyanrip 产物目录失败（{}）：{error}",
                    invocation.pcm_dir.display()
                ),
            )
        })?;
        // cyanrip `-o flac` → 逐轨本地解码为同目录 WAV → 复用既有 RIFF/PCM 回读
        // 与 TOC 长度校验（不二次读盘）。
        let wav_products = decode_flac_products(decoder, &products, is_cancelled)?;
        build_captured_disc(
            toc,
            settings,
            self.track_selection.as_deref(),
            &wav_products,
            &run,
        )
    }
}

/// R94：校验显式轨道选择（校准路径）。
///
/// 规则：非空、无重复、每个轨道号都是该 TOC 的**音频轨**（数据轨/不存在轨号
/// 拒绝）。返回排序去重后的列表；`None`/空 = 全盘。
fn validate_track_selection(
    toc: &Toc,
    selection: Option<&[u8]>,
) -> Result<Option<Vec<u8>>, BackendError> {
    let Some(selection) = selection else {
        return Ok(None);
    };
    if selection.is_empty() {
        return Ok(None);
    }
    let audio_tracks: BTreeSet<u8> = toc.audio_tracks().map(|track| track.number).collect();
    let mut sorted = selection.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.len() != selection.len() {
        return Err(BackendError::not_supported(
            "cyanrip 轨道选择含重复轨道号（-l 列表必须唯一）",
        ));
    }
    for number in &sorted {
        if !audio_tracks.contains(number) {
            return Err(BackendError::not_supported(format!(
                "cyanrip 轨道选择非法：轨道 {number} 不是该 TOC 的音频轨（校准只允许选择音频轨）"
            )));
        }
    }
    Ok(Some(sorted))
}

/// stock cyanrip 0.9.3.1 对「末音频轨 + 尾随数据轨」盘的读取窗口结论。
///
/// 探测层（`cd_probe_toc`）与后端启动前预检共用本判定，避免命令层复制边界算法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CyanripAudioBoundary {
    /// TOC 没有音频轨（后端预检拒绝）。
    NoAudio,
    /// 无尾随数据轨，或本次选择不含末音频轨：固定读取窗口不构成限制。
    Unconstrained,
    /// 音频区 lead-out 已确认，且与 stock cyanrip 的固定读取窗口一致。
    Compatible,
    /// 缺少音频区 lead-out 证据（Full TOC/0xA2 不可用）。
    MissingLeadout { track_number: u8 },
    /// 音频区 lead-out 已确认，但与 stock cyanrip 的固定读取窗口不一致。
    ReadWindowMismatch {
        track_number: u8,
        leadout_lba: u32,
        backend_leadout: Option<u32>,
    },
}

/// 判定 stock cyanrip 能否按 TOC 读取所选末音频轨（纯函数）。
///
/// 返回 [`CyanripAudioBoundary::MissingLeadout`] /
/// [`CyanripAudioBoundary::ReadWindowMismatch`] 时，正式抓取会在启动子进程前被
/// [`validate_audio_region`] 拒绝；只读探测与较早轨校准不受影响。
pub(crate) fn classify_cyanrip_audio_boundary(
    toc: &Toc,
    selection: Option<&[u8]>,
) -> CyanripAudioBoundary {
    let Some(last_audio) = toc.last_audio_index() else {
        return CyanripAudioBoundary::NoAudio;
    };
    let Some(next_data) = toc.tracks().get(last_audio + 1) else {
        return CyanripAudioBoundary::Unconstrained;
    };
    let number = toc.tracks()[last_audio].number;
    if selection.is_some_and(|tracks| !tracks.contains(&number)) {
        return CyanripAudioBoundary::Unconstrained;
    }
    let Some(leadout) = toc.audio_leadout_lba() else {
        return CyanripAudioBoundary::MissingLeadout {
            track_number: number,
        };
    };
    // libcdio 2.1.0 以「下一轨起点 − 1」为包含式末扇区。cyanrip 0.9.3.1
    // 初始化时固定从末数据轨的前一轨扣 11400 帧，-l 只决定之后读取哪些轨。
    let cyanrip_leadout = if last_audio + 2 == toc.len() {
        next_data.start_lba.checked_sub(SESSION_GAP_FRAMES)
    } else {
        Some(next_data.start_lba)
    };
    if cyanrip_leadout == Some(leadout) {
        CyanripAudioBoundary::Compatible
    } else {
        CyanripAudioBoundary::ReadWindowMismatch {
            track_number: number,
            leadout_lba: leadout,
            backend_leadout: cyanrip_leadout,
        }
    }
}

/// 在启动子进程前确认所选末音频轨的真实边界与 cyanrip 的读取边界一致。
fn validate_audio_region(toc: &Toc, selection: Option<&[u8]>) -> Result<(), BackendError> {
    match classify_cyanrip_audio_boundary(toc, selection) {
        CyanripAudioBoundary::NoAudio => Err(BackendError::not_supported(
            "TOC 没有音频轨，cyanrip 后端没有 PCM 可抓",
        )),
        CyanripAudioBoundary::Unconstrained | CyanripAudioBoundary::Compatible => Ok(()),
        CyanripAudioBoundary::MissingLeadout { track_number } => {
            Err(BackendError::not_supported(format!(
                "TOC 音频区缺少尾随数据轨的会话边界证据，无法确定音频轨 {track_number} 的结束位置"
            )))
        }
        CyanripAudioBoundary::ReadWindowMismatch {
            track_number,
            leadout_lba,
            backend_leadout,
        } => {
            let backend_end = backend_leadout
                .map(|lba| lba.to_string())
                .unwrap_or_else(|| "无有效 LBA".to_string());
            Err(BackendError::not_supported(format!(
                "cyanrip 0.9.3.1 无法按 TOC 读取末音频轨 {track_number}：音频区 lead-out 为 {leadout_lba}，\
                 后端读取边界为 {backend_end}"
            )))
        }
    }
}

impl RippingBackend for CyanripBackend {
    fn name(&self) -> &'static str {
        "cyanrip"
    }

    fn read_disc(
        &mut self,
        drive: &str,
        toc: &Toc,
        settings: &ReadSettings,
        progress: &mut dyn FnMut(RipProgress),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<CapturedDisc, BackendError> {
        // 启动前校验 TOC 音频区与轨道选择（非法 TOC/选择快速失败；paranoia 范围由
        // `build_invocation` 统一校验，不在这里重复）。
        let selection = validate_track_selection(toc, self.track_selection.as_deref())?;
        validate_audio_region(toc, selection.as_deref())?;
        if is_cancelled() {
            return Err(BackendError::cancelled());
        }

        // 主线程轮询 stdout 事件并转发进度；同一循环内检查取消。
        self.rip_with_callbacks(drive, toc, settings, progress, is_cancelled)
    }
}

/// R134：一次读盘尝试的计划（读参数 + 若发生停滞时的回退标记）。
#[derive(Debug, Clone)]
struct ReadAttemptPlan {
    /// 本次尝试实际传给 cyanrip 的读参数。
    settings: ReadSettings,
    /// 本尝试相对首轮采用的恢复手段；首轮为 `None`。
    fallback: Option<ReadStallFallback>,
}

/// R134：根据策略生成有界尝试计划（首轮原参数 + 最多一次「关闭 -O」恢复轮）。
///
/// 恢复轮**只在** `retry_without_overread` 为真、`max_recovery_attempts > 0` 且
/// 首轮确实启用了 `-O` 时追加（overread 已关闭时再“关闭”没有意义，不制造假重试）。
fn read_attempt_plans(settings: &ReadSettings) -> Vec<ReadAttemptPlan> {
    let policy: ReadStallPolicy = settings.read_stall;
    let mut plans = vec![ReadAttemptPlan {
        settings: settings.clone(),
        fallback: None,
    }];
    if policy.retry_without_overread
        && policy.max_recovery_attempts > 0
        && settings.overread_leadin_leadout
    {
        let mut fallback_settings = settings.clone();
        fallback_settings.overread_leadin_leadout = false;
        plans.push(ReadAttemptPlan {
            settings: fallback_settings,
            fallback: Some(ReadStallFallback::OverreadDisabled),
        });
    }
    // 只有一种恢复手段；`max_recovery_attempts` 只用于关闭恢复（0 = 不重试）。
    plans.truncate(1 + usize::from(policy.max_recovery_attempts.min(1)));
    plans
}

/// R134：上报「读盘停滞 → 即将以 fallback 重试」进度事件（UI 可立即提示，不必
/// 等到终态）。`stall` 为 `None` 时仅表示“停滞”（理论上不会发生）。
fn emit_stall_progress(
    progress: &mut dyn FnMut(RipProgress),
    stall: Option<&ReadStall>,
    fallback: ReadStallFallback,
) {
    let (track_number, frames_read, frames_total, stall_seconds) = stall
        .map(|stall| {
            (
                stall.track_number.unwrap_or(0),
                stall.frames_read,
                stall.frames_total,
                stall.stall_seconds.max(1),
            )
        })
        .unwrap_or((0, 0, 0, 0));
    progress(RipProgress {
        track_number,
        frames_read,
        frames_total,
        errors: 0,
        stall_seconds: Some(stall_seconds),
        fallback: Some(fallback),
    });
}

/// R134：给读盘停滞错误消息补上 cyanrip 最近的诊断行/stderr 尾部（便于用户反馈）。
fn append_stall_diagnostics(message: &mut String, run: &RunOutput) {
    let diagnostics: Vec<&str> = run
        .diagnostics
        .iter()
        .rev()
        .take(3)
        .map(|line| line.text.as_str())
        .collect();
    if !diagnostics.is_empty() {
        let joined = diagnostics
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        message.push_str(&format!("；cyanrip 诊断：{}", truncate(&joined, 400)));
    }
    append_stderr_tail(message, run);
}

/* ------------------------------------------------------------------------ */
/* 进程与读线程                                                              */
/* ------------------------------------------------------------------------ */

/// 一个已启动的 cyanrip 子进程 + 两个输出读线程。
struct RipProcess {
    child: Child,
    events: Receiver<Vec<CyanripEvent>>,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<String>>,
    /// stdout 通道是否仍打开（读线程运行中）。断开后为 `false`，轮询循环改为
    /// sleep + `try_wait`，不再阻塞在 channel/wait 上（取消仍然有效）。
    stdout_open: bool,
    /// 解析推进中的运行态（诊断/pre-emphasis/读失败计数等）。
    run: RunOutput,
    /// `-Z` 重复读/取消路径已经 kill 过但未能确认回收（典型：USB 复位后的
    /// D-state `blk_execute_rq`）。为 `true` 时 `Drop` 只做非阻塞 `try_wait`，
    /// 绝不再发起第二次阻塞回收（否则会跟着内核 D-state 永久挂死）。
    kill_attempted_unreaped: bool,
    /// 本次抓轨的 TOC（进度百分比 → 帧数换算、HTOA/数据轨过滤用）。
    toc: Toc,
}

/// 单轨 `-Z` 重复抓取观测的累积器（R103）。
///
/// 每收到一条 `Repeating`/`Done` 报告行就认为完成了一轮完整读轨；`Done` 行给出
/// 接受轮 CRC，`LimitReached` 表示达到 `-r` 重复上限仍未一致。
#[derive(Debug, Default)]
struct RepeatReadTracker {
    /// `-Z N` 要求的连续一致次数（取报告行里的 N）。
    required_matches: u8,
    /// 已观测到的完整读取轮数。
    passes: u8,
    /// 各轮 EAC CRC32（有界，见 [`RepeatReadVerification::MAX_CRCS`]）。
    crcs: Vec<u32>,
    /// 接受轮（`Done;`）的 EAC CRC32。
    output_crc: Option<u32>,
    /// 是否达到重复上限仍未匹配。
    limit_reached: bool,
}

impl RepeatReadTracker {
    fn absorb(&mut self, check: RepeatRipCheck) {
        self.passes = self.passes.saturating_add(1);
        if check.required > 0 {
            self.required_matches = u8::try_from(check.required).unwrap_or(u8::MAX);
        }
        if let Some(crc) = check.crc {
            if self.crcs.len() < RepeatReadVerification::MAX_CRCS {
                self.crcs.push(crc);
            }
        }
        match check.kind {
            RepeatRipKind::Repeating => {}
            RepeatRipKind::Done => self.output_crc = check.crc,
            RepeatRipKind::LimitReached => self.limit_reached = true,
        }
    }

    fn finish(&self) -> RepeatReadVerification {
        // `crcs` 在 absorb 时已按 MAX_CRCS 截断；clone 供 `CapturedTrack` 持有。
        RepeatReadVerification {
            required_matches: self.required_matches,
            passes: self.passes,
            crcs: self.crcs.clone(),
            output_crc: self.output_crc,
            limit_reached: self.limit_reached,
        }
    }
}

/// 一次抓轨过程从 stdout 提取的、除 PCM 以外的状态。
#[derive(Debug, Default)]
struct RunOutput {
    /// 诊断行（致命/错误/警告，按出现顺序，封顶 [`MAX_DIAGNOSTICS`] 条）。
    diagnostics: Vec<DiagnosticLine>,
    /// Keep a terminal diagnostic even if the bounded log is full.
    retry_blocked: bool,
    /// stdout 上 `Frame read failed...` 的总次数。
    read_failures: u32,
    /// 能定位到的失败 LSN（仅数据轨；混合盘 `-l` 只抓音频轨时通常为空）。
    read_failure_lsns: Vec<u32>,
    /// 结尾汇总 `Ripping errors: <N>`。
    ripping_errors: Option<u32>,
    /// `READERR: <N>`（底层短读回调数）。
    readerr_count: Option<u64>,
    /// `SKIP: <N>`（libcdio-paranoia 重试后放弃的回调数）。
    skip_count: Option<u64>,
    /// 每轨 pre-emphasis 标志的轨道号（来自每轨报告，之后按 TOC 过滤）。
    pre_emphasis_tracks: BTreeSet<u8>,
    /// R103：每轨 cyanrip `-Z` 整轨重复抓取（test&copy 多读 CRC）观测。
    repeat_checks: BTreeMap<u8, RepeatReadTracker>,
    /// R103：按读盘进度估算的每轨错误位置（绝对 LBA；音频轨无精确 LSN）。
    per_track_error_lbas: BTreeMap<u8, Vec<u32>>,
    /// 最近一条进度行的轨道号（`-Z` 报告行无轨号，用它兜底关联）。
    last_progress_track: Option<u8>,
    /// 每轨累计错误数（cyanrip 的 `errors - N` 是本轨计数，这里按轨取最大值再求和）。
    per_track_errors: BTreeMap<u8, u32>,
    /// 每轨已上报的最大已读帧数（保证 `RipProgress` 单调）。
    per_track_frames: BTreeMap<u8, u64>,
    /// 是否有轨道报告 `ripped ... with errors`（退出码 0 时也要拒绝成功）。
    had_track_errors: bool,
    /// stderr 尾部（进程退出后由读线程 join 得到）。
    stderr_tail: String,
}

impl RipProcess {
    fn spawn(
        invocation: &CyanripInvocation,
        toc: &Toc,
        owned_child: Option<&OwnedChildTarget>,
    ) -> Result<Self, BackendError> {
        let mut command = command_for(&invocation.program)?;
        #[cfg(all(test, windows))]
        tests::configure_watchdog_child(&mut command, &invocation.pcm_dir);
        command.args(&invocation.args);
        command.current_dir(&invocation.working_dir);
        #[cfg(not(all(test, windows)))]
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        // P2-7：统一走 job_guard 的零竞态 spawn（Windows `CREATE_NO_WINDOW |
        // CREATE_SUSPENDED` → assign Job → `NtResumeProcess`；Linux 独立进程组 +
        // PDEATHSIG）。无活动 Job 时安全降级，行为与普通 spawn 一致。
        let mut child =
            crate::cd::job_guard::spawn_in_current_job(&mut command).map_err(|error| {
                BackendError::new(
                    BackendErrorKind::Io,
                    format!(
                        "启动 cyanrip 失败（{}）：{error}",
                        invocation.program.display()
                    ),
                )
            })?;
        // R125：登记到 R126 自有子进程注册表（drive/jobId 可映射时）。失败只记诊断——
        // 注册表是 preflight 安全兜底，不阻断抓轨本身。
        if let Some(target) = owned_child {
            let pid = child.id();
            if let Err(error) = crate::child_registry::register_spawned(
                pid,
                target.drive,
                target.kind,
                target.job_id.clone(),
            ) {
                eprintln!(
                    "[cd][child-registry][warn] cyanrip 子进程登记失败（pid={pid}，drive={:?}）：{error}",
                    target.drive
                );
            }
        }
        let stdout = child.stdout.take().ok_or_else(|| {
            BackendError::new(BackendErrorKind::Io, "无法捕获 cyanrip stdout 管道")
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            BackendError::new(BackendErrorKind::Io, "无法捕获 cyanrip stderr 管道")
        })?;

        let (sender, events) = mpsc::channel();
        let stdout_reader = spawn_stdout_reader(stdout, sender);
        let stderr_reader = spawn_stderr_reader(stderr);

        Ok(Self {
            child,
            events,
            stdout_reader: Some(stdout_reader),
            stderr_reader: Some(stderr_reader),
            stdout_open: true,
            run: RunOutput::default(),
            toc: toc.clone(),
            kill_attempted_unreaped: false,
        })
    }

    /// 主轮询循环：吸收进度/诊断事件，直到子进程退出/用户取消/读盘停滞。
    ///
    /// R134：`policy` 启用停滞看门狗（默认 120s 无进度 → ReadStall），停滞时在
    /// 本方法内 kill + 有界回收子进程（返回前已尽力确认退出）。
    fn pump(
        &mut self,
        policy: &ReadStallPolicy,
        attempt: u8,
        progress: &mut dyn FnMut(RipProgress),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ExitStatus, BackendError> {
        let mut watchdog = StallWatchdog::new(*policy);
        let status = {
            let Self {
                child,
                events,
                stdout_reader,
                run,
                toc,
                stdout_open,
                kill_attempted_unreaped,
                ..
            } = self;
            // R227：只有原始 stdout 进度/重复校验签名**真正变化**才算活动。
            // HTOA Track 0（被 RunOutput 过滤）与 `-Z` percent 回退/RepeatCheck
            // 推进都在这里刷新；卡死进程反复打印同一行不会刷新。归一化
            // `RipProgress` 只用于保留最后一条有意义的进度（停滞诊断）。
            let mut absorb = |batch: Vec<CyanripEvent>,
                              watchdog: &mut StallWatchdog,
                              progress: &mut dyn FnMut(RipProgress)| {
                let now = Instant::now();
                #[cfg(all(test, windows))]
                let now = tests::watchdog_now(now);
                let mut last_progress = None;
                for event in batch {
                    match &event {
                        CyanripEvent::Progress(progress_event) => {
                            watchdog
                                .observe_raw_at(RawEventSignature::progress(*progress_event), now);
                        }
                        CyanripEvent::RepeatCheck(check) => {
                            watchdog.observe_raw_at(RawEventSignature::repeat_check(*check), now);
                        }
                        _ => {}
                    }
                    run.absorb(event, toc, &mut |progress_event| {
                        last_progress = Some(progress_event);
                        progress(progress_event);
                    });
                }
                if let Some(progress_event) = last_progress {
                    watchdog.remember_progress(&progress_event);
                }
            };
            poll_until_exit(
                child,
                events,
                stdout_reader,
                stdout_open,
                is_cancelled,
                &mut absorb,
                &mut watchdog,
                attempt,
                kill_attempted_unreaped,
                progress,
            )
        };
        // 子进程正常退出后：有界等待 stdout 读线程收尾并排空残留事件。
        // 失败/停滞路径也排空，保证诊断输出不丢（对错误消息有用）。
        self.flush_stdout(progress);
        status
    }

    /// 子进程退出后：有界等待 stdout 读线程收尾，并排空 channel 里剩余事件。
    fn flush_stdout(&mut self, progress: &mut dyn FnMut(RipProgress)) {
        let deadline = Instant::now() + READER_JOIN_TIMEOUT;
        let finished = loop {
            match self.stdout_reader.as_ref() {
                None => break true,
                Some(handle) if handle.is_finished() => break true,
                Some(_) => {
                    if Instant::now() >= deadline {
                        break false;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
        };
        if finished {
            if let Some(handle) = self.stdout_reader.take() {
                let _ = handle.join();
            }
        }
        // 已结束的读线程会把 sender 丢弃：这里把队列中残留事件全部吸收。
        loop {
            match self.events.try_recv() {
                Ok(batch) => {
                    for event in batch {
                        self.run.absorb(event, &self.toc, progress);
                    }
                }
                Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
    }

    /// 结束读线程并取出运行态（stderr 尾部有界等待）。
    fn into_run_output(mut self) -> RunOutput {
        // R125：进程确认退出后注销自有子进程登记（kill 未确认的孤儿登记保留给 preflight）。
        let pid = self.child.id();
        let _ = crate::child_registry::unregister_if_exited(pid);
        let stderr_text =
            join_with_deadline(self.stderr_reader.take(), READER_JOIN_TIMEOUT).unwrap_or_default();
        let mut run = std::mem::take(&mut self.run);
        run.stderr_tail = stderr_text;
        run
    }
}

impl Drop for RipProcess {
    fn drop(&mut self) {
        let pid = self.child.id();
        if self.kill_attempted_unreaped {
            // 已尝试 kill 但未在时限内确认回收（典型：USB 复位后的 D-state
            // `blk_execute_rq`）。这里**只能**做非阻塞 `try_wait`：`Child::wait()`
            // 或第二次阻塞回收会跟着内核 D-state 一起永久挂死，反而吞掉
            // `CD_READ_STALL`。未回收的 PID 保留在子进程登记表交给 preflight。
            let _ = self.child.try_wait();
        } else {
            // 正常退出/取消/异常路径兜底：kill + 有界回收，绝不无界 wait()。
            let _ = kill_child_bounded(&mut self.child, KILL_REAP_TIMEOUT);
        }
        // R125：确认退出 → 移除登记；kill 未确认/无法复核 → 保留登记，交给下一轮 preflight。
        let _ = crate::child_registry::unregister_if_exited(pid);
    }
}

/// R134：kill + **有界**回收（停滞路径用）。
///
/// `Child::wait()` 在极端驱动/系统状态下可能长期不返回；停滞恢复必须先终止进程、
/// 又不能被回收卡死。这里 kill 后最多等 [`KILL_REAP_TIMEOUT`]，返回是否**确认退出**
/// （未确认时调用方必须在错误信息里如实标注，并保留子进程注册表登记给下一轮
/// preflight 清理）。
fn kill_child_bounded(child: &mut Child, timeout: Duration) -> bool {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return true;
    }
    let _ = child.kill();
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return false,
        }
    }
}

/// R227：停滞心跳开始阈值（硬超时的 1/4；至少 50ms、封顶 30s）。
fn stall_heartbeat_threshold(limit: Duration) -> Duration {
    (limit / 4)
        .min(Duration::from_secs(30))
        .max(Duration::from_millis(50))
}

/// R227：停滞心跳最小间隔（硬超时的 1/24；至少 50ms、封顶 5s）。
fn stall_heartbeat_interval(limit: Duration) -> Duration {
    (limit / 24)
        .min(Duration::from_secs(5))
        .max(Duration::from_millis(50))
}

/// R227：原始 stdout 进度/重复校验事件的比较签名。
///
/// 只用于判断「cyanrip 是否真的输出了新内容」：完全相同的原始行重复出现
/// （D-state/USB 桥复位时常见的卡死复读）不算活动；`-Z` 重读的 percent 回退
/// （100% → 0% → 1% …）或 `RepeatCheck` 计数/CRC 推进则算活动。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawEventSignature {
    /// 原始 `TrackProgress`（百分比按 `f64` 位模式比较，避免 `Eq` 依赖浮点）。
    ///
    /// P2-6：完全相同的原始行重复出现（例如卡死进程反复打印同一句
    /// `... progress - 0.00% errors - 0`）**不算活动**。`120s` 内进度恒为 `0.0%`
    /// 且错误数 0 增量，等价于 `<0.05×` 实时甚至完全无 I/O（正常读盘至少会推进
    /// 百分比/帧数）；这是真停滞而不是“读得慢”。正常 `-Z` 重读会推进
    /// [`RawEventSignature::RepeatCheck`] 的计数/CRC，不会被误判。
    Progress {
        track_number: u8,
        percent_bits: u64,
        errors: u32,
    },
    /// 原始 `-Z` 重复抓取报告。
    RepeatCheck {
        track_number: Option<u8>,
        kind: RepeatRipKind,
        matches: u32,
        required: u32,
        crc: Option<u32>,
        repeat_limit: Option<u32>,
    },
}

impl RawEventSignature {
    fn progress(progress: TrackProgress) -> Self {
        Self::Progress {
            track_number: progress.track_number,
            percent_bits: progress.percent.to_bits(),
            errors: progress.errors,
        }
    }

    fn repeat_check(check: RepeatRipCheck) -> Self {
        Self::RepeatCheck {
            track_number: check.track_number,
            kind: check.kind,
            matches: check.matches,
            required: check.required,
            crc: check.crc,
            repeat_limit: check.repeat_limit,
        }
    }
}

/// R134/R227：读盘停滞看门狗。
///
/// 以**原始 stdout 进度/重复校验签名变化**为活动信号（成功/失败/取消都有独立
/// 机制）：cyanrip 在盘尾边界忙循环时 stdout 不再产生任何进度行，而进程仍存活、
/// CPU ~100%，因此「N 秒无新原始进度 + 进程仍活」是可靠的停滞判据。首次进度之前
/// 同样受 `stall_timeout` 约束（覆盖打开设备/TOC 阶段挂死）。
#[derive(Debug)]
struct StallWatchdog {
    started: Instant,
    last_activity: Instant,
    stall_timeout: Option<Duration>,
    total_timeout: Option<Duration>,
    /// 归一化 `RipProgress` 的最近签名（仅决定是否更新诊断样本，不刷新活动时间）。
    last_signature: Option<(u8, u64, u64, u32)>,
    /// 最近一条原始进度签名（只有变化才刷新活动时间）。
    last_raw_progress: Option<RawEventSignature>,
    /// 最近一条原始 `RepeatCheck` 签名（与进度分开跟踪：卡死进程交替复读
    /// 「相同进度行 + 相同 RepeatCheck」时两边都不会刷新活动时间）。
    last_raw_repeat: Option<RawEventSignature>,
    last_progress: Option<RipProgress>,
    /// 最近一次 `stall_seconds` 心跳时间（节流用；不参与活动判定）。
    last_heartbeat: Option<Instant>,
    tripped: bool,
}

impl StallWatchdog {
    fn new(policy: ReadStallPolicy) -> Self {
        let now = Instant::now();
        #[cfg(all(test, windows))]
        let now = tests::watchdog_now(now);
        Self {
            started: now,
            last_activity: now,
            stall_timeout: policy.stall_timeout,
            total_timeout: policy.total_timeout,
            last_signature: None,
            last_raw_progress: None,
            last_raw_repeat: None,
            last_progress: None,
            last_heartbeat: None,
            tripped: false,
        }
    }

    /// R227：喂入一条原始进度/重复校验事件；只有签名变化才刷新活动时间。
    ///
    /// 返回 `true` 表示本次确实刷新了活动时间（单测可直接断言）。心跳事件带
    /// `stall_seconds`，不会走这里，因此永远不会重置活动时间。
    fn observe_raw_at(&mut self, signature: RawEventSignature, now: Instant) -> bool {
        if self.tripped {
            return false;
        }
        let slot = match signature {
            RawEventSignature::Progress { .. } => &mut self.last_raw_progress,
            RawEventSignature::RepeatCheck { .. } => &mut self.last_raw_repeat,
        };
        if *slot == Some(signature) {
            return false;
        }
        *slot = Some(signature);
        self.touch(now);
        true
    }

    /// 记录最近一条有意义的归一化进度（仅用于停滞诊断摘要；不刷新活动时间）。
    fn remember_progress(&mut self, progress: &RipProgress) {
        if self.tripped || progress.stall_seconds.is_some() {
            return;
        }
        let signature = (
            progress.track_number,
            progress.frames_read,
            progress.frames_total,
            progress.errors,
        );
        if self.last_signature != Some(signature) {
            self.last_signature = Some(signature);
            self.last_progress = Some(*progress);
        }
    }

    /// 刷新活动时间（只有原始进度/重复校验签名变化才调用）。
    fn touch(&mut self, now: Instant) {
        if self.tripped {
            return;
        }
        self.last_activity = now;
    }

    /// R227：静默超过阈值时生成一条 `stall_seconds` 心跳（**不刷新活动时间**）。
    ///
    /// - 只在配置了 `stall_timeout` 时发送；
    /// - 静默达到 `stall_timeout/4`（封顶 30s、至少 50ms）才开始；
    /// - 发送间隔 `stall_timeout/24`（封顶 5s、至少 50ms）；
    /// - 复用最近一条归一化进度的轨道/帧/错误数；尚无进度时用「轨道 1 / 0 帧」。
    fn stall_heartbeat_at(&mut self, now: Instant) -> Option<RipProgress> {
        if self.tripped {
            return None;
        }
        let limit = self.stall_timeout?;
        let silent = now.duration_since(self.last_activity);
        if silent < stall_heartbeat_threshold(limit) {
            return None;
        }
        let interval = stall_heartbeat_interval(limit);
        if self
            .last_heartbeat
            .is_some_and(|last| now.duration_since(last) < interval)
        {
            return None;
        }
        self.last_heartbeat = Some(now);
        let stall_seconds = silent.as_secs().max(1);
        Some(match self.last_progress {
            Some(progress) => RipProgress {
                stall_seconds: Some(stall_seconds),
                ..progress
            },
            None => RipProgress {
                track_number: 1,
                frames_read: 0,
                frames_total: 0,
                errors: 0,
                stall_seconds: Some(stall_seconds),
                fallback: None,
            },
        })
    }

    /// 检查是否触发（无新原始进度超时 / 总时长超时）。每个进程只触发一次。
    fn check(&mut self, now: Instant) -> Option<ReadStall> {
        if self.tripped {
            return None;
        }
        let stalled = self
            .stall_timeout
            .is_some_and(|limit| now.duration_since(self.last_activity) >= limit);
        let total = self
            .total_timeout
            .is_some_and(|limit| now.duration_since(self.started) >= limit);
        if !stalled && !total {
            return None;
        }
        self.tripped = true;
        let (track_number, frames_read, frames_total) = self
            .last_progress
            .map(|progress| {
                (
                    Some(progress.track_number),
                    progress.frames_read,
                    progress.frames_total,
                )
            })
            .unwrap_or((None, 0, 0));
        Some(ReadStall {
            track_number,
            frames_read,
            frames_total,
            stall_seconds: now.duration_since(self.last_activity).as_secs().max(1),
            elapsed_ms: now.duration_since(self.started).as_millis() as u64,
            total_timeout: total && !stalled,
            kill_confirmed: false,
        })
    }
}

/// 轮询子进程直到退出/取消/停滞（R41 Blocking 2：stdout 断开后**不得**无界 `wait()`）。
///
/// - 每轮先 `try_wait()`（退出即返回），再检查 `is_cancelled()`；
/// - `stdout_open` 为真时用 `recv_timeout(POLL_INTERVAL)` 收事件；通道
///   `Disconnected`（读线程已结束/子进程提前关闭 stdout）时把 `stdout_open`
///   置 `false`、有界回收读线程，之后循环改为 `thread::sleep(POLL_INTERVAL)`，
///   继续轮询退出码与取消标志——取消契约在管道异常时仍然有效；
/// - R227：`absorb` 按原始进度/重复校验签名变化刷新 [`StallWatchdog`]；静默超过
///   阈值时先发 `stall_seconds` 心跳，硬超时才 kill + 有界回收并返回
///   `BackendErrorKind::ReadStall`（由上层决定回退重试或如实失败）；
/// - 取消/`try_wait` 错误/停滞路径都只调用 [`kill_child_bounded`]；未确认回收时
///   置位 `kill_attempted_unreaped`，交给 `Drop` 做非阻塞收尾（绝不二次阻塞）；
/// - 不会因为 stdout 断开/读盘停滞/取消而永久挂死抓轨线程。
#[allow(clippy::too_many_arguments)]
fn poll_until_exit(
    child: &mut Child,
    events: &Receiver<Vec<CyanripEvent>>,
    stdout_reader: &mut Option<JoinHandle<()>>,
    stdout_open: &mut bool,
    is_cancelled: &dyn Fn() -> bool,
    absorb: &mut dyn FnMut(Vec<CyanripEvent>, &mut StallWatchdog, &mut dyn FnMut(RipProgress)),
    watchdog: &mut StallWatchdog,
    attempt: u8,
    kill_attempted_unreaped: &mut bool,
    progress: &mut dyn FnMut(RipProgress),
) -> Result<ExitStatus, BackendError> {
    loop {
        // 先看进程是否已退出（避免退出瞬间的取消请求把成功结果丢掉）。
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => {
                // D-state 进程可能永远无法回收：只能有界 kill；未确认时禁止
                // Drop 再次阻塞等待。
                let confirmed = kill_child_bounded(child, KILL_REAP_TIMEOUT);
                if !confirmed {
                    *kill_attempted_unreaped = true;
                }
                return Err(BackendError::new(
                    BackendErrorKind::Io,
                    format!("等待 cyanrip 进程失败：{error}"),
                ));
            }
        }

        if is_cancelled() {
            // 取消契约同样必须有界：绝不能因 D-state 子进程挂死取消路径。
            let confirmed = kill_child_bounded(child, KILL_REAP_TIMEOUT);
            if !confirmed {
                *kill_attempted_unreaped = true;
            }
            return Err(BackendError::cancelled());
        }

        if *stdout_open {
            #[cfg(all(test, windows))]
            let received = tests::receive_watchdog_stdout(child, events);
            #[cfg(not(all(test, windows)))]
            let received = events.recv_timeout(POLL_INTERVAL);
            match received {
                Ok(batch) => absorb(batch, watchdog, progress),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    *stdout_open = false;
                    // 通道已断开说明唯一 sender 已随读线程结束：有界 join 收尾，
                    // 但不阻塞主循环（超时就 detach）。
                    let handle = stdout_reader.take();
                    let _ = join_with_deadline(handle, READER_JOIN_TIMEOUT);
                }
            }
        } else {
            // stdout 已断开：只按固定间隔轮询退出/取消/停滞，不再阻塞在 channel 上。
            thread::sleep(POLL_INTERVAL);
        }

        let now = Instant::now();
        #[cfg(all(test, windows))]
        let now = tests::watchdog_now(now);
        // R227：硬超时之前先发静默心跳（带 stall_seconds），让 cd_job_status/UI
        // 看到停滞秒数增长；心跳不刷新 last_activity，硬超时仍按原始活动时间触发。
        if let Some(heartbeat) = watchdog.stall_heartbeat_at(now) {
            progress(heartbeat);
        }
        if let Some(mut stall) = watchdog.check(now) {
            let kill_confirmed = kill_child_bounded(child, KILL_REAP_TIMEOUT);
            if !kill_confirmed {
                *kill_attempted_unreaped = true;
            }
            stall.kill_confirmed = kill_confirmed;
            let reap = if kill_confirmed {
                "kill 已确认退出并回收"
            } else {
                "kill 未在时限内确认（进程可能残留，已保留子进程登记交给 preflight 清理）"
            };
            return Err(BackendError::read_stall(
                format!(
                    "cyanrip 第 {attempt} 次{}；已终止进程（{reap}），不再无限等待",
                    stall.summary()
                ),
                stall,
            ));
        }
    }
}

/// 把调用方传入的 `drive` 规范成当前平台的 cyanrip `-d` 值。
///
/// - Linux：单盘符/槽位（`0` / `a` / `F:`）→ `/dev/srN`；已是 `/dev/srN` 原样保留；
/// - Windows：原样透传（调用方负责 `E:` / `\\.\E:` 的探测语义）。
fn cyanrip_drive_argument(drive: &str) -> String {
    let trimmed = drive.trim();
    #[cfg(target_os = "linux")]
    {
        if trimmed.starts_with("/dev/") {
            return trimmed.to_string();
        }
        let body = trimmed.strip_suffix(':').unwrap_or(trimmed);
        let mut characters = body.chars();
        if let (Some(slot), None) = (characters.next(), characters.next()) {
            if let Some(path) = crate::linux_hw::slot_device_path(slot) {
                return path;
            }
        }
        trimmed.to_string()
    }
    #[cfg(not(target_os = "linux"))]
    {
        trimmed.to_string()
    }
}

/// 构造 `Command`（生产安全：不经 shell）。
fn command_for(program: &Path) -> Result<Command, BackendError> {
    // `cfg!(test)` 只对本 crate 的单元测试构建为真：测试替身是 `.cmd`，需要
    // `cmd.exe /C` 才能执行；生产构建绝不启用该路径。
    build_command(program, cfg!(test))
}

/// 进程启动策略（可单测）：`allow_test_batch_wrapper = false`（生产）时只允许
/// `.exe` 并直接 `CreateProcess`；拒绝 `.cmd`/`.bat`（BatBadBut 元字符注入面 +
/// 引号语义不可控）以及其它非 `.exe` 扩展名。
fn build_command(program: &Path, allow_test_batch_wrapper: bool) -> Result<Command, BackendError> {
    #[cfg(windows)]
    {
        let extension = program
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(extension.as_str(), "cmd" | "bat") {
            if allow_test_batch_wrapper {
                let mut command = Command::new("cmd.exe");
                command.arg("/C").arg(program);
                return Ok(command);
            }
            return Err(BackendError::new(
                BackendErrorKind::Io,
                format!(
                    "拒绝经 cmd.exe 启动批处理（{}）：后端外部工具必须以独立 .exe 直接 CreateProcess 运行",
                    program.display()
                ),
            ));
        }
        if extension != "exe" {
            return Err(BackendError::new(
                BackendErrorKind::Io,
                format!(
                    "拒绝启动非 .exe 可执行文件（{}）：后端只接受 Windows .exe，禁止 shell 解释",
                    program.display()
                ),
            ));
        }
    }
    #[cfg(not(windows))]
    let _ = allow_test_batch_wrapper;
    // 进程组 / PDEATHSIG（Linux）与 Windows Job 绑定统一由 spawn 点的
    // `job_guard::spawn_in_current_job` 安装；这里只组装参数，避免重复 pre_exec。
    Ok(Command::new(program))
}

/* ------------------------------------------------------------------------ */
/* FLAC → WAV 解码（cyanrip 0.9.3 不支持 -o wav，产物必须本地解码）           */
/* ------------------------------------------------------------------------ */

/// cyanrip FLAC 产物 → WAV 的解码器（可注入）。
///
/// 生产实现 [`FlacExecutableDecoder`] 调用 bundled `flac.exe -d -f -s -o <wav> <flac>`；
/// 单测注入 fake，避免依赖真实 FLAC 文件、也不运行外部程序。
pub trait FlacToWavDecoder {
    /// 把 `flac` 解码写入 `wav`（覆盖已存在文件）；失败返回可展示的原因。
    fn decode_to_wav(&self, flac: &Path, wav: &Path) -> Result<(), String>;
}

/// 生产解码器：bundled Xiph `flac.exe`。
///
/// 已验证（flac 1.5.0，R83）：`flac.exe -d -f -s -o x.wav x.flac` 输出的 WAV 为
/// 44 字节 RIFF 头 + 与 FLAC 源逐字节一致的 16-bit LE stereo 44.1 kHz PCM。
pub struct FlacExecutableDecoder {
    executable: PathBuf,
}

impl FlacExecutableDecoder {
    /// 用指定 `flac.exe` 创建解码器。
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
        }
    }

    /// `flac.exe` 路径。
    pub fn executable(&self) -> &Path {
        &self.executable
    }
}

impl FlacToWavDecoder for FlacExecutableDecoder {
    fn decode_to_wav(&self, flac: &Path, wav: &Path) -> Result<(), String> {
        if !self.executable.is_file() {
            return Err(format!("flac.exe 不存在：{}", self.executable.display()));
        }
        // 与 cyanrip 相同的进程启动策略（生产只接受 .exe 直接 CreateProcess；
        // 仅测试构建允许 .cmd 替身）。
        let mut command = command_for(&self.executable).map_err(|error| error.message)?;
        command
            .arg("-d")
            .arg("-f")
            .arg("-s")
            .arg("-o")
            .arg(wav)
            .arg(flac)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // P2-7：与 cyanrip 共用零竞态 spawn（当前 Job 内创建；无 Job 时安全降级）。
        let child = crate::cd::job_guard::spawn_in_current_job(&mut command).map_err(|error| {
            format!(
                "启动 flac.exe 失败（{}）：{error}",
                self.executable.display()
            )
        })?;
        let output = child
            .wait_with_output()
            .map_err(|error| format!("等待 flac.exe 失败：{error}"))?;
        if !output.status.success() {
            let code = match output.status.code() {
                Some(code) => code.to_string(),
                None => "被信号终止".to_string(),
            };
            let tail = last_nonempty_lines(
                &String::from_utf8_lossy(&output.stderr),
                MESSAGE_STDERR_LINES,
                MESSAGE_STDERR_LIMIT,
            );
            return Err(if tail.is_empty() {
                format!("flac.exe 解码失败（退出码 {code}）")
            } else {
                format!("flac.exe 解码失败（退出码 {code}）：{tail}")
            });
        }
        Ok(())
    }
}

/// 解析生产默认的 bundled `flac.exe`：`BLUSHIFT_FLAC_EXE` → 用户态 deps 根 →
/// 便携 `<exe>\data\deps`。
///
/// 前两档复用 [`crate::deps::resolve_flac_path_from_process_env`]（与命令层
/// `cd_resolve_tool` 同源）；第三档是命令层的便携布局回退，这里用同一个
/// [`crate::deps::resolve_flac_path`] 补齐，避免「命令层已找到 flac、后端却报缺」。
fn resolve_default_flac_executable() -> Option<PathBuf> {
    if let Some(path) = crate::deps::resolve_flac_path_from_process_env() {
        return Some(path);
    }
    let env = crate::deps::env::ProbeEnv::from_process();
    crate::deps::resolve_flac_path(&env.portable_deps_root())
}

/// 缺 flac.exe 的可操作错误（含安装指引；在启动 cyanrip 前返回）。
fn missing_flac_error(path: Option<&Path>) -> BackendError {
    let detail = match path {
        Some(path) => format!("指定的 flac.exe 不存在：{}", path.display()),
        None => "未在环境变量 / 用户态 deps / 便携 deps 中找到 flac.exe".to_string(),
    };
    BackendError::new(
        BackendErrorKind::Internal,
        format!(
            "缺少 flac.exe：cyanrip 0.9.3 不支持 `-o wav`，本后端以 `-o flac` 抓轨后必须用 \
             bundled flac.exe 把 FLAC 解码回 WAV/PCM（{detail}）。请在依赖页安装 flac 组件\
             （需 flac.exe / metaflac.exe / libFLAC.dll），或设置 BLUSHIFT_FLAC_EXE 指向 flac.exe"
        ),
    )
}

fn spawn_stdout_reader(
    mut stdout: ChildStdout,
    sender: Sender<Vec<CyanripEvent>>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut parser = CyanripStdoutParser::new();
        let mut buffer = [0u8; 4096];
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    let events = parser.feed_bytes(&buffer[..read]);
                    if !events.is_empty() && sender.send(events).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let tail = parser.finish();
        // 空 tail 不发送：避免退出后一次无意义唤醒。
        if !tail.is_empty() {
            let _ = sender.send(tail);
        }
    })
}

fn spawn_stderr_reader(mut stderr: ChildStderr) -> JoinHandle<String> {
    thread::spawn(move || {
        let mut collected: Vec<u8> = Vec::new();
        let mut truncated = false;
        let mut buffer = [0u8; 4096];
        loop {
            match stderr.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    collected.extend_from_slice(&buffer[..read]);
                    if collected.len() > STDERR_TAIL_LIMIT {
                        let drain = collected.len() - STDERR_TAIL_LIMIT;
                        collected.drain(..drain);
                        truncated = true;
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let mut text = String::from_utf8_lossy(&collected).into_owned();
        if truncated {
            // 截断点落在字节中间：首个残行（可能以半行/半个多字节字符开头）
            // 不可用，丢弃它，保留从下一个换行起的完整行。整段无换行时保留
            // 被截断的单行（总比丢光诊断好）。
            if let Some(newline) = text.find('\n') {
                text = text[newline + 1..].to_string();
            }
        }
        text
    })
}

/// 有界等待线程结束并取回返回值；超时则 detach（不阻塞主流程）。
fn join_with_deadline<T>(handle: Option<JoinHandle<T>>, timeout: Duration) -> Option<T> {
    let handle = handle?;
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(2));
    }
    handle.join().ok()
}

/* ------------------------------------------------------------------------ */
/* 事件 → RipProgress / 运行态                                                */
/* ------------------------------------------------------------------------ */

impl RunOutput {
    /// 吸收一个解析事件（进度事件会换算成 TOC 帧数并调用 `progress`）。
    fn absorb(&mut self, event: CyanripEvent, toc: &Toc, progress: &mut dyn FnMut(RipProgress)) {
        match event {
            CyanripEvent::Progress(progress_event) => {
                self.absorb_progress(progress_event, toc, progress);
            }
            CyanripEvent::TrackFinished {
                track_number,
                had_errors,
                ..
            } => {
                // 退出码为 0 但某轨报告 `with errors` 时也视为失败（R41 Major）。
                if had_errors {
                    self.had_track_errors = true;
                }
                // 补齐该轨进度到 frames_total（异常输出可能缺最终 100% 行）。
                self.complete_track_progress(track_number, toc, progress);
            }
            CyanripEvent::ReadFailure { lsn } => {
                self.read_failures = self.read_failures.saturating_add(1);
                if let Some(lsn) = lsn {
                    if self.read_failure_lsns.len() < MAX_READ_FAILURE_LSNS {
                        self.read_failure_lsns.push(lsn);
                    }
                }
            }
            CyanripEvent::Preemphasis { track_number, kind } => {
                if kind != PreemphasisKind::None {
                    if let Some(track_number) = track_number {
                        self.pre_emphasis_tracks.insert(track_number);
                    }
                }
            }
            CyanripEvent::RepeatCheck(check) => {
                // R103：`-Z` 报告行本身不带轨号；优先用事件携带的（最近进度行），
                // 兜底用本结构记录的最后进度轨号。
                let track_number = check.track_number.or(self.last_progress_track);
                if let Some(track_number) = track_number {
                    self.repeat_checks
                        .entry(track_number)
                        .or_default()
                        .absorb(check);
                }
            }
            CyanripEvent::RippingErrors(errors) => {
                self.ripping_errors = self.ripping_errors.max(Some(errors));
            }
            CyanripEvent::ReadErrCount(count) => {
                self.readerr_count = self.readerr_count.max(Some(count));
            }
            CyanripEvent::SkipCount(count) => {
                self.skip_count = self.skip_count.max(Some(count));
            }
            CyanripEvent::Diagnostic(line) => self.push_diagnostic(line),
        }
    }

    /// 收集诊断行（上限 [`MAX_DIAGNOSTICS`]）。
    ///
    /// 满上限后仍允许 `Fatal` 替换一条低级别条目（优先 `Warning`，其次
    /// `Error`），避免烂盘刷屏的读错/警告把末尾真正的致命错误挤掉。
    fn push_diagnostic(&mut self, line: DiagnosticLine) {
        self.retry_blocked |= blocks_read_retry(&line.text);
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            self.diagnostics.push(line);
            return;
        }
        if line.level != DiagnosticLevel::Fatal {
            return;
        }
        let replace_index = self
            .diagnostics
            .iter()
            .position(|existing| existing.level == DiagnosticLevel::Warning)
            .or_else(|| {
                self.diagnostics
                    .iter()
                    .position(|existing| existing.level == DiagnosticLevel::Error)
            });
        if let Some(index) = replace_index {
            self.diagnostics[index] = line;
        }
    }

    /// `Track <N> ripped ...` 后把该轨进度补齐到 `frames_total`。
    ///
    /// 只对 TOC 音频轨生效（HTOA track 0 / 数据轨跳过）；已到 100% 时不重复
    /// 上报，保证进度单调且不刷无意义事件。
    fn complete_track_progress(
        &mut self,
        track_number: u8,
        toc: &Toc,
        progress: &mut dyn FnMut(RipProgress),
    ) {
        let Some(frames_total) = toc
            .audio_track_length_frames_by_number(track_number)
            .map(u64::from)
        else {
            return;
        };
        let previous_frames = self
            .per_track_frames
            .get(&track_number)
            .copied()
            .unwrap_or(0);
        if previous_frames >= frames_total {
            return;
        }
        self.per_track_frames.insert(track_number, frames_total);
        let errors = self
            .per_track_errors
            .values()
            .fold(0u32, |sum, value| sum.saturating_add(*value));
        progress(RipProgress {
            track_number,
            frames_read: frames_total,
            frames_total,
            errors,
            ..RipProgress::default()
        });
    }

    fn absorb_progress(
        &mut self,
        event: TrackProgress,
        toc: &Toc,
        progress: &mut dyn FnMut(RipProgress),
    ) {
        // 只有 TOC 音频轨才有帧总数；`-p 1=track` 的 track 0（HTOA）或数据轨跳过。
        let Some(frames_total) = toc
            .audio_track_length_frames_by_number(event.track_number)
            .map(u64::from)
        else {
            return;
        };
        // R103：记录最近进度轨号（`-Z` 报告行不带轨号时兜底关联）。
        self.last_progress_track = Some(event.track_number);
        let previous_errors = self
            .per_track_errors
            .get(&event.track_number)
            .copied()
            .unwrap_or(0);

        let computed_frames = ((event.percent / 100.0) * frames_total as f64).round() as u64;
        let computed_frames = computed_frames.min(frames_total);
        let previous_frames = self
            .per_track_frames
            .get(&event.track_number)
            .copied()
            .unwrap_or(0);
        let frames_read = previous_frames.max(computed_frames);
        self.per_track_frames
            .insert(event.track_number, frames_read);

        // R103：cyanrip 音频轨的 `Frame read failed!` 不带 LSN（R96 §4.2 已知限制）。
        // 错误计数 `errors - N` 出现在读错帧之后的进度行上，因此可用「错误首次
        // 出现时的已读帧数」估算绝对 LBA（±1 帧量级）。这是**估算值**，不是
        // 精确扇区号；用于坏盘定位提示，必须在文案里明确标注。
        if event.errors > previous_errors {
            let start_lba = toc
                .audio_tracks()
                .find(|track| track.number == event.track_number)
                .map(|track| track.start_lba)
                .unwrap_or(0);
            // M8 Minor：用**本遍**已读帧（computed_frames）估算，而不是跨 `-Z`
            // 多遍取历史最大值的 frames_read（后者会把后续遍的早期错误估到遍末）。
            // 全程用 u64 相加，最后饱和到 u32，避免中间截断/单位错位。
            let estimated_lba = u32::try_from(
                u64::from(start_lba)
                    .saturating_add(computed_frames.saturating_sub(1))
                    .min(u64::from(u32::MAX)),
            )
            .unwrap_or(u32::MAX);
            let bucket = self
                .per_track_error_lbas
                .entry(event.track_number)
                .or_default();
            let new_errors = event.errors - previous_errors;
            for _ in 0..new_errors.min(MAX_ESTIMATED_ERROR_LBAS as u32) {
                if bucket.len() >= MAX_ESTIMATED_ERROR_LBAS {
                    break;
                }
                bucket.push(estimated_lba);
            }
        }
        self.per_track_errors
            .insert(event.track_number, previous_errors.max(event.errors));

        let errors = self
            .per_track_errors
            .values()
            .fold(0u32, |sum, value| sum.saturating_add(*value));
        progress(RipProgress {
            track_number: event.track_number,
            frames_read,
            frames_total,
            errors,
            ..RipProgress::default()
        });
    }
}

/* ------------------------------------------------------------------------ */
/* 错误映射                                                                   */
/* ------------------------------------------------------------------------ */

/// 把 stdout 诊断行 + stderr 尾部归类成 [`BackendErrorKind`]。
///
/// 优先级（先匹配者胜）：设备不可用 → TOC/设备识别失败 → 契约错误（`-s` 未传）
/// → 进程/文件 IO → 读取错误 → 兜底 `Internal`。
fn classify_error_kind(line: &str) -> Option<BackendErrorKind> {
    let text = line.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));

    // 1) 设备打开失败/被占用/无盘：BackendErrorKind::DeviceBusy（契约文档把
    //    「设备忙/无盘」都归到这一类）。
    if has(&[
        "unable to open device",
        "unable to init cddap",
        "unable to init paranoia",
        "device or resource busy",
        "resource busy",
        "no medium",
        "medium not present",
        "device not ready",
        "access is denied",
        "no disc",
    ]) {
        return Some(BackendErrorKind::DeviceBusy);
    }
    // 2) TOC/设备识别/元数据失败。
    if has(&[
        "no device specified",
        "unable to get default device",
        "invalid number of tracks",
        "cdio returned invalid track",
        "unable to read toc",
        "invalid leadout",
        "invalid toc",
    ]) {
        return Some(BackendErrorKind::Metadata);
    }
    // 3) 我方契约错误：必须总是传 -s，出现说明命令构造回归。
    if has(&["offset is unset"]) {
        return Some(BackendErrorKind::Internal);
    }
    // 4) 进程/文件 IO（写产物/编码器初始化/找不到输出目录）。
    if has(&[
        "couldn't open path",
        "couldn't read",
        "invalid folder name",
        "error initializing encoder",
        "error initializing decoder",
        "error initializing fingerprinting",
        "error encoding",
        "error in decoding/sending frame",
        "error writing",
        "error sending flush",
        "no space",
        "permission denied",
    ]) {
        return Some(BackendErrorKind::Io);
    }
    // 5) 读盘错误。
    if has(&[
        "frame read failed",
        "sector edc mismatch",
        "cdio error",
        "drive media changed",
        "stopping, ripping incomplete",
        "ripping errors:",
        "error ripping",
        "read error",
        "unrecovered",
    ]) {
        return Some(BackendErrorKind::ReadError);
    }
    None
}

/// 错误分类的**显式优先级**（值越大越优先）。
///
/// 与 `classify_error_kind` 的匹配顺序无关：多条候选行同时命中不同分类时按本
/// 优先级取最高，而不是按行出现顺序（R41 Major 3 — 前置 `WARNING:` /
/// `Frame read failed!` 不能盖过后续 `no space` / `Unable to open device`）。
/// 顺序：`DeviceBusy > Metadata > Internal(-s 契约) > Io > ReadError`。
fn error_kind_priority(kind: BackendErrorKind) -> u8 {
    match kind {
        BackendErrorKind::DeviceBusy => 5,
        BackendErrorKind::Metadata => 4,
        BackendErrorKind::Internal => 3,
        BackendErrorKind::Io => 2,
        BackendErrorKind::ReadError => 1,
        // 下面三类不会由 `classify_error_kind` 返回（ReadStall 由看门狗构造）；
        // 给 0 保持 match 完备。
        BackendErrorKind::ReadStall
        | BackendErrorKind::NotSupported
        | BackendErrorKind::Cancelled => 0,
    }
}

/// 退出码非 0 时的错误映射。
fn classify_exit_failure(exit_code: Option<i32>, run: &RunOutput) -> BackendError {
    let candidates = collect_error_candidates(run);

    // 显式优先级：全部候选取最高优先级分类（同优先级取先出现者）。
    let mut best: Option<(BackendErrorKind, &str)> = None;
    for line in &candidates {
        if let Some(kind) = classify_error_kind(line) {
            let replace = match best {
                None => true,
                Some((current, _)) => error_kind_priority(kind) > error_kind_priority(current),
            };
            if replace {
                best = Some((kind, line));
            }
        }
    }

    // 兜底：没有可识别行时，若 stdout 已累计读失败/Ripping errors，按读盘错误
    // 归类（而不是笼统 Internal）。
    let kind = match best {
        Some((kind, _)) => kind,
        None if run.read_failures > 0
            || run.ripping_errors.unwrap_or(0) > 0
            || run.had_track_errors
            || run.skip_count.unwrap_or(0) > 0
            || run.readerr_count.unwrap_or(0) > 0 =>
        {
            BackendErrorKind::ReadError
        }
        None => BackendErrorKind::Internal,
    };
    let matched_line = match best {
        Some((_, line)) => truncate(line, MESSAGE_LINE_LIMIT),
        None => candidates
            .first()
            .map(|line| truncate(line, MESSAGE_LINE_LIMIT))
            .unwrap_or_else(|| "无已知错误行".to_string()),
    };

    let code = match exit_code {
        Some(code) => code.to_string(),
        None => "被信号终止".to_string(),
    };
    let message = format!("cyanrip 失败（退出码 {code}）：{matched_line}");
    run_failure(kind, message, run)
}

/// 退出码为 0 但 stdout 报告了错误时的拒绝结果（R41 Major 8）。
///
/// `SKIP` 表示 libcdio-paranoia 重试后借用读块或补零。`READERR` 是一次底层短读，
/// `-P 0/1` 都不做 VERIFY，仅重叠读取也可能拼入未读区域的补零。
fn classify_success_with_reported_errors(
    run: &RunOutput,
    paranoia_level: u8,
) -> Option<BackendError> {
    let unverified_short_read = paranoia_level < 2 && run.readerr_count.unwrap_or(0) > 0;
    if run.read_failures == 0
        && run.ripping_errors == Some(0)
        && !run.had_track_errors
        && run.skip_count.unwrap_or(0) == 0
        && !unverified_short_read
    {
        return None;
    }
    let mut message = String::from("cyanrip 退出码为 0 但无法确认无错抓取");
    if run.ripping_errors.is_none() {
        message.push_str("；缺少 Ripping errors 结尾汇总");
    }
    if run.had_track_errors {
        message.push_str("；有轨道报告 ripped ... with errors");
    }
    if unverified_short_read {
        message.push_str(&format!("；-P {paranoia_level} 下的短读可能将补零写入音频"));
    }
    Some(run_failure(BackendErrorKind::ReadError, message, run))
}

/// 收集候选错误行：stdout 诊断行优先（更接近 cyanrip 语义），随后是 stderr
/// 非空行（顺序保留；分类优先级由 [`error_kind_priority`] 决定）。
fn collect_error_candidates(run: &RunOutput) -> Vec<&str> {
    let mut candidates: Vec<&str> = run
        .diagnostics
        .iter()
        .map(|line| line.text.trim())
        .filter(|text| !text.is_empty())
        .collect();
    for line in run.stderr_tail.lines() {
        let line = line.trim();
        if !line.is_empty() {
            candidates.push(line);
        }
    }
    candidates
}

/// Interpret only the external reader's diagnostics, never a localized Blushift error.
/// A media change vetoes a reread even when another line reports a bad sector.
fn blocks_read_retry(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "media changed",
        "media has changed",
        "no medium",
        "no disc",
        "no disk",
        "medium not present",
        "not ready",
        "device busy",
        "device is busy",
        "resource busy",
        "unable to open device",
        "access is denied",
        "permission denied",
        "not supported",
        "unsupported",
        "cancelled",
        "canceled",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn run_failure(kind: BackendErrorKind, mut message: String, run: &RunOutput) -> BackendError {
    // Several counters can describe the same failed read. Do not add them together.
    let progress_errors = run
        .per_track_errors
        .values()
        .copied()
        .fold(0, u32::saturating_add);
    let callbacks = run.skip_count.max(run.readerr_count).unwrap_or(0);
    let failure = ReadFailure {
        reported_errors: run
            .read_failures
            .max(run.ripping_errors.unwrap_or(0))
            .max(progress_errors)
            .max(u32::try_from(callbacks).unwrap_or(u32::MAX)),
        failed_lsns: run.read_failure_lsns.clone(),
        estimated_lbas: run.per_track_error_lbas.clone(),
        retry_blocked: run.retry_blocked || run.stderr_tail.lines().any(blocks_read_retry),
    };
    append_run_error_counts(&mut message, run, &failure);
    append_stderr_tail(&mut message, run);
    BackendError::new(kind, message).with_read_failure(failure)
}

/// 音频轨的错误位置为进度估算值，不能伪装成精确扇区号。
const ESTIMATED_ERROR_POSITION_MARKER: &str = "疑似错误位置（按读盘进度估算，非精确扇区号）: ";

fn append_run_error_counts(message: &mut String, run: &RunOutput, failure: &ReadFailure) {
    if run.read_failures > 0 {
        message.push_str(&format!("；读帧失败 {} 次", run.read_failures));
    }
    if let Some(errors) = run.ripping_errors {
        if errors > 0 {
            message.push_str(&format!("；Ripping errors: {errors}"));
        }
    }
    if let Some(count) = run.readerr_count {
        if count > 0 {
            message.push_str(&format!("；READERR: {count}"));
        }
    }
    if let Some(count) = run.skip_count.filter(|&count| count > 0) {
        message.push_str(&format!("；SKIP: {count}"));
    }
    if !run.read_failure_lsns.is_empty() {
        let lsns: Vec<String> = run
            .read_failure_lsns
            .iter()
            .map(|lsn| lsn.to_string())
            .collect();
        message.push_str(&format!("；失败 LSN: {}", lsns.join(",")));
    }
    // R103：音频轨无 LSN 时给出「按进度估算」的错误位置（明确标注非精确）。
    if let Some(positions) = failure.estimated_positions() {
        message.push_str(&format!(
            "；{ESTIMATED_ERROR_POSITION_MARKER}{positions}；音频轨 `Frame read failed!` 不带 LSN，\
             以上位置按读盘进度估算（±1 帧量级），不是精确扇区号"
        ));
    }
}

/// 取文本末尾最后 `max_lines` 个非空行（按 ` | ` 拼接并整体截断）。
///
/// 外部进程错误摘要共用（cyanrip stdout/stderr、flac.exe stderr）；拿到的是**尾部**
/// 行，因为真正的报错通常在输出末尾（头部常是版本/参数/警告刷屏）。
fn last_nonempty_lines(text: &str, max_lines: usize, limit: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let start = lines.len().saturating_sub(max_lines);
    let tail = lines[start..].join(" | ");
    if tail.is_empty() {
        String::new()
    } else {
        truncate(&tail, limit)
    }
}

/// 追加 stderr **尾部最后** [`MESSAGE_STDERR_LINES`] 行。
///
/// 不再用 `.take(3)`（前 3 行）：stderr 尾部被 64 KB 截断或 FFmpeg 输出冗长头部
/// 警告时，真正的报错在末尾。
fn append_stderr_tail(message: &mut String, run: &RunOutput) {
    let tail = last_nonempty_lines(&run.stderr_tail, MESSAGE_STDERR_LINES, MESSAGE_STDERR_LIMIT);
    if !tail.is_empty() && !message.contains(&tail) {
        message.push_str(&format!("；stderr: {tail}"));
    }
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let truncated: String = text.chars().take(limit).collect();
    format!("{truncated}…")
}

/* ------------------------------------------------------------------------ */
/* 产物 → CapturedDisc                                                       */
/* ------------------------------------------------------------------------ */

/// 把 cyanrip 的 `pcm/*.flac` 逐轨解码为同目录同名 `.wav`，返回可交给
/// [`build_captured_disc`] 的 WAV 产物列表。
///
/// - 只解码 `ProductKind::Flac`；文件名必须能解析轨道号（`-F {track}` 契约，
///   HTOA 为 `0.flac`）；
/// - 解码失败时删除本次可能留下的半成品 `.wav`（`flac -f` 会先截断再写），
///   返回带解码器原因的 `Internal` 错误；
/// - 每轨解码前检查取消（cyanrip 已退出，解码阶段仍遵守取消契约）。
fn decode_flac_products(
    decoder: &dyn FlacToWavDecoder,
    products: &[CyanripProduct],
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Vec<CyanripProduct>, BackendError> {
    let mut wav_products = Vec::new();
    for product in products
        .iter()
        .filter(|product| product.kind == ProductKind::Flac)
    {
        if is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let Some(track_number) = product.track_number else {
            return Err(BackendError::new(
                BackendErrorKind::Internal,
                format!(
                    "无法从 cyanrip FLAC 产物文件名解析轨道号：{}",
                    product.path.display()
                ),
            ));
        };
        let wav_path = product.path.with_extension("wav");
        if let Err(reason) = decoder.decode_to_wav(&product.path, &wav_path) {
            // 解码器可能已写出半成品（截断/部分 PCM）：立即清除，避免把残缺
            // WAV 当成产物继续回读。
            let _ = fs::remove_file(&wav_path);
            return Err(BackendError::new(
                BackendErrorKind::Internal,
                format!(
                    "解码 cyanrip FLAC 产物失败（{}）：{reason}",
                    product.path.display()
                ),
            ));
        }
        wav_products.push(CyanripProduct {
            path: wav_path,
            kind: ProductKind::Wav,
            track_number: Some(track_number),
        });
    }
    Ok(wav_products)
}

/// 把**解码后**的每轨 WAV 回读成 [`CapturedDisc`]（严格校验长度 = TOC 帧数×2352）。
fn build_captured_disc(
    toc: &Toc,
    settings: &ReadSettings,
    selection: Option<&[u8]>,
    products: &[CyanripProduct],
    run: &RunOutput,
) -> Result<CapturedDisc, BackendError> {
    let mut wav_by_track: BTreeMap<u8, &Path> = BTreeMap::new();
    for product in products
        .iter()
        .filter(|product| product.kind == ProductKind::Wav)
    {
        let Some(track_number) = product.track_number else {
            return Err(BackendError::new(
                BackendErrorKind::Internal,
                format!(
                    "无法从解码后的 WAV 产物文件名解析轨道号：{}",
                    product.path.display()
                ),
            ));
        };
        if wav_by_track.insert(track_number, &product.path).is_some() {
            return Err(BackendError::new(
                BackendErrorKind::Internal,
                format!("解码后出现重复轨道号的 WAV：轨道 {track_number}"),
            ));
        }
    }

    // HTOA：只有 capture_htoa 且 TOC 有候选（>150 帧 pregap）时才请求了
    // `-p 1=track`；track 0 文件即该 pregap 的**原始候选 PCM**——可能全静音，
    // 是否真实 HTOA 必须由 `cd::cue::classify_htoa` 判定（见 CapturedDisc 契约）。
    // R94：显式轨道选择（校准）不请求 HTOA 拆分，track 0 产物按「多余轨道」报错。
    let mut htoa_pcm = None;
    if settings.capture_htoa && selection.is_none() {
        if let Some(region) = toc.htoa_candidate() {
            if let Some(path) = wav_by_track.remove(&0) {
                let pcm = read_pcm_file(path)?;
                let expected_bytes = region.frames as u64 * BYTES_PER_SECTOR as u64;
                if pcm.len() as u64 != expected_bytes {
                    return Err(BackendError::read_error(format!(
                        "HTOA PCM 长度不匹配：期望 {} 帧（{} 字节），解码后实际给出 {} 字节",
                        region.frames,
                        expected_bytes,
                        pcm.len()
                    )));
                }
                htoa_pcm = Some(pcm);
            }
            // 若 track 0 不存在：驱动/cyanrip 未给出 pregap 偏移，pregap 拆不出，
            // 视为「没有可用的 HTOA PCM」（不因此让整盘抓轨失败）。
        }
    }

    // R94：显式轨道选择时只期望选中的音频轨；否则期望全部音频轨。
    let expected_tracks: Vec<u8> = match selection {
        Some(selection) => toc
            .audio_tracks()
            .filter(|track| selection.contains(&track.number))
            .map(|track| track.number)
            .collect(),
        None => toc.audio_tracks().map(|track| track.number).collect(),
    };

    let mut tracks = Vec::new();
    for number in &expected_tracks {
        let track_number = *number;
        let expected_frames = toc
            .audio_track_length_frames_by_number(track_number)
            .ok_or_else(|| {
                BackendError::not_supported(format!(
                    "TOC 音频区非法（轨道 {track_number} 无合法长度，可能是 Enhanced CD 尾部 session 间隔异常），\
                     cyanrip 后端拒绝推断轨长"
                ))
            })?;
        let Some(path) = wav_by_track.remove(&track_number) else {
            return Err(BackendError::read_error(format!(
                "cyanrip 未产出轨道 {track_number} 的 FLAC 产物（解码后无对应 WAV）"
            )));
        };
        let pcm = read_pcm_file(path)?;
        let expected_bytes = expected_frames as u64 * BYTES_PER_SECTOR as u64;
        if pcm.len() as u64 != expected_bytes {
            return Err(BackendError::read_error(format!(
                "轨道 {track_number} PCM 长度不匹配：期望 {} 帧（{} 字节），解码后实际给出 {} 字节",
                expected_frames,
                expected_bytes,
                pcm.len()
            )));
        }
        tracks.push(CapturedTrack {
            number: track_number,
            pcm_le_bytes: pcm,
            // 音频轨的读错误行不带 LSN（见模块文档「错误映射」）；非 0 退出已
            // 在上层映射成 BackendError，因此成功路径没有可归属的扇区错误。
            // R103：成功路径只携带 `-Z` 多读 CRC 一致性观测（不改变错误语义）。
            errors: Vec::new(),
            read_verification: run
                .repeat_checks
                .get(&track_number)
                .map(RepeatReadTracker::finish),
        });
    }

    if let Some((track_number, path)) = wav_by_track.iter().next() {
        let reason = match selection {
            Some(selection) => format!(
                "cyanrip 产出了轨道选择之外的产物（TOC 音频轨选择 {:?}，解码后 WAV：轨道 {track_number}，{}）",
                selection,
                path.display()
            ),
            None => format!(
                "cyanrip 产出了 TOC 中不存在的音频轨产物（解码后 WAV：轨道 {track_number}，{}）",
                path.display()
            ),
        };
        return Err(BackendError::new(BackendErrorKind::Internal, reason));
    }

    let audio_track_numbers: BTreeSet<u8> = toc.audio_tracks().map(|track| track.number).collect();
    let pre_emphasis_tracks: Vec<u8> = run
        .pre_emphasis_tracks
        .iter()
        .copied()
        .filter(|track_number| audio_track_numbers.contains(track_number))
        .collect();

    Ok(CapturedDisc {
        tracks,
        htoa_pcm,
        pre_emphasis_tracks,
        // R134：停滞恢复标记由 `rip_with_callbacks` 在成功恢复后回填。
        stall_recovery: None,
    })
}

fn read_pcm_file(path: &Path) -> Result<Vec<u8>, BackendError> {
    wav_pcm_from_file(path).map_err(|error| {
        BackendError::read_error(format!("解析 WAV 产物失败（{}）：{error}", path.display()))
    })
}

#[cfg(test)]
mod audio_boundary_tests {
    use super::*;
    use crate::cd::toc::TrackKind;

    #[test]
    fn paranoia_needs_complete_summary_and_verified_short_reads() {
        let mut run = RunOutput::default();
        let error = classify_success_with_reported_errors(&run, 3).unwrap();
        assert!(error.message.contains("缺少 Ripping errors"));
        run.ripping_errors = Some(0);
        run.readerr_count = Some(7);
        for level in 0..=3 {
            assert_eq!(
                classify_success_with_reported_errors(&run, level).is_some(),
                level < 2
            );
        }
        assert_eq!(classify_exit_failure(Some(1), &run).kind, BackendErrorKind::ReadError);
        run.readerr_count = None;
        run.skip_count = Some(1);
        assert_eq!(classify_exit_failure(Some(1), &run).kind, BackendErrorKind::ReadError);
        for level in 0..=3 {
            assert!(classify_success_with_reported_errors(&run, level).is_some());
        }
    }

    #[test]
    fn cyanrip_refuses_unknown_and_mismatched_trailing_data_boundaries_before_reading() {
        let toc = Toc::from_layout(
            &[(0, TrackKind::Audio, None), (15_000, TrackKind::Data, None)],
            20_000,
        )
        .unwrap();
        let known = toc.clone().with_audio_leadout_override(15_000).unwrap();
        let mut backend = CyanripBackend::new("definitely-missing-cyanrip.exe");
        for (toc, expected) in [(&toc, "会话边界证据"), (&known, "后端读取边界为 3600")] {
            let settings = ReadSettings::default();
            let invocation_error = backend
                .build_invocation("E:", toc, &settings, Path::new("out"), CyanripFormat::Flac)
                .unwrap_err();
            let read_error = backend
                .read_disc("E:", toc, &settings, &mut |_| {}, &|| false)
                .unwrap_err();
            for error in [invocation_error, read_error] {
                assert_eq!(error.kind, BackendErrorKind::NotSupported);
                assert!(error.message.contains(expected), "{}", error.message);
            }
        }
    }

    #[test]
    fn confirmed_cd_extra_and_earlier_audio_selection_use_supported_boundaries() {
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (5_000, TrackKind::Audio, None),
                (26_400, TrackKind::Data, None),
            ],
            30_000,
        )
        .unwrap();
        let cd_extra = toc.clone().with_audio_leadout_override(15_000).unwrap();
        let different_gap = toc.clone().with_audio_leadout_override(14_500).unwrap();
        assert_eq!(validate_audio_region(&cd_extra, None), Ok(()));
        assert!(validate_audio_region(&different_gap, Some(&[2])).is_err());
        assert_eq!(validate_audio_region(&different_gap, Some(&[1])), Ok(()));
        assert_eq!(validate_audio_region(&toc, Some(&[1])), Ok(()));
    }

    #[test]
    fn classifier_distinguishes_missing_mismatched_and_compatible_stock_windows() {
        let toc = Toc::from_layout(
            &[(0, TrackKind::Audio, None), (15_000, TrackKind::Data, None)],
            20_000,
        )
        .unwrap();
        assert_eq!(
            classify_cyanrip_audio_boundary(&toc, None),
            CyanripAudioBoundary::MissingLeadout { track_number: 1 }
        );
        let mismatch = toc.clone().with_audio_leadout_override(15_000).unwrap();
        assert_eq!(
            classify_cyanrip_audio_boundary(&mismatch, None),
            CyanripAudioBoundary::ReadWindowMismatch {
                track_number: 1,
                leadout_lba: 15_000,
                backend_leadout: Some(3_600),
            }
        );
        let compatible = toc.clone().with_audio_leadout_override(3_600).unwrap();
        assert_eq!(
            classify_cyanrip_audio_boundary(&compatible, None),
            CyanripAudioBoundary::Compatible
        );

        // 选择较早音频轨时不读末轨，不受 stock 固定窗口约束。
        let multi = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (5_000, TrackKind::Audio, None),
                (26_400, TrackKind::Data, None),
            ],
            30_000,
        )
        .unwrap();
        let different_gap = multi.with_audio_leadout_override(14_500).unwrap();
        assert_eq!(
            classify_cyanrip_audio_boundary(&different_gap, Some(&[1])),
            CyanripAudioBoundary::Unconstrained
        );
        assert_eq!(
            classify_cyanrip_audio_boundary(&different_gap, Some(&[2])),
            CyanripAudioBoundary::ReadWindowMismatch {
                track_number: 2,
                leadout_lba: 14_500,
                backend_leadout: Some(15_000),
            }
        );

        let pure_audio = Toc::from_starts(&[0, 1_000], 2_000).unwrap();
        assert_eq!(
            classify_cyanrip_audio_boundary(&pure_audio, None),
            CyanripAudioBoundary::Unconstrained
        );
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::cd::backend::{BackendErrorKind, ReadSettings};
    use crate::cd::toc::{Toc, TrackKind};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Arc, Mutex};

    /* ------------------------------ 测试工具 ------------------------------ */

    fn tiny_toc() -> Toc {
        // 2 个音频轨，各 10 帧。
        Toc::from_starts(&[0, 10], 20).unwrap()
    }

    fn htoa_toc() -> Toc {
        // Track 01 INDEX 00 = 0、INDEX 01 = 200 → 200 帧 HTOA 候选（>150）；
        // 轨 2：400→450（50 帧）；轨 3：450→500（50 帧）。
        Toc::from_layout(
            &[
                (200, TrackKind::Audio, Some(0)),
                (400, TrackKind::Audio, None),
                (450, TrackKind::Audio, None),
            ],
            500,
        )
        .unwrap()
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "blushift-cyanrip-test-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)
            .unwrap_or_else(|error| panic!("create temp dir（{}）：{error}", path.display()));
        path
    }

    /// 临时目录守卫：测试（含 panic）结束后删除。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            Self {
                path: unique_temp_dir(tag),
            }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// 在临时目录里生成假 `cyanrip.cmd`（由 `cmd /C` 执行）。
    struct FakeCyanrip {
        dir: TempDir,
        script: PathBuf,
        scratch: PathBuf,
    }

    impl FakeCyanrip {
        fn new(tag: &str) -> Self {
            let dir = TempDir::new(tag);
            let script = dir.join("fake-cyanrip.cmd");
            let scratch = dir.join("scratch");
            Self {
                dir,
                script,
                scratch,
            }
        }

        fn scratch(&self) -> &Path {
            &self.scratch
        }

        fn script(&self) -> &Path {
            &self.script
        }

        fn write_script(&self, body: &str) -> &Path {
            let mut content = String::from("@echo off\r\nsetlocal\r\n");
            if let Some(prefix) = body.trim_end().strip_suffix("exit /b 0")
                && !body.contains("Ripping errors:")
            {
                content.push_str(prefix);
                content.push_str("echo Paranoia status counts:\r\necho Ripping errors: 0\r\nexit /b 0");
            } else {
                content.push_str(body);
            }
            if !content.ends_with("\r\n") {
                content.push_str("\r\n");
            }
            fs::write(&self.script, content).expect("write fake cyanrip script");
            &self.script
        }

        fn backend(&self) -> CyanripBackend {
            self.backend_with_decoder(Box::new(FakeDecoder::new()))
        }

        /// 注入指定 fake 解码器的后端（测试断言解码调用/失败路径用）。
        fn backend_with_decoder(&self, decoder: Box<dyn FlacToWavDecoder>) -> CyanripBackend {
            CyanripBackend::new(self.script())
                .with_scratch_root(self.scratch())
                .with_decoder(decoder)
        }

        fn dir(&self) -> &Path {
            self.dir.path()
        }

        /// 测试开始前用 Rust 直接生成假 FLAC（规范 WAV 字节），batch 脚本里只做
        /// 毫秒级 `copy`。
        ///
        /// 不得把 PowerShell 冷启动放进停滞看门狗的观察窗口：满载全量测试时
        /// `powershell.exe` 启动 + 写两个 ~24 KB 文件可超过 2s/4s，夹具启动时间
        /// 会被误判成 cyanrip 读盘停滞（真实停滞不会有这种“慢启动”噪声）。
        fn prewrite_track_flacs(&self, specs: &[(u8, u64, u8)]) -> String {
            let mut lines = String::from("if not exist pcm mkdir pcm\r\n");
            for (track, frames, fill) in specs {
                let frames = usize::try_from(*frames).expect("测试帧数应可转换为 usize");
                write_test_wav(
                    &self.dir.path().join(format!("{track}.flac")),
                    &vec![*fill; frames * BYTES_PER_SECTOR],
                );
                lines.push_str(&format!(
                    "copy /Y \"%~dp0{track}.flac\" \"pcm\\{track}.flac\" >nul\r\n"
                ));
            }
            lines
        }
    }

    /// 假 FLAC→WAV 解码器：把假 cyanrip 写出的 `.flac`（内容就是预置的规范 WAV
    /// 字节）原样复制为 `.wav`，并记录每次调用。
    ///
    /// 这样既保持「cyanrip 产物扩展名是 flac」的新契约，又让既有 PCM 内容/长度
    /// 断言完全不变；真实 flac.exe 的行为由 [`FlacExecutableDecoder`] 的独立测试
    /// 和 `#[ignore]` 真机门禁测试覆盖。
    #[derive(Clone, Default)]
    struct FakeDecoder {
        calls: Arc<Mutex<Vec<(PathBuf, PathBuf)>>>,
        /// 指定轨道号解码失败（模拟 flac.exe 非 0 退出）。
        fail_on_track: Option<u8>,
        /// 失败前先写一个半成品 WAV（验证失败清理）。
        write_partial_before_failure: bool,
        /// 首次成功解码后置真的取消标志（验证解码阶段取消契约）。
        cancel_after_first_decode: Option<Arc<AtomicBool>>,
    }

    impl FakeDecoder {
        fn new() -> Self {
            Self::default()
        }

        fn failing_on(track: u8) -> Self {
            Self {
                fail_on_track: Some(track),
                write_partial_before_failure: true,
                ..Self::default()
            }
        }

        fn with_cancel_after_first_decode(mut self, flag: Arc<AtomicBool>) -> Self {
            self.cancel_after_first_decode = Some(flag);
            self
        }

        fn calls(&self) -> Vec<(PathBuf, PathBuf)> {
            self.calls.lock().expect("decoder calls lock").clone()
        }
    }

    impl FlacToWavDecoder for FakeDecoder {
        fn decode_to_wav(&self, flac: &Path, wav: &Path) -> Result<(), String> {
            self.calls
                .lock()
                .expect("decoder calls lock")
                .push((flac.to_path_buf(), wav.to_path_buf()));
            let track = flac
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<u8>().ok());
            if self.fail_on_track.is_some() && track == self.fail_on_track {
                if self.write_partial_before_failure {
                    let _ = fs::write(wav, b"partial-wav");
                }
                return Err(format!("fake decoder 模拟解码失败（轨道 {track:?}）"));
            }
            fs::copy(flac, wav)
                .map(|_| ())
                .map_err(|error| format!("fake decoder 复制失败：{error}"))?;
            if let Some(flag) = &self.cancel_after_first_decode {
                flag.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    /// 批量生成每轨假 FLAC 的 PowerShell 单行命令（batch 里用；不依赖外部文件）。
    ///
    /// `specs` 为 `(轨道号, 帧数, 填充字节)`；写出的 `.flac` 内容是规范 16-bit
    /// stereo 44.1 kHz WAV（fake 解码器原样复制成 `.wav`，内容/长度断言不变）。
    /// 填充字节相同即可用于断言内容。
    fn powershell_write_track_flacs(specs: &[(u8, u64, u8)]) -> String {
        const PS_PREFIX: &str = concat!(
            "$e=[Text.Encoding]::ASCII; ",
            "function W($p,$n,$b){",
            "$d=New-Object byte[] (44+$n*2352); ",
            "[Array]::Copy($e.GetBytes('RIFF'),0,$d,0,4); ",
            "[BitConverter]::GetBytes([uint32](36+$n*2352)).CopyTo($d,4); ",
            "[Array]::Copy($e.GetBytes('WAVE'),0,$d,8,4); ",
            "[Array]::Copy($e.GetBytes('fmt '),0,$d,12,4); ",
            "[BitConverter]::GetBytes([uint32]16).CopyTo($d,16); ",
            "[BitConverter]::GetBytes([uint16]1).CopyTo($d,20); ",
            "[BitConverter]::GetBytes([uint16]2).CopyTo($d,22); ",
            "[BitConverter]::GetBytes([uint32]44100).CopyTo($d,24); ",
            "[BitConverter]::GetBytes([uint32]176400).CopyTo($d,28); ",
            "[BitConverter]::GetBytes([uint16]4).CopyTo($d,32); ",
            "[BitConverter]::GetBytes([uint16]16).CopyTo($d,34); ",
            "[Array]::Copy($e.GetBytes('data'),0,$d,36,4); ",
            "[BitConverter]::GetBytes([uint32]($n*2352)).CopyTo($d,40); ",
            "if($b -ge 0){for($i=44;$i -lt $d.Length;$i++){$d[$i]=$b}}; ",
            "[IO.File]::WriteAllBytes($p,$d)}; ",
        );
        let mut calls = String::new();
        for (track, frames, fill) in specs {
            calls.push_str(&format!("W 'pcm\\{track}.flac' {frames} {fill}; "));
        }
        format!("powershell -NoProfile -ExecutionPolicy Bypass -Command \"{PS_PREFIX}{calls}\"")
    }

    /// batch `echo` 行（`%` 需转义为 `%%`）。
    fn echo_line(text: &str) -> String {
        format!("echo {}\r\n", text.replace('%', "%%"))
    }

    fn progress_line(track: u8, percent: f64) -> String {
        echo_line(&format!(
            "Ripping and encoding track {track}, progress - {percent:.2}%"
        ))
    }

    fn finished_line(track: u8, had_errors: bool) -> String {
        if had_errors {
            echo_line(&format!("Track {track} ripped and encoded with errors."))
        } else {
            echo_line(&format!("Track {track} ripped and encoded successfully!"))
        }
    }

    fn run_disc(
        backend: &mut CyanripBackend,
        toc: &Toc,
        settings: &ReadSettings,
    ) -> (Result<CapturedDisc, BackendError>, Vec<RipProgress>) {
        let mut events = Vec::new();
        let result = backend.read_disc(
            "E:",
            toc,
            settings,
            &mut |progress| events.push(progress),
            &|| false,
        );
        (result, events)
    }

    /* --------------------------- 命令构造测试 --------------------------- */

    #[test]
    fn build_invocation_has_all_expected_args() {
        let backend = CyanripBackend::new("cyanrip.exe");
        let toc = tiny_toc();
        let settings = ReadSettings {
            read_offset: -667,
            paranoia_level: 2,
            max_retries: 20,
            // R226：生产默认不传 -O；本测试显式开启以钉死「开启时参数包含 -O」。
            overread_leadin_leadout: true,
            ..ReadSettings::default()
        };
        let invocation = backend
            .build_invocation(
                "E:",
                &toc,
                &settings,
                Path::new("C:/tmp/rip"),
                CyanripFormat::Flac,
            )
            .unwrap();
        assert_eq!(invocation.program, PathBuf::from("cyanrip.exe"));
        assert_eq!(invocation.working_dir, PathBuf::from("C:/tmp/rip"));
        assert_eq!(invocation.pcm_dir, PathBuf::from("C:/tmp/rip").join("pcm"));
        assert_eq!(invocation.format, CyanripFormat::Flac);

        // 关键参数逐项断言（顺序稳定）。
        let joined = invocation.args.join(" ");
        for needle in [
            "-d E:",
            "-s -667",
            "-P 2",
            "-r 20",
            "-O",
            "-N",
            "-A",
            "-U",
            "-G",
            "-K",
            "-W",
            "-o flac",
            "-D pcm",
            "-F {track}",
            "-L cyanrip",
            "-M cyanrip",
        ] {
            assert!(joined.contains(needle), "缺少参数 {needle:?}：{joined}");
        }
        // cyanrip 0.9.3.1 没有 -X / -B：传了会直接退出 1（真机 R80）。
        assert!(
            !invocation.args.iter().any(|arg| arg == "-X" || arg == "-B"),
            "不得传 cyanrip 不支持的参数：{:?}",
            invocation.args
        );
        // 顺序：设备/读取参数在输出参数之前。
        let position = |flag: &str| {
            invocation
                .args
                .iter()
                .position(|arg| arg == flag)
                .unwrap_or_else(|| panic!("missing {flag}"))
        };
        assert!(position("-d") < position("-o"));
        assert!(position("-P") < position("-o"));
        assert!(position("-o") < position("-D"));
        // R83：cyanrip 0.9.3 的 `-o` 只支持编码格式（flac/opus/mp3/vorbis/aac/alac），
        // **不支持 wav**；必须固定 `flac`（`-o wav` 真机直接 `Invalid format "wav"`）。
        assert_eq!(invocation.args[position("-o") + 1], "flac");
        assert!(!joined.contains("-o wav"), "{joined}");

        // `-s 0` 也必须显式出现（cyanrip 未给 -s 会 "Offset is unset!" 退出 1）。
        let zero_offset = backend
            .build_invocation(
                "\\\\.\\E:",
                &toc,
                &ReadSettings::default(),
                Path::new("out"),
                CyanripFormat::Flac,
            )
            .unwrap();
        let joined = zero_offset.args.join(" ");
        assert!(joined.contains("-s 0"), "{joined}");
        assert!(
            joined.contains("-d \\\\.\\E:"),
            "drive 必须原样透传：{joined}"
        );
        // 无 HTOA 候选时不应拆 pregap。
        assert!(!joined.contains("-p 1=track"));
        // 其它默认值：paranoia=3、retries=10。
        assert!(joined.contains("-P 3"));
        assert!(joined.contains("-r 10"));
    }

    #[test]
    fn build_invocation_omits_repeat_flag_when_disabled() {
        // R225：repeat_rips=0（Master 单遍校验）不得传 `-Z`（多遍重复读会触发真机
        // CD_READ_STALL）；1 同样不传（产品层已拒绝 1）；>=2 必须传且带上限。
        let backend = CyanripBackend::new("cyanrip.exe");
        let toc = tiny_toc();
        for repeat in [0u8, 1] {
            let settings = ReadSettings {
                repeat_rips: repeat,
                ..ReadSettings::default()
            };
            let invocation = backend
                .build_invocation(
                    "E:",
                    &toc,
                    &settings,
                    Path::new("out"),
                    CyanripFormat::Flac,
                )
                .unwrap();
            assert!(
                !invocation.args.iter().any(|arg| arg == "-Z"),
                "repeat_rips={repeat} 不得传 -Z：{:?}",
                invocation.args
            );
        }
        let enabled = ReadSettings {
            repeat_rips: 2,
            ..ReadSettings::default()
        };
        let invocation = backend
            .build_invocation("E:", &toc, &enabled, Path::new("out"), CyanripFormat::Flac)
            .unwrap();
        let position = invocation
            .args
            .iter()
            .position(|arg| arg == "-Z")
            .expect("repeat_rips=2 必须传 -Z");
        assert_eq!(invocation.args[position + 1], "2");
    }

    #[test]
    fn build_invocation_raises_max_retries_to_repeat_plus_one() {
        // M2：-Z N 至少需要 N+1 轮验证读取；-r 小于该值时 cyanrip 会在完成必需
        // 重复读前中止，因此有效 -r 必须被提升。
        let backend = CyanripBackend::new("cyanrip.exe");
        let toc = tiny_toc();
        let settings = ReadSettings {
            max_retries: 4,
            repeat_rips: 4,
            ..ReadSettings::default()
        };
        let invocation = backend
            .build_invocation("E:", &toc, &settings, Path::new("out"), CyanripFormat::Flac)
            .unwrap();
        let position = invocation
            .args
            .iter()
            .position(|arg| arg == "-r")
            .expect("-r 必须存在");
        assert_eq!(
            invocation.args[position + 1],
            "5",
            "repeat_rips=4 时 -r 至少为 5：{:?}",
            invocation.args
        );
        // 已经满足下限时保持用户值（不无谓提高）。
        let settings = ReadSettings {
            max_retries: 10,
            repeat_rips: 2,
            ..ReadSettings::default()
        };
        let invocation = backend
            .build_invocation("E:", &toc, &settings, Path::new("out"), CyanripFormat::Flac)
            .unwrap();
        let position = invocation.args.iter().position(|arg| arg == "-r").unwrap();
        assert_eq!(invocation.args[position + 1], "10");
    }

    #[test]
    fn build_invocation_prepends_track_zero_for_mixed_mode_htoa() {
        // M6②：混合盘必须显式 -l；有 HTOA 候选时要同时列上 track 0，否则
        // `-p 1=track` 生成 HTOA 文件也不会被抓取。
        let backend = CyanripBackend::new("cyanrip.exe");
        let toc = Toc::from_layout(
            &[
                (200, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
                (45_000, TrackKind::Data, None),
            ],
            50_000,
        )
        .unwrap()
        .with_audio_leadout_override(33_600)
        .unwrap();
        assert!(toc.htoa_candidate().is_some());
        let settings = ReadSettings {
            capture_htoa: true,
            ..ReadSettings::default()
        };
        let invocation = backend
            .build_invocation("E:", &toc, &settings, Path::new("out"), CyanripFormat::Flac)
            .unwrap();
        let joined = invocation.args.join(" ");
        assert!(
            joined.contains("-l 0,1,2"),
            "混合模式 HTOA 必须把 0 放进 -l：{joined}"
        );
        assert!(joined.contains("-p 1=track"), "{joined}");
        // capture_htoa=false 时不添加 0（用户明确不保留 HTOA）。
        let settings = ReadSettings {
            capture_htoa: false,
            ..ReadSettings::default()
        };
        let invocation = backend
            .build_invocation("E:", &toc, &settings, Path::new("out"), CyanripFormat::Flac)
            .unwrap();
        let joined = invocation.args.join(" ");
        assert!(joined.contains("-l 1,2"), "{joined}");
        assert!(!joined.contains("-l 0,1,2"), "{joined}");
    }

    #[test]
    fn build_invocation_uses_track_list_for_mixed_disc() {
        let backend = CyanripBackend::new("cyanrip.exe");
        // CD-Extra 的音频区在 LBA 100 结束，下一 session 的数据轨起点为 11500。
        let toc = Toc::from_layout(
            &[(0, TrackKind::Audio, None), (11_500, TrackKind::Data, None)],
            11_600,
        )
        .unwrap()
        .with_audio_leadout_override(100)
        .unwrap();
        let invocation = backend
            .build_invocation(
                "E:",
                &toc,
                &ReadSettings::default(),
                Path::new("out"),
                CyanripFormat::Flac,
            )
            .unwrap();
        let joined = invocation.args.join(" ");
        assert!(joined.contains("-l 1"), "混合盘应只抓音频轨：{joined}");
        assert!(
            !invocation.args.iter().any(|arg| arg == "-X" || arg == "-B"),
            "不得传 cyanrip 不支持参数：{:?}",
            invocation.args
        );
        // 纯 Audio CD 不应带 -l（避免影响 HTOA track 0）。
        let pure = backend
            .build_invocation(
                "E:",
                &tiny_toc(),
                &ReadSettings::default(),
                Path::new("out"),
                CyanripFormat::Flac,
            )
            .unwrap();
        assert!(!pure.args.iter().any(|arg| arg == "-l"), "{:?}", pure.args);
    }

    #[test]
    fn build_invocation_supports_flac_and_htoa_split() {
        let backend = CyanripBackend::new("cyanrip.exe");
        let toc = htoa_toc();
        let invocation = backend
            .build_invocation(
                "E:",
                &toc,
                &ReadSettings::default(),
                Path::new("out"),
                CyanripFormat::Flac,
            )
            .unwrap();
        let joined = invocation.args.join(" ");
        assert!(joined.contains("-o flac"), "{joined}");
        assert!(
            joined.contains("-p 1=track"),
            "HTOA 候选应拆 pregap：{joined}"
        );

        // capture_htoa = false 时即使有候选也不拆。
        let no_htoa = backend
            .build_invocation(
                "E:",
                &toc,
                &ReadSettings {
                    capture_htoa: false,
                    ..ReadSettings::default()
                },
                Path::new("out"),
                CyanripFormat::Flac,
            )
            .unwrap();
        assert!(!no_htoa.args.join(" ").contains("-p 1=track"));
    }

    #[test]
    fn build_invocation_rejects_paranoia_above_max() {
        let backend = CyanripBackend::new("cyanrip.exe");
        let error = backend
            .build_invocation(
                "E:",
                &tiny_toc(),
                &ReadSettings {
                    paranoia_level: 4,
                    ..ReadSettings::default()
                },
                Path::new("out"),
                CyanripFormat::Flac,
            )
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::NotSupported);
        assert!(error.message.contains("0..=3"));
    }

    #[test]
    fn build_invocation_omits_overread_flag_when_disabled() {
        let backend = CyanripBackend::new("cyanrip.exe");
        let invocation = backend
            .build_invocation(
                "E:",
                &tiny_toc(),
                &ReadSettings {
                    overread_leadin_leadout: false,
                    ..ReadSettings::default()
                },
                Path::new("out"),
                CyanripFormat::Flac,
            )
            .unwrap();
        assert!(!invocation.args.iter().any(|arg| arg == "-O"));
    }

    /* --------------------------- 全链路测试 ----------------------------- */

    #[test]
    fn run_output_collects_repeat_read_checks_and_estimated_error_positions() {
        // R103：直接喂 RunOutput（不起进程），断言 -Z 观测与估算错误位置。
        let toc = tiny_toc();
        let mut run = RunOutput::default();
        let mut noop = |_progress: crate::cd::backend::RipProgress| {};
        // 轨 1 读到 50% 时出现 1 个错误 → 估算 LBA = 0 + 5 - 1 = 4。
        run.absorb(
            CyanripEvent::Progress(TrackProgress {
                track_number: 1,
                percent: 50.0,
                errors: 1,
            }),
            &toc,
            &mut noop,
        );
        // 三轮完整读取，CRC 一致（`-Z 2`）。
        for (kind, matches, crc) in [
            (RepeatRipKind::Repeating, 0u32, 0x1234_ABCDu32),
            (RepeatRipKind::Repeating, 1, 0x1234_ABCD),
            (RepeatRipKind::Done, 2, 0x1234_ABCD),
        ] {
            run.absorb(
                CyanripEvent::RepeatCheck(RepeatRipCheck {
                    track_number: Some(1),
                    kind,
                    matches,
                    required: 2,
                    crc: Some(crc),
                    repeat_limit: None,
                }),
                &toc,
                &mut noop,
            );
        }
        let verification = run
            .repeat_checks
            .get(&1)
            .map(RepeatReadTracker::finish)
            .expect("轨 1 应有 -Z 观测");
        assert_eq!(verification.passes, 3);
        assert_eq!(verification.required_matches, 2);
        assert!(verification.consistent());
        assert!((verification.track_quality_percent() - 100.0).abs() < f64::EPSILON);
        assert_eq!(verification.output_crc, Some(0x1234_ABCD));

        // 估算位置按轨记录且与 TOC start_lba 相加（轨 1 start = 0）。
        assert_eq!(run.per_track_error_lbas.get(&1), Some(&vec![4u32]));
        let error = classify_exit_failure(Some(1), &run);
        assert_eq!(error.read_failure.unwrap().estimated_lbas[&1], vec![4]);
        let message = error.message;
        assert!(
            message.contains(ESTIMATED_ERROR_POSITION_MARKER),
            "{message}"
        );
        assert!(message.contains("轨道 1 ≈ LBA 4"), "{message}");
        assert!(message.contains("不是精确扇区号"), "{message}");
    }

    #[test]
    fn run_output_estimated_positions_are_bounded_and_use_track_start() {
        // 轨 2（tiny_toc：轨道号 2 start_lba = 10）读到 100% 时累计 9 个错误：
        // 每轨最多记录 MAX_ESTIMATED_ERROR_LBAS 条，LBA = 10 + 10 - 1 = 19。
        let toc = tiny_toc();
        let mut run = RunOutput::default();
        let mut noop = |_progress: crate::cd::backend::RipProgress| {};
        run.absorb(
            CyanripEvent::Progress(TrackProgress {
                track_number: 2,
                percent: 100.0,
                errors: 9,
            }),
            &toc,
            &mut noop,
        );
        let lbas = run.per_track_error_lbas.get(&2).expect("轨 2 应有估算位置");
        assert_eq!(lbas.len(), MAX_ESTIMATED_ERROR_LBAS, "每轨记录必须有机上限");
        assert!(lbas.iter().all(|lba| *lba == 19));
        // 错误计数不重复增长（同一进度不再新增位置）。
        run.absorb(
            CyanripEvent::Progress(TrackProgress {
                track_number: 2,
                percent: 100.0,
                errors: 9,
            }),
            &toc,
            &mut noop,
        );
        assert_eq!(
            run.per_track_error_lbas.get(&2).map(Vec::len),
            Some(MAX_ESTIMATED_ERROR_LBAS)
        );
    }

    #[test]
    fn read_disc_full_chain_attaches_repeat_read_verification() {
        // R103 全链路：fake cyanrip 输出 -Z 重复读取行 → CapturedTrack 携带一致性。
        let fake = FakeCyanrip::new("repeat-reads");
        let script = [
            "if not exist pcm mkdir pcm".to_string(),
            powershell_write_track_flacs(&[(1, 10, 0x00), (2, 10, 0xAB)]),
            echo_line("Ripping track 1, progress - 0.00%"),
            echo_line("Ripping track 1, progress - 100.00%"),
            echo_line("Repeating ripping (0 out of 2 matches for current checksum 1234ABCD)"),
            echo_line("Ripping track 1, progress - 100.00%"),
            echo_line("Repeating ripping (1 out of 2 matches for current checksum 1234ABCD)"),
            echo_line("Ripping track 1, progress - 100.00%"),
            echo_line("Done; (2 out of 2 matches for current checksum 1234ABCD)"),
            finished_line(1, false),
            progress_line(2, 100.0),
            finished_line(2, false),
            "exit /b 0".to_string(),
        ]
        .join("\r\n")
            + "\r\n";
        fake.write_script(&script);
        let toc = tiny_toc();
        let mut backend = fake.backend();
        let (result, _events) = run_disc(&mut backend, &toc, &ReadSettings::default());
        let captured = result.expect("fake cyanrip 抓轨应成功");
        let track1 = captured.track(1).expect("轨道 1");
        let verification = track1
            .read_verification
            .as_ref()
            .expect("轨 1 应有 -Z 重复读取观测");
        assert_eq!(verification.passes, 3);
        assert!(verification.consistent());
        assert!((verification.track_quality_percent() - 100.0).abs() < f64::EPSILON);
        // 轨 2 没有 -Z 行 → 不携带观测（不伪造一致性）。
        assert!(
            captured
                .track(2)
                .expect("轨道 2")
                .read_verification
                .is_none()
        );
    }

    #[test]
    fn read_disc_full_chain_with_fake_cyanrip() {
        let fake = FakeCyanrip::new("success");
        let script = format!(
            "if not exist pcm mkdir pcm\r\n{}\r\n{}\r\n{}\r\n{}\r\n{}\r\n{}\r\n{}\r\n{}\r\nexit /b 0\r\n",
            powershell_write_track_flacs(&[(1, 10, 0x00), (2, 10, 0xAB)]),
            echo_line("cyanrip 0.9.3.1 (fake)"),
            echo_line("Drive used: FAKE CD-RW"),
            progress_line(1, 0.0),
            progress_line(1, 100.0),
            finished_line(1, false),
            echo_line("  Preemphasis:   none detected"),
            format!("{}{}", progress_line(2, 100.0), finished_line(2, false)),
        );
        let script_path = fake.write_script(&script).to_path_buf();
        assert_eq!(script_path, fake.script());

        let toc = tiny_toc();
        let mut backend = fake.backend();
        let (result, events) = run_disc(&mut backend, &toc, &ReadSettings::default());
        let captured = result.expect("fake cyanrip 抓轨应成功");

        assert_eq!(captured.tracks.len(), 2);
        assert_eq!(captured.tracks[0].number, 1);
        assert_eq!(captured.tracks[0].pcm_le_bytes.len(), 10 * BYTES_PER_SECTOR);
        assert!(
            captured.tracks[0]
                .pcm_le_bytes
                .iter()
                .all(|byte| *byte == 0x00)
        );
        assert_eq!(captured.tracks[1].number, 2);
        assert_eq!(captured.tracks[1].pcm_le_bytes.len(), 10 * BYTES_PER_SECTOR);
        assert!(
            captured.tracks[1]
                .pcm_le_bytes
                .iter()
                .all(|byte| *byte == 0xAB)
        );
        assert!(captured.htoa_pcm.is_none());
        assert!(captured.pre_emphasis_tracks.is_empty());
        assert_eq!(captured.total_errors(), 0);

        // 进度事件：轨 1（0% / 100%）与轨 2（100%）。
        assert!(events.len() >= 3, "应至少收到 3 个进度事件：{events:?}");
        assert_eq!(events[0].track_number, 1);
        assert_eq!(events[0].frames_read, 0);
        assert_eq!(events[0].frames_total, 10);
        assert!(
            events
                .iter()
                .any(|event| event.track_number == 1 && event.frames_read == 10)
        );
        assert!(
            events
                .iter()
                .any(|event| event.track_number == 2 && event.frames_read == 10)
        );
        // 每轨进度单调不减。
        for track in [1u8, 2] {
            let frames: Vec<u64> = events
                .iter()
                .filter(|event| event.track_number == track)
                .map(|event| event.frames_read)
                .collect();
            assert!(frames.windows(2).all(|window| window[0] <= window[1]));
        }

        // 临时目录（含 WAV/CUE/log）必须已清理。
        assert!(!fake.scratch().exists(), "抓轨临时目录应已删除");
    }

    #[test]
    fn read_disc_captures_htoa_and_preemphasis() {
        let fake = FakeCyanrip::new("htoa");
        let toc = htoa_toc();
        let script = [
            "if not exist pcm mkdir pcm".to_string(),
            powershell_write_track_flacs(&[
                (0, 200, 0x5A),
                (1, 200, 0x00),
                (2, 50, 0x11),
                (3, 50, 0x22),
            ]),
            progress_line(0, 100.0),
            finished_line(0, false),
            progress_line(1, 100.0),
            finished_line(1, false),
            echo_line("  Preemphasis:   present (TOC)"),
            progress_line(2, 100.0),
            finished_line(2, false),
            echo_line("  Preemphasis:   none detected"),
            format!("{}{}", progress_line(3, 100.0), finished_line(3, false)),
            "exit /b 0".to_string(),
        ]
        .join("\r\n")
            + "\r\n";
        fake.write_script(&script);
        let mut backend = fake.backend();
        let (result, _events) = run_disc(&mut backend, &toc, &ReadSettings::default());
        let captured = result.expect("HTOA 抓轨应成功");

        let htoa = captured.htoa_pcm.expect("应回读 track 0 作为 HTOA PCM");
        assert_eq!(htoa.len(), 200 * BYTES_PER_SECTOR);
        assert!(htoa.iter().all(|byte| *byte == 0x5A));

        assert_eq!(captured.tracks.len(), 3);
        assert_eq!(
            captured
                .tracks
                .iter()
                .map(|track| track.number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            captured.tracks[0].pcm_le_bytes.len(),
            200 * BYTES_PER_SECTOR
        );
        assert_eq!(captured.tracks[1].pcm_le_bytes.len(), 50 * BYTES_PER_SECTOR);
        assert_eq!(captured.tracks[2].pcm_le_bytes.len(), 50 * BYTES_PER_SECTOR);
        // 只有轨 1 报告 present (TOC)；track 0（HTOA）不进入 TOC 轨道列表。
        assert_eq!(captured.pre_emphasis_tracks, vec![1]);
        assert!(!fake.scratch().exists());
    }

    #[test]
    fn read_disc_cancellation_kills_child_and_cleans_scratch() {
        let fake = FakeCyanrip::new("cancel");
        // 纯 batch 死循环（无 grandchild），用于验证 kill + 清理。
        fake.write_script("if not exist pcm mkdir pcm\r\n:loop\r\nset /a n+=1\r\ngoto loop\r\n");
        let mut backend = fake.backend();
        let toc = tiny_toc();
        let calls = AtomicUsize::new(0);
        let error = backend
            .read_disc("E:", &toc, &ReadSettings::default(), &mut |_| {}, &|| {
                calls.fetch_add(1, Ordering::SeqCst) >= 1
            })
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Cancelled);
        assert!(calls.load(Ordering::SeqCst) >= 2, "取消应被轮询到");
        assert!(!fake.scratch().exists(), "取消后临时目录必须清理");
    }

    #[test]
    fn cancellation_flag_before_start_returns_immediately() {
        let fake = FakeCyanrip::new("cancel-early");
        fake.write_script("exit /b 0\r\n");
        let mut backend = fake.backend();
        let error = backend
            .read_disc(
                "E:",
                &tiny_toc(),
                &ReadSettings::default(),
                &mut |_| {},
                &|| true,
            )
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Cancelled);
    }

    #[test]
    fn read_disc_maps_device_busy_error() {
        let fake = FakeCyanrip::new("busy");
        fake.write_script("echo Unable to open device: E:\r\nexit /b 3\r\n");
        let mut backend = fake.backend();
        let error = run_disc(&mut backend, &tiny_toc(), &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::DeviceBusy);
        assert!(
            error.message.contains("Unable to open device"),
            "{}",
            error.message
        );
        assert!(error.message.contains("退出码 3"));
        assert!(!fake.scratch().exists());
    }

    #[test]
    fn read_disc_maps_read_error() {
        let fake = FakeCyanrip::new("read-error");
        fake.write_script("echo Frame read failed!\r\necho Ripping errors: 2\r\nexit /b 1\r\n");
        let mut backend = fake.backend();
        let error = run_disc(&mut backend, &tiny_toc(), &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::ReadError);
        assert!(error.message.contains("读帧失败 1 次"), "{}", error.message);
        assert!(
            error.message.contains("Ripping errors: 2"),
            "{}",
            error.message
        );
    }

    #[test]
    fn read_disc_maps_io_and_unknown_stderr_errors() {
        let io_fake = FakeCyanrip::new("io-error");
        io_fake.write_script(
            "echo Couldn't open path \"out\\pcm\" for writing: No space!\r\nexit /b 1\r\n",
        );
        let mut io_backend = io_fake.backend();
        let error = run_disc(&mut io_backend, &tiny_toc(), &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Io);

        let unknown = FakeCyanrip::new("unknown-error");
        unknown.write_script("echo boom 1>&2\r\nexit /b 2\r\n");
        let mut unknown_backend = unknown.backend();
        let error = run_disc(&mut unknown_backend, &tiny_toc(), &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Internal);
        assert!(error.message.contains("boom"), "{}", error.message);
    }

    #[test]
    fn read_disc_reports_missing_products() {
        let fake = FakeCyanrip::new("no-products");
        fake.write_script("if not exist pcm mkdir pcm\r\nexit /b 0\r\n");
        let mut backend = fake.backend();
        let error = run_disc(&mut backend, &tiny_toc(), &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::ReadError);
        assert!(error.message.contains("未产出轨道 1"), "{}", error.message);
    }

    #[test]
    fn read_disc_rejects_mismatched_pcm_length() {
        let fake = FakeCyanrip::new("short-pcm");
        let script = format!(
            "if not exist pcm mkdir pcm\r\n{}\r\n{}\r\nexit /b 0\r\n",
            powershell_write_track_flacs(&[(1, 5, 0x00), (2, 10, 0x00)]),
            finished_line(1, false),
        );
        fake.write_script(&script);
        let mut backend = fake.backend();
        let error = run_disc(&mut backend, &tiny_toc(), &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::ReadError);
        assert!(
            error.message.contains("PCM 长度不匹配"),
            "{}",
            error.message
        );
    }

    /* -------- R83：cyanrip -o flac + flac.exe 解码回 WAV（真机修复） -------- */

    /// R83 核心链路：cyanrip 写 `pcm/*.flac` → 注入的 fake 解码器逐轨解码为
    /// `pcm/*.wav` → 既有 WAV 回读/长度校验。
    #[test]
    fn read_disc_decodes_each_flac_product_with_injected_decoder() {
        let fake = FakeCyanrip::new("decode-chain");
        let script = format!(
            "if not exist pcm mkdir pcm\r\n{}\r\n{}\r\n{}\r\n{}\r\n{}\r\nexit /b 0\r\n",
            powershell_write_track_flacs(&[(1, 10, 0x00), (2, 10, 0xAB)]),
            progress_line(1, 100.0),
            finished_line(1, false),
            progress_line(2, 100.0),
            finished_line(2, false),
        );
        fake.write_script(&script);
        let decoder = FakeDecoder::new();
        let mut backend = fake.backend_with_decoder(Box::new(decoder.clone()));
        let captured = run_disc(&mut backend, &tiny_toc(), &ReadSettings::default())
            .0
            .expect("cyanrip -o flac + 本地解码应成功");
        assert_eq!(captured.tracks.len(), 2);
        assert_eq!(captured.tracks[1].pcm_le_bytes.len(), 10 * BYTES_PER_SECTOR);

        // 解码器必须是「每轨 flac → 同目录同名 .wav」，且两轨都调用。
        let calls = decoder.calls();
        assert_eq!(calls.len(), 2, "每轨 FLAC 都应解码：{calls:?}");
        let names: Vec<(String, String)> = calls
            .iter()
            .map(|(flac, wav)| {
                (
                    flac.file_name().unwrap().to_string_lossy().into_owned(),
                    wav.file_name().unwrap().to_string_lossy().into_owned(),
                )
            })
            .collect();
        assert_eq!(
            names,
            vec![
                ("1.flac".to_string(), "1.wav".to_string()),
                ("2.flac".to_string(), "2.wav".to_string()),
            ],
            "解码输入必须是 cyanrip 的 FLAC、输出是 WAV"
        );
        // 临时目录（FLAC + 解码出的 WAV）必须已清理。
        assert!(!fake.scratch().exists());
    }

    /// R83：缺 flac.exe 必须在启动 cyanrip 之前快速失败（含安装指引），
    /// 不能白读整盘后才发现无法解码。
    #[test]
    fn read_disc_missing_flac_fails_before_spawning_cyanrip() {
        let fake = FakeCyanrip::new("missing-flac");
        let marker = fake.dir().join("cyanrip-ran.marker");
        fake.write_script(&format!(
            "echo ran > \"{}\"\r\nexit /b 0\r\n",
            marker.display()
        ));
        let mut backend = CyanripBackend::new(fake.script())
            .with_scratch_root(fake.scratch())
            .with_flac_executable(fake.dir().join("missing-flac.exe"));
        let error = run_disc(&mut backend, &tiny_toc(), &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Internal);
        for needle in ["缺少 flac.exe", "-o wav", "BLUSHIFT_FLAC_EXE", "安装"] {
            assert!(
                error.message.contains(needle),
                "缺 {needle:?}：{}",
                error.message
            );
        }
        assert!(
            !marker.exists(),
            "缺 flac.exe 时不得启动 cyanrip（已白读整盘才报错是回归）"
        );
        assert!(!fake.scratch().exists(), "失败路径必须清理临时目录");
    }

    /// R83：解码失败 → `Internal`（带解码器原因），临时目录/半成品 WAV 清理。
    #[test]
    fn read_disc_decoder_failure_reports_internal_and_cleans_scratch() {
        let fake = FakeCyanrip::new("decoder-failure");
        let script = format!(
            "if not exist pcm mkdir pcm\r\n{}\r\n{}\r\n{}\r\nexit /b 0\r\n",
            powershell_write_track_flacs(&[(1, 10, 0x00), (2, 10, 0x00)]),
            finished_line(1, false),
            finished_line(2, false),
        );
        fake.write_script(&script);
        let decoder = FakeDecoder::failing_on(2);
        let mut backend = fake.backend_with_decoder(Box::new(decoder));
        let error = run_disc(&mut backend, &tiny_toc(), &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Internal);
        assert!(
            error.message.contains("解码 cyanrip FLAC 产物失败"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("fake decoder 模拟解码失败"),
            "{}",
            error.message
        );
        assert!(!fake.scratch().exists(), "解码失败必须清理临时目录");
    }

    #[test]
    fn decode_flac_products_decodes_htoa_and_audio_tracks_to_wav() {
        let dir = TempDir::new("decode-products");
        let pcm_dir = dir.join("pcm");
        fs::create_dir_all(&pcm_dir).unwrap();
        fs::write(pcm_dir.join("0.flac"), b"htoa-flac").unwrap();
        fs::write(pcm_dir.join("1.flac"), b"audio-flac").unwrap();
        fs::write(pcm_dir.join("cyanrip.cue"), b"CUE").unwrap();
        fs::write(pcm_dir.join("cyanrip.log"), b"LOG").unwrap();
        let products = discover_products(&pcm_dir).unwrap();
        let decoder = FakeDecoder::new();
        let wav_products =
            decode_flac_products(&decoder, &products, &|| false).expect("逐轨解码应成功");
        assert_eq!(wav_products.len(), 2, "只解码 FLAC 产物（跳过 CUE/log）");
        assert!(
            wav_products
                .iter()
                .all(|product| product.kind == ProductKind::Wav)
        );
        assert_eq!(
            wav_products
                .iter()
                .map(|product| product.track_number)
                .collect::<Vec<_>>(),
            vec![Some(0), Some(1)]
        );
        assert!(
            wav_products
                .iter()
                .all(|product| product.path.extension().unwrap() == "wav"),
            "解码产物扩展名必须是 .wav：{wav_products:?}"
        );
        let calls = decoder.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, pcm_dir.join("0.flac"));
        assert_eq!(calls[0].1, pcm_dir.join("0.wav"));
        assert_eq!(calls[1].0, pcm_dir.join("1.flac"));
        assert_eq!(calls[1].1, pcm_dir.join("1.wav"));
    }

    #[test]
    fn decode_flac_products_reports_unparsable_track_number() {
        let dir = TempDir::new("decode-unparsable");
        let pcm_dir = dir.join("pcm");
        fs::create_dir_all(&pcm_dir).unwrap();
        fs::write(pcm_dir.join("cyanrip.flac"), b"x").unwrap();
        let products = discover_products(&pcm_dir).unwrap();
        let error = decode_flac_products(&FakeDecoder::new(), &products, &|| false).unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Internal);
        assert!(
            error
                .message
                .contains("无法从 cyanrip FLAC 产物文件名解析轨道号"),
            "{}",
            error.message
        );
    }

    #[test]
    fn decode_flac_products_respects_cancellation_before_each_track() {
        let dir = TempDir::new("decode-cancel");
        let pcm_dir = dir.join("pcm");
        fs::create_dir_all(&pcm_dir).unwrap();
        fs::write(pcm_dir.join("1.flac"), b"first").unwrap();
        fs::write(pcm_dir.join("2.flac"), b"second").unwrap();
        let products = discover_products(&pcm_dir).unwrap();

        // 已经取消：连第一轨都不应启动 flac.exe。
        let decoder = FakeDecoder::new();
        let error = decode_flac_products(&decoder, &products, &|| true).unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Cancelled);
        assert!(decoder.calls().is_empty(), "取消后不得再启动 flac.exe");

        // 解码第一轨期间取消：第一轨解出后、第二轨前必须停止（不吞掉取消）。
        let cancel = Arc::new(AtomicBool::new(false));
        let decoder = FakeDecoder::new().with_cancel_after_first_decode(cancel.clone());
        let error = decode_flac_products(&decoder, &products, &|| cancel.load(Ordering::SeqCst))
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Cancelled);
        assert_eq!(
            decoder.calls().len(),
            1,
            "取消后不得继续解码剩余轨道：{:?}",
            decoder.calls()
        );
    }

    #[test]
    fn decode_flac_products_cleans_partial_wav_on_failure() {
        let dir = TempDir::new("decode-partial");
        let pcm_dir = dir.join("pcm");
        fs::create_dir_all(&pcm_dir).unwrap();
        fs::write(pcm_dir.join("1.flac"), b"x").unwrap();
        let products = discover_products(&pcm_dir).unwrap();
        let error =
            decode_flac_products(&FakeDecoder::failing_on(1), &products, &|| false).unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Internal);
        assert!(
            !pcm_dir.join("1.wav").exists(),
            "解码失败必须删除半成品 WAV"
        );
    }

    /// 生产解码器：确实以 `-d -f -s -o <wav> <flac>` 调用（测试构建允许 .cmd 替身）。
    #[test]
    #[cfg(windows)]
    fn flac_executable_decoder_runs_flac_and_writes_wav() {
        let dir = TempDir::new("flac-decoder-ok");
        let input = dir.join("1.flac");
        let payload = b"fake-flac-payload";
        fs::write(&input, payload).unwrap();
        let output = dir.join("1.wav");
        let script = dir.join("flac.cmd");
        fs::write(
            &script,
            concat!(
                "@echo off\r\n",
                "if not \"%1\"==\"-d\" exit /b 11\r\n",
                "if not \"%2\"==\"-f\" exit /b 12\r\n",
                "if not \"%3\"==\"-s\" exit /b 13\r\n",
                "if not \"%4\"==\"-o\" exit /b 14\r\n",
                "copy /y \"%~6\" \"%~5\" >nul\r\n",
                "exit /b 0\r\n",
            ),
        )
        .unwrap();
        let decoder = FlacExecutableDecoder::new(&script);
        decoder
            .decode_to_wav(&input, &output)
            .expect("假 flac 应成功");
        assert_eq!(fs::read(&output).unwrap(), payload);
        assert_eq!(decoder.executable(), script.as_path());
    }

    #[test]
    #[cfg(windows)]
    fn flac_executable_decoder_reports_nonzero_exit_and_stderr() {
        let dir = TempDir::new("flac-decoder-fail");
        let script = dir.join("flac.cmd");
        fs::write(
            &script,
            "@echo off\r\necho flac decode boom 1>&2\r\nexit /b 5\r\n",
        )
        .unwrap();
        let decoder = FlacExecutableDecoder::new(&script);
        let error = decoder
            .decode_to_wav(&dir.join("1.flac"), &dir.join("1.wav"))
            .unwrap_err();
        assert!(error.contains("退出码 5"), "{error}");
        assert!(error.contains("flac decode boom"), "{error}");
    }

    #[test]
    fn flac_executable_decoder_reports_missing_executable() {
        let dir = TempDir::new("flac-decoder-missing");
        let decoder = FlacExecutableDecoder::new(dir.join("nope-flac.exe"));
        let error = decoder
            .decode_to_wav(&dir.join("1.flac"), &dir.join("1.wav"))
            .unwrap_err();
        assert!(error.contains("flac.exe 不存在"), "{error}");
    }

    #[test]
    fn missing_flac_error_contains_install_guidance() {
        let error = missing_flac_error(None);
        assert_eq!(error.kind, BackendErrorKind::Internal);
        for needle in [
            "缺少 flac.exe",
            "-o wav",
            "BLUSHIFT_FLAC_EXE",
            "安装 flac 组件",
        ] {
            assert!(
                error.message.contains(needle),
                "缺 {needle:?}：{}",
                error.message
            );
        }
        let explicit = missing_flac_error(Some(Path::new("D:/tools/flac.exe")));
        assert!(explicit.message.contains("D:/tools/flac.exe"));
    }

    /// R83 真机证据回归（默认 `#[ignore]`，不运行外部程序）：用 `BLUSHIFT_FLAC_EXE`
    /// 指向的官方 flac.exe 编码确定性 PCM → 再用生产 [`FlacExecutableDecoder`] 解码，
    /// 断言回读的 WAV `data` 与原始 PCM 逐字节一致（真机 2 轨 13311/16761 帧同结论）。
    #[test]
    #[ignore = "真实 flac.exe 编解码门禁：设置 BLUSHIFT_FLAC_EXE 后手动运行 --ignored"]
    fn real_flac_executable_decode_roundtrip_byte_exact() {
        let Ok(flac) = std::env::var("BLUSHIFT_FLAC_EXE") else {
            return;
        };
        let dir = TempDir::new("real-flac");
        let frames = 64u32;
        let mut raw = Vec::with_capacity(frames as usize * BYTES_PER_SECTOR);
        for frame in 0..frames {
            for index in 0..BYTES_PER_SECTOR as u32 {
                raw.push(((frame * 31 + index * 7) % 251) as u8);
            }
        }
        let raw_path = dir.join("raw.pcm");
        fs::write(&raw_path, &raw).unwrap();
        let flac_path = dir.join("1.flac");
        let encoded = Command::new(&flac)
            .args(["-s", "-f", "-o"])
            .arg(&flac_path)
            .args([
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
                "--channels=2",
                "--bps=16",
                "--sample-rate=44100",
            ])
            .arg(&raw_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("运行 flac.exe 编码");
        assert!(encoded.success(), "flac.exe 编码失败");
        let wav_path = dir.join("1.wav");
        FlacExecutableDecoder::new(&flac)
            .decode_to_wav(&flac_path, &wav_path)
            .expect("flac.exe 解码失败");
        let pcm = wav_pcm_from_file(&wav_path).expect("解析解码出的 WAV");
        assert_eq!(pcm.len(), raw.len(), "解码 PCM 长度必须等于原始 PCM");
        assert_eq!(pcm, raw, "解码 PCM 必须与原始 PCM 逐字节一致");
    }

    #[test]
    fn read_disc_without_executable_reports_io() {
        let dir = TempDir::new("missing-exe");
        let mut backend = CyanripBackend::new(dir.join("nope-cyanrip.exe"))
            .with_scratch_root(dir.join("scratch"));
        let error = run_disc(&mut backend, &tiny_toc(), &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Io);
        assert!(error.message.contains("不存在"));
    }

    #[test]
    fn read_disc_rejects_paranoia_above_max() {
        let fake = FakeCyanrip::new("bad-paranoia");
        fake.write_script("exit /b 0\r\n");
        let mut backend = fake.backend();
        let error = run_disc(
            &mut backend,
            &tiny_toc(),
            &ReadSettings {
                paranoia_level: 9,
                ..ReadSettings::default()
            },
        )
        .0
        .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::NotSupported);
    }

    #[test]
    fn read_disc_rejects_empty_audio_toc() {
        let fake = FakeCyanrip::new("no-audio");
        fake.write_script("exit /b 0\r\n");
        let toc = Toc::from_layout(&[(0, TrackKind::Data, None)], 100).unwrap();
        let mut backend = fake.backend();
        let error = run_disc(&mut backend, &toc, &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::NotSupported);
    }

    /* --------------------------- 错误分类测试 --------------------------- */

    fn run_output_with(lines: &[&str], stderr_tail: &str) -> RunOutput {
        let mut run = RunOutput {
            stderr_tail: stderr_tail.to_string(),
            ..RunOutput::default()
        };
        for line in lines {
            run.push_diagnostic(DiagnosticLine {
                level: DiagnosticLevel::Error,
                text: (*line).to_string(),
            });
        }
        run
    }

    #[test]
    fn exit_failure_classification_table() {
        let cases: &[(&[&str], BackendErrorKind)] = &[
            (&["Unable to open device: E:"], BackendErrorKind::DeviceBusy),
            (
                &["Unable to init cddap context!"],
                BackendErrorKind::DeviceBusy,
            ),
            (&["No device specified"], BackendErrorKind::Metadata),
            (
                &["Invalid number of tracks: 0!"],
                BackendErrorKind::Metadata,
            ),
            (
                &["Offset is unset! To continue..."],
                BackendErrorKind::Internal,
            ),
            (&["Couldn't open path \"x\""], BackendErrorKind::Io),
            (&["Error initializing encoder: bad"], BackendErrorKind::Io),
            (&["Frame read failed!"], BackendErrorKind::ReadError),
            (
                &["cdio error: sector not found"],
                BackendErrorKind::ReadError,
            ),
            (
                &["Drive media changed, stopping!"],
                BackendErrorKind::ReadError,
            ),
            (&["something unexpected"], BackendErrorKind::Internal),
        ];
        for (lines, expected) in cases {
            let run = run_output_with(lines, "");
            let error = classify_exit_failure(Some(1), &run);
            assert_eq!(
                error.kind, *expected,
                "lines={lines:?} message={}",
                error.message
            );
        }
        // 无候选行时兜底 Internal 且消息含退出码。
        let error = classify_exit_failure(Some(7), &RunOutput::default());
        assert_eq!(error.kind, BackendErrorKind::Internal);
        assert!(error.message.contains("退出码 7"));
        // 信号终止（无退出码）。
        let error = classify_exit_failure(None, &RunOutput::default());
        assert!(error.message.contains("信号终止"));
    }

    #[test]
    fn media_change_blocks_reread_even_after_the_diagnostic_limit() {
        let mut run = run_output_with(&["Frame read failed!"; MAX_DIAGNOSTICS], "");
        assert!(classify_exit_failure(Some(1), &run).retryable_read());
        run.push_diagnostic(DiagnosticLine {
            level: DiagnosticLevel::Error,
            text: "Drive media changed, stopping!".to_owned(),
        });
        assert!(!classify_exit_failure(Some(1), &run).retryable_read());
        let run = run_output_with(&["Frame read failed!"], "drive media has changed");
        assert!(!classify_exit_failure(Some(1), &run).retryable_read());
    }

    #[test]
    fn exit_failure_includes_counts_and_stderr_tail() {
        let run = RunOutput {
            diagnostics: vec![DiagnosticLine {
                level: crate::cd::cyanrip_parse::DiagnosticLevel::Error,
                text: "Frame read failed!".to_string(),
            }],
            read_failures: 4,
            ripping_errors: Some(3),
            readerr_count: Some(2),
            read_failure_lsns: vec![100, 200],
            stderr_tail: "some stderr context".to_string(),
            ..RunOutput::default()
        };
        let error = classify_exit_failure(Some(1), &run);
        assert_eq!(error.kind, BackendErrorKind::ReadError);
        let failure = error.read_failure.as_ref().unwrap();
        assert_eq!(failure.reported_errors, 4);
        assert_eq!(failure.failed_lsns, [100, 200]);
        for needle in [
            "读帧失败 4 次",
            "Ripping errors: 3",
            "READERR: 2",
            "100,200",
            "some stderr context",
        ] {
            assert!(
                error.message.contains(needle),
                "缺 {needle:?}: {}",
                error.message
            );
        }
    }

    #[test]
    fn run_output_progress_is_monotonic_and_cumulative_across_tracks() {
        let toc = tiny_toc();
        let mut run = RunOutput::default();
        let mut reported = Vec::new();
        for event in [
            CyanripEvent::Progress(TrackProgress {
                track_number: 1,
                percent: 50.0,
                errors: 1,
            }),
            CyanripEvent::Progress(TrackProgress {
                track_number: 1,
                percent: 40.0,
                errors: 2,
            }),
            CyanripEvent::Progress(TrackProgress {
                track_number: 2,
                percent: 100.0,
                errors: 1,
            }),
            // track 0（HTOA）不在 TOC：不应产生进度事件。
            CyanripEvent::Progress(TrackProgress {
                track_number: 0,
                percent: 100.0,
                errors: 0,
            }),
        ] {
            let mut events = Vec::new();
            run.absorb(event, &toc, &mut |progress| events.push(progress));
            reported.extend(events);
        }
        assert_eq!(reported.len(), 3);
        assert_eq!(reported[0].frames_read, 5);
        // 百分比回退时不回退已读帧数。
        assert_eq!(reported[1].frames_read, 5);
        assert_eq!(reported[1].errors, 2);
        // 跨轨错误累计（轨 1 的 2 + 轨 2 的 1）。
        assert_eq!(reported[2].track_number, 2);
        assert_eq!(reported[2].frames_read, 10);
        assert_eq!(reported[2].errors, 3);
    }

    /* --------------------------- 其它工具测试 --------------------------- */

    #[test]
    fn format_and_naming_constants_match_invocation() {
        assert_eq!(CyanripFormat::Flac.as_arg(), "flac");
        assert_eq!(CyanripFormat::Flac.extension(), "flac");
        assert_eq!(PCM_DIR_NAME, "pcm");
        assert_eq!(LOG_NAME, "cyanrip");
        assert_eq!(CUE_NAME, "cyanrip");
        assert_eq!(TRACK_NAME_SCHEME, "{track}");
        assert_eq!(CYANRIP_MAX_PARANOIA_LEVEL, 3);
    }

    #[test]
    fn backend_accessors_are_stable() {
        let backend = CyanripBackend::new("cyanrip.exe");
        assert_eq!(backend.name(), "cyanrip");
        assert_eq!(backend.executable(), Path::new("cyanrip.exe"));
    }

    /* ---------------------- R41：进程启动策略测试 ---------------------- */

    #[test]
    #[cfg(windows)]
    fn production_launch_rejects_shell_scripts_and_non_exe() {
        // 生产模式（allow_test_batch_wrapper=false）只接受 .exe 并直接
        // CreateProcess：.cmd/.bat 经 shell 解释的注入面（BatBadBut）必须拒绝。
        for program in [
            "fake-cyanrip.cmd",
            "fake-cyanrip.bat",
            "fake-cyanrip.ps1",
            "cyanrip",
        ] {
            let error = build_command(Path::new(program), false).unwrap_err();
            assert_eq!(error.kind, BackendErrorKind::Io, "program={program}");
            assert!(error.message.contains("拒绝"), "{}", error.message);
        }
        let direct = build_command(Path::new("cyanrip.exe"), false).expect("真实 .exe 应直接启动");
        assert_eq!(direct.get_program(), std::ffi::OsStr::new("cyanrip.exe"));

        // 仅测试构建允许 `.cmd` 包装（假替身），且确实是 cmd.exe /C。
        let wrapped =
            build_command(Path::new("fake-cyanrip.cmd"), true).expect("测试构建应允许 .cmd 替身");
        assert_eq!(wrapped.get_program(), std::ffi::OsStr::new("cmd.exe"));
    }

    #[test]
    fn build_invocation_rejects_empty_drive() {
        let backend = CyanripBackend::new("cyanrip.exe");
        for drive in ["", "   ", "\t"] {
            let error = backend
                .build_invocation(
                    drive,
                    &tiny_toc(),
                    &ReadSettings::default(),
                    Path::new("out"),
                    CyanripFormat::Flac,
                )
                .unwrap_err();
            assert_eq!(error.kind, BackendErrorKind::Internal, "drive={drive:?}");
        }
    }

    /* -------------------- R41：stdout 断开后的取消/回收 -------------------- */

    #[test]
    fn pump_polls_cancellation_after_stdout_disconnect() {
        let fake = FakeCyanrip::new("disconnect-cancel");
        // 长时间运行且不产生 stdout 的替身：模拟「子进程提前关闭 stdout 但继续挂起」。
        fake.write_script(":loop\r\nping -n 2 127.0.0.1 >nul\r\ngoto loop\r\n");
        let mut child = Command::new("cmd.exe")
            .arg("/C")
            .arg(fake.script())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn helper");
        // 读线程已结束：channel 立即 Disconnected（旧实现会在这里无界 wait）。
        let (sender, events) = mpsc::channel::<Vec<CyanripEvent>>();
        drop(sender);
        let mut stdout_open = true;
        let mut stdout_reader: Option<JoinHandle<()>> = None;
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag_for_thread = flag.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            flag_for_thread.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let mut watchdog = StallWatchdog::new(ReadStallPolicy::disabled());
        let mut kill_attempted_unreaped = false;
        let mut heartbeats = 0usize;
        let result = poll_until_exit(
            &mut child,
            &events,
            &mut stdout_reader,
            &mut stdout_open,
            &|| flag.load(Ordering::SeqCst),
            &mut |_batch, _watchdog, _progress| {},
            &mut watchdog,
            1,
            &mut kill_attempted_unreaped,
            &mut |_| heartbeats += 1,
        );
        let elapsed = started.elapsed();
        canceller.join().expect("cancel thread");
        let _ = kill_child_bounded(&mut child, Duration::from_secs(1));

        assert_eq!(
            result.expect_err("取消后应返回错误").kind,
            BackendErrorKind::Cancelled
        );
        assert!(!kill_attempted_unreaped, "普通子进程的 kill 应被有界确认");
        assert_eq!(heartbeats, 0, "disabled 策略不得发停滞心跳");
        assert!(!stdout_open, "Disconnected 后应置 stdout_open=false");
        assert!(elapsed >= Duration::from_millis(100), "elapsed={elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(1),
            "取消响应过慢（应 ≤ 数轮 50ms 轮询）：{elapsed:?}"
        );
    }

    #[test]
    fn pump_disconnected_stdout_still_reaps_normal_exit() {
        let fake = FakeCyanrip::new("disconnect-exit");
        fake.write_script("ping -n 2 127.0.0.1 >nul\r\nexit /b 0\r\n");
        let mut child = Command::new("cmd.exe")
            .arg("/C")
            .arg(fake.script())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn helper");
        let (sender, events) = mpsc::channel::<Vec<CyanripEvent>>();
        drop(sender);
        let mut stdout_open = true;
        let mut stdout_reader: Option<JoinHandle<()>> = None;
        let mut watchdog = StallWatchdog::new(ReadStallPolicy::disabled());
        let mut kill_attempted_unreaped = false;
        let status = poll_until_exit(
            &mut child,
            &events,
            &mut stdout_reader,
            &mut stdout_open,
            &|| false,
            &mut |_batch, _watchdog, _progress| {},
            &mut watchdog,
            1,
            &mut kill_attempted_unreaped,
            &mut |_| {},
        )
        .expect("stdout 断开后仍应回收到退出码");
        assert!(status.success());
        assert!(!kill_attempted_unreaped);
        assert!(!stdout_open);
        assert!(stdout_reader.is_none(), "读线程句柄应已回收");
    }

    /* ------------------ R41：退出码 0 仍需核验 stdout 错误 ------------------ */

    #[test]
    fn zero_exit_with_reported_errors_is_rejected() {
        let cases: &[(&str, &str)] = &[
            (
                "echo Ripping errors: 2\r\nexit /b 0\r\n",
                "Ripping errors: 2",
            ),
            (
                "echo Track 1 ripped and encoded with errors.\r\nexit /b 0\r\n",
                "with errors",
            ),
            ("echo Frame read failed!\r\nexit /b 0\r\n", "读帧失败"),
        ];
        for (index, (body, expected)) in cases.iter().enumerate() {
            let fake = FakeCyanrip::new(&format!("zero-exit-{index}"));
            fake.write_script(body);
            let mut backend = fake.backend();
            let error = run_disc(&mut backend, &tiny_toc(), &ReadSettings::default())
                .0
                .unwrap_err();
            assert_eq!(error.kind, BackendErrorKind::ReadError, "body={body:?}");
            assert!(
                error.message.contains("退出码为 0"),
                "body={body:?}: {}",
                error.message
            );
            assert!(
                error.message.contains(expected),
                "缺 {expected:?}: {}",
                error.message
            );
        }
    }

    #[test]
    fn zero_exit_enforces_paranoia_counts_even_with_matching_crcs() {
        let toc = Toc::from_starts(&[0], 10).unwrap();
        let raw_crc = !crate::cd::crc::eac_crc32(&[0; 10 * BYTES_PER_SECTOR]);
        for (paranoia_level, status_line, error_marker) in [
            (3, "  SKIP:          2", Some("SKIP: 2")),
            (0, "  READERR:       7", Some("READERR: 7")),
            (1, "  READERR:       7", Some("READERR: 7")),
            (2, "  READERR:       7", None),
            (3, "  READERR:       7", None),
        ] {
            let fake = FakeCyanrip::new("paranoia-counts");
            let script = [
                fake.prewrite_track_flacs(&[(1, 10, 0)]),
                progress_line(1, 100.0),
                echo_line(&format!(
                    "Repeating ripping (0 out of 2 matches for current checksum {raw_crc:08X})"
                )),
                progress_line(1, 100.0),
                echo_line(&format!(
                    "Repeating ripping (1 out of 2 matches for current checksum {raw_crc:08X})"
                )),
                progress_line(1, 100.0),
                echo_line(&format!(
                    "Done; (2 out of 2 matches for current checksum {raw_crc:08X})"
                )),
                finished_line(1, false),
                echo_line("Paranoia status counts:"),
                echo_line("  READ:          10"),
                echo_line(status_line),
                echo_line("Ripping errors: 0"),
                "exit /b 0\r\n".to_string(),
            ]
            .concat();
            fake.write_script(&script);
            let decoder = FakeDecoder::new();
            let mut backend = fake.backend_with_decoder(Box::new(decoder.clone()));
            let settings = ReadSettings {
                paranoia_level,
                repeat_rips: 2,
                ..ReadSettings::default()
            };
            let result = run_disc(&mut backend, &toc, &settings).0;
            if let Some(marker) = error_marker {
                let error = result.unwrap_err();
                assert_eq!(error.kind, BackendErrorKind::ReadError);
                assert!(error.message.contains(marker), "{}", error.message);
                assert!(decoder.calls().is_empty());
                assert!(!fake.scratch().exists());
            } else {
                let captured = result.expect("-P 2/3 下的可恢复短读应允许收录");
                let verification = captured
                    .track(1)
                    .unwrap()
                    .read_verification
                    .as_ref()
                    .unwrap();
                assert!(verification.consistent());
            }
        }
    }

    /* -------------------- R41：TOC 音频区前置校验 -------------------- */

    #[test]
    fn rejects_invalid_audio_region_before_spawning() {
        let fake = FakeCyanrip::new("invalid-audio-region");
        fake.write_script("if not exist pcm mkdir pcm\r\nexit /b 0\r\n");
        // Enhanced CD 尾部数据轨间距异常：音频区 lead-out 非法 → 末音频轨无合法长度。
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (50_000, TrackKind::Audio, None),
                (51_000, TrackKind::Data, None),
            ],
            80_000,
        )
        .unwrap();
        assert_eq!(toc.audio_leadout_lba(), None);
        let mut backend = fake.backend();
        let error = run_disc(&mut backend, &toc, &ReadSettings::default())
            .0
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::NotSupported);
        assert!(error.message.contains("音频区"), "{}", error.message);
        assert!(
            !fake.scratch().exists(),
            "必须在启动子进程/创建临时目录前拒绝"
        );
    }

    /* -------------------- R41：HTOA 候选 PCM 语义 -------------------- */

    #[test]
    fn htoa_candidate_pcm_may_be_silent_and_is_classified_by_cue() {
        let fake = FakeCyanrip::new("htoa-silent");
        let toc = htoa_toc();
        let script = [
            "if not exist pcm mkdir pcm".to_string(),
            powershell_write_track_flacs(&[
                (0, 200, 0x00),
                (1, 200, 0x00),
                (2, 50, 0x00),
                (3, 50, 0x00),
            ]),
            finished_line(0, false),
            finished_line(1, false),
            finished_line(2, false),
            finished_line(3, false),
            "exit /b 0".to_string(),
        ]
        .join("\r\n")
            + "\r\n";
        fake.write_script(&script);
        let mut backend = fake.backend();
        let captured = run_disc(&mut backend, &toc, &ReadSettings::default())
            .0
            .expect("HTOA 候选抓轨应成功");
        let htoa = captured
            .htoa_pcm
            .as_deref()
            .expect("capture_htoa=true 且有候选区间时应回读原始候选 PCM");
        assert!(htoa.iter().all(|byte| *byte == 0));
        // 契约：`htoa_pcm.is_some()` 不代表真实 HTOA，必须经 classify_htoa 判定。
        assert_eq!(
            crate::cd::cue::classify_htoa(&toc, Some(htoa)),
            crate::cd::cue::HtoaStatus::SilentPregap { frames: 200 }
        );
    }

    #[test]
    fn track01_htoa_candidate_threshold_matches_plan_10_2() {
        // INDEX 00 必须严格 > 150 帧。
        // pregap ∈ {0, 33, 150} 一律不是候选（不传 `-p 1=track`）。
        let zero = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        assert_eq!(zero.htoa_candidate(), None, "pregap=0 不得成为候选");

        for pregap in [33u32, 150] {
            let toc = Toc::from_layout(
                &[
                    (pregap, TrackKind::Audio, Some(0)),
                    (15_000, TrackKind::Audio, None),
                ],
                30_000,
            )
            .unwrap();
            assert_eq!(
                toc.htoa_candidate(),
                None,
                "pregap={pregap}（<=150）不得成为候选"
            );
            assert_eq!(
                toc.pregap_frames(0),
                pregap,
                "标准 pregap 仍必须完整保留（CUE PREGAP 用）"
            );
            assert_eq!(
                toc.audio_track_length_frames_by_number(1),
                Some(15_000 - pregap),
                "Track 01 音频长度契约 = 下一轨 start - 本轨 start"
            );
            let invocation = CyanripBackend::new("cyanrip.exe")
                .build_invocation(
                    "E:",
                    &toc,
                    &ReadSettings::default(),
                    Path::new("out"),
                    CyanripFormat::Flac,
                )
                .unwrap();
            assert!(
                !invocation.args.join(" ").contains("-p 1=track"),
                "pregap={pregap} 不得请求 pregap 拆分：{:?}",
                invocation.args
            );
        }

        // 151 / 200 帧（严格 > 150）才是候选：必须请求 `-p 1=track`。
        for pregap in [151u32, 200] {
            let toc = Toc::from_layout(
                &[
                    (pregap, TrackKind::Audio, Some(0)),
                    (15_000, TrackKind::Audio, None),
                ],
                30_000,
            )
            .unwrap();
            let region = toc
                .htoa_candidate()
                .unwrap_or_else(|| panic!("pregap={pregap} 应为 HTOA 候选"));
            assert_eq!(region.frames, pregap);
            let invocation = CyanripBackend::new("cyanrip.exe")
                .build_invocation(
                    "E:",
                    &toc,
                    &ReadSettings::default(),
                    Path::new("out"),
                    CyanripFormat::Flac,
                )
                .unwrap();
            assert!(
                invocation.args.join(" ").contains("-p 1=track"),
                "pregap={pregap} 必须请求 pregap 拆分：{:?}",
                invocation.args
            );
        }

        // 无 INDEX 00 的纯音频盘同样不是候选。
        let no_index00 = Toc::from_starts(&[0, 15_000], 30_000).unwrap();
        assert_eq!(no_index00.htoa_candidate(), None);
    }

    /* -------------------- R41：临时目录/产物扫描隔离 -------------------- */

    #[test]
    fn stale_scratch_directory_is_not_reused() {
        let fake = FakeCyanrip::new("stale-scratch");
        // 模拟崩溃残留（PID 复用）：旧 pcm/9.flac 不得被产物发现扫到。
        let stale_pcm = fake.scratch().join("pcm");
        fs::create_dir_all(&stale_pcm).unwrap();
        fs::write(stale_pcm.join("9.flac"), b"stale").unwrap();
        let script = format!(
            "if not exist pcm mkdir pcm\r\n{}\r\n{}\r\n{}\r\nexit /b 0\r\n",
            powershell_write_track_flacs(&[(1, 10, 0x00), (2, 10, 0x00)]),
            finished_line(1, false),
            finished_line(2, false),
        );
        fake.write_script(&script);
        let captured = run_disc(&mut fake.backend(), &tiny_toc(), &ReadSettings::default())
            .0
            .expect("残留临时目录不得污染产物发现");
        assert_eq!(captured.tracks.len(), 2);
        assert!(!fake.scratch().exists(), "抓轨结束必须清理临时目录");
    }

    #[test]
    fn product_discovery_is_limited_to_pcm_dir() {
        let fake = FakeCyanrip::new("pcm-scope");
        let script = format!(
            "if not exist pcm mkdir pcm\r\n{}\r\ncopy /y pcm\\1.flac 90.flac >nul\r\n{}\r\n{}\r\nexit /b 0\r\n",
            powershell_write_track_flacs(&[(1, 10, 0x00), (2, 10, 0x00)]),
            finished_line(1, false),
            finished_line(2, false),
        );
        fake.write_script(&script);
        let captured = run_disc(&mut fake.backend(), &tiny_toc(), &ReadSettings::default())
            .0
            .expect("工作目录根下的杂散 WAV 不应被当作轨道产物");
        assert_eq!(captured.tracks.len(), 2);
    }

    /* -------------------- R41：错误分类优先级/诊断上限 -------------------- */

    #[test]
    fn classification_priority_beats_line_order() {
        // 前置 WARNING/Frame read failed 不能盖过后续的设备打开失败。
        let run = run_output_with(
            &[
                "WARNING: retrying",
                "Frame read failed!",
                "Unable to open device: E:",
            ],
            "",
        );
        assert_eq!(
            classify_exit_failure(Some(1), &run).kind,
            BackendErrorKind::DeviceBusy
        );

        // Io 与 ReadError 并存 → Io 优先（契约优先级 DeviceBusy > ... > Io > ReadError）。
        let run = run_output_with(
            &[
                "Frame read failed!",
                "Couldn't open path \"pcm\" for writing: No space!",
            ],
            "",
        );
        assert_eq!(
            classify_exit_failure(Some(1), &run).kind,
            BackendErrorKind::Io
        );

        // 无已知行但计数表明读错误 → ReadError 兜底（而不是笼统 Internal）。
        let mut run = RunOutput::default();
        run.read_failures = 2;
        assert_eq!(
            classify_exit_failure(Some(1), &run).kind,
            BackendErrorKind::ReadError
        );
        let mut run = RunOutput::default();
        run.ripping_errors = Some(3);
        assert_eq!(
            classify_exit_failure(Some(1), &run).kind,
            BackendErrorKind::ReadError
        );
    }

    #[test]
    fn diagnostics_saturation_keeps_fatal_lines() {
        let toc = tiny_toc();
        let mut run = RunOutput::default();
        for index in 0..MAX_DIAGNOSTICS {
            run.absorb(
                CyanripEvent::Diagnostic(DiagnosticLine {
                    level: DiagnosticLevel::Warning,
                    text: format!("WARNING: read noise {index}"),
                }),
                &toc,
                &mut |_| {},
            );
        }
        assert_eq!(run.diagnostics.len(), MAX_DIAGNOSTICS);
        run.absorb(
            CyanripEvent::Diagnostic(DiagnosticLine {
                level: DiagnosticLevel::Fatal,
                text: "Invalid number of tracks: 0!".to_string(),
            }),
            &toc,
            &mut |_| {},
        );
        assert_eq!(run.diagnostics.len(), MAX_DIAGNOSTICS, "诊断上限保持不变");
        assert!(
            run.diagnostics
                .iter()
                .any(|line| line.level == DiagnosticLevel::Fatal),
            "Fatal 必须挤掉一条警告而不是被丢弃"
        );
        assert_eq!(
            classify_exit_failure(Some(1), &run).kind,
            BackendErrorKind::Metadata
        );
    }

    #[test]
    fn stderr_tail_uses_last_lines_not_first() {
        let run = RunOutput {
            stderr_tail: "header warning 1\nheader warning 2\nCouldn't open path \"pcm\"\nsecond last line\nthe real error".to_string(),
            ..RunOutput::default()
        };
        let error = classify_exit_failure(Some(1), &run);
        assert_eq!(error.kind, BackendErrorKind::Io);
        assert!(
            error.message.contains("the real error"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("second last line"),
            "{}",
            error.message
        );
        assert!(
            !error.message.contains("header warning 1"),
            "stderr 只应展示尾部行：{}",
            error.message
        );
    }

    /* ------------------------- 真实进程门禁测试 -------------------------- */

    /// 真实运行 cyanrip（需要真实可执行文件 + 光驱 + CD + flac.exe）：默认
    /// `#[ignore]`，且必须显式提供环境变量，否则直接返回（不访问光驱/不联网）。
    ///
    /// R83 起 cyanrip 固定 `-o flac`，回读 PCM 前需要用 `flac.exe` 解码，所以
    /// 真机门禁同时需要 flac.exe（`BLUSHIFT_FLAC_EXE` 或已安装的 deps）。
    ///
    /// 环境变量：
    /// - `BLUSHIFT_CYANRIP_EXE`：cyanrip 可执行文件路径；
    /// - `BLUSHIFT_CD_DRIVE`：光驱（如 `E:`）；
    /// - `BLUSHIFT_CD_TOC`：`starts=0,15000,30000;leadout=67500` 形式的 TOC。
    /// - `BLUSHIFT_FLAC_EXE`（可选）：`flac.exe` 绝对路径；缺省按 deps 顺序解析。
    #[test]
    #[ignore = "真实运行 cyanrip 需要真实可执行文件 + 光驱 + CD（BLUSHIFT_CYANRIP_EXE/BLUSHIFT_CD_DRIVE/BLUSHIFT_CD_TOC）"]
    fn real_cyanrip_smoke_with_env_gate() {
        let (Ok(executable), Ok(drive), Ok(toc_spec)) = (
            std::env::var("BLUSHIFT_CYANRIP_EXE"),
            std::env::var("BLUSHIFT_CD_DRIVE"),
            std::env::var("BLUSHIFT_CD_TOC"),
        ) else {
            return;
        };
        let toc = parse_toc_spec(&toc_spec).expect("解析 BLUSHIFT_CD_TOC 失败");
        let mut backend = CyanripBackend::new(executable);
        let captured = backend
            .read_disc(&drive, &toc, &ReadSettings::default(), &mut |_| {}, &|| {
                false
            })
            .expect("真实 cyanrip 抓轨失败");
        for track in toc.audio_tracks() {
            let expected_frames = toc
                .audio_track_length_frames_by_number(track.number)
                .expect("音频轨长度");
            assert_eq!(
                captured
                    .track(track.number)
                    .expect("轨道 PCM")
                    .pcm_le_bytes
                    .len(),
                expected_frames as usize * BYTES_PER_SECTOR,
                "轨道 {} PCM 长度",
                track.number
            );
        }
    }

    fn parse_toc_spec(spec: &str) -> Option<Toc> {
        let (starts_part, leadout_part) = spec.split_once(';')?;
        let starts: Vec<u32> = starts_part
            .strip_prefix("starts=")?
            .split(',')
            .map(|start| start.trim().parse::<u32>().ok())
            .collect::<Option<Vec<_>>>()?;
        let leadout = leadout_part
            .strip_prefix("leadout=")?
            .trim()
            .parse::<u32>()
            .ok()?;
        Toc::from_starts(&starts, leadout).ok()
    }

    /* ── R94：显式轨道选择（校准只读 1–2 轨）─────────────────────────── */

    /// 写一个最小合法 RIFF/WAVE（16-bit stereo 44.1 kHz）供 `wav_pcm_from_file` 回读。
    fn write_test_wav(path: &Path, pcm: &[u8]) {
        let data_len = pcm.len() as u32;
        let riff_len = 36 + data_len;
        let mut bytes = Vec::with_capacity(44 + pcm.len());
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&riff_len.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&2u16.to_le_bytes()); // stereo
        bytes.extend_from_slice(&44_100u32.to_le_bytes());
        bytes.extend_from_slice(&176_400u32.to_le_bytes()); // byte rate
        bytes.extend_from_slice(&4u16.to_le_bytes()); // block align
        bytes.extend_from_slice(&16u16.to_le_bytes()); // bits
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        bytes.extend_from_slice(pcm);
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn build_invocation_uses_explicit_track_selection() {
        let backend = CyanripBackend::new("cyanrip.exe").with_track_selection(vec![3, 1, 3, 2]);
        assert_eq!(backend.track_selection(), Some([1u8, 2, 3].as_slice()));
        let toc = Toc::from_starts(&[0, 10, 20, 30], 40).unwrap();
        let invocation = backend
            .build_invocation(
                "E:",
                &toc,
                &ReadSettings::default(),
                Path::new("out"),
                CyanripFormat::Flac,
            )
            .unwrap();
        let list_position = invocation
            .args
            .iter()
            .position(|arg| arg == "-l")
            .expect("显式选择必须传 -l");
        assert_eq!(
            invocation.args.get(list_position + 1).map(String::as_str),
            Some("1,2,3"),
            "轨道列表必须排序去重：{:?}",
            invocation.args
        );
        // 纯音频 CD 默认不带 -l
        let default_backend = CyanripBackend::new("cyanrip.exe");
        let invocation = default_backend
            .build_invocation(
                "E:",
                &toc,
                &ReadSettings::default(),
                Path::new("out"),
                CyanripFormat::Flac,
            )
            .unwrap();
        assert!(!invocation.args.iter().any(|arg| arg == "-l"));
    }

    #[test]
    fn build_invocation_rejects_invalid_track_selection() {
        // 数据轨不可选
        let toc = Toc::from_layout(
            &[(0, TrackKind::Audio, None), (100, TrackKind::Data, None)],
            200,
        )
        .unwrap();
        let backend = CyanripBackend::new("cyanrip.exe").with_track_selection(vec![2]);
        let error = backend
            .build_invocation(
                "E:",
                &toc,
                &ReadSettings::default(),
                Path::new("out"),
                CyanripFormat::Flac,
            )
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::NotSupported);
        assert!(
            error.message.contains("不是该 TOC 的音频轨"),
            "{}",
            error.message
        );
        // 不存在的轨道号
        let backend = CyanripBackend::new("cyanrip.exe").with_track_selection(vec![9]);
        assert!(
            backend
                .build_invocation(
                    "E:",
                    &toc,
                    &ReadSettings::default(),
                    Path::new("out"),
                    CyanripFormat::Flac,
                )
                .is_err()
        );
    }

    #[test]
    fn read_disc_rejects_invalid_track_selection_before_spawning() {
        let toc = Toc::from_starts(&[0, 10], 20).unwrap();
        // cyanrip 路径不存在：若选择校验失败则应在启动进程前就返回 NotSupported。
        let mut backend =
            CyanripBackend::new("definitely-missing-cyanrip.exe").with_track_selection(vec![7]);
        let error = backend
            .read_disc("E:", &toc, &ReadSettings::default(), &mut |_| {}, &|| false)
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::NotSupported);
    }

    #[test]
    fn build_captured_disc_only_expects_selected_tracks() {
        // 两轨各 10 帧；只选择轨 2 → 只回读轨 2（不因缺轨 1 产物报错）。
        let toc = Toc::from_starts(&[0, 10], 20).unwrap();
        let dir = TempDir::new("track-selection");
        let track1 = dir.join("1.wav");
        let track2 = dir.join("2.wav");
        write_test_wav(&track1, &vec![1u8; 10 * BYTES_PER_SECTOR]);
        write_test_wav(&track2, &vec![2u8; 10 * BYTES_PER_SECTOR]);
        let products = vec![CyanripProduct {
            path: track2.clone(),
            kind: ProductKind::Wav,
            track_number: Some(2),
        }];
        let captured = build_captured_disc(
            &toc,
            &ReadSettings::default(),
            Some(&[2u8]),
            &products,
            &RunOutput::default(),
        )
        .expect("只选轨 2 应成功");
        assert_eq!(captured.tracks.len(), 1);
        assert_eq!(captured.tracks[0].number, 2);
        assert_eq!(
            captured.tracks[0].pcm_le_bytes,
            vec![2u8; 10 * BYTES_PER_SECTOR]
        );

        // 选择外的产物仍出现 → 明确报错（不静默混入）
        let error = build_captured_disc(
            &toc,
            &ReadSettings::default(),
            Some(&[2u8]),
            &[
                CyanripProduct {
                    path: track2,
                    kind: ProductKind::Wav,
                    track_number: Some(2),
                },
                CyanripProduct {
                    path: track1,
                    kind: ProductKind::Wav,
                    track_number: Some(1),
                },
            ],
            &RunOutput::default(),
        )
        .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Internal);
        assert!(error.message.contains("轨道选择之外"), "{}", error.message);
    }

    /* -------------------- R134：读盘停滞检测与有界恢复 -------------------- */

    const WATCHDOG_ARGS_ENV: &str = "BLUSHIFT_CYANRIP_WATCHDOG_ARGS_PATH";
    const WATCHDOG_IO_TIMEOUT: Duration = Duration::from_secs(10);

    struct WatchdogFixture {
        now: Instant,
        dir: PathBuf,
        attempts: VecDeque<&'static [&'static str]>,
        output: VecDeque<Option<&'static str>>,
        attempt: usize,
        pcm_fill: Option<[u8; 2]>,
    }

    thread_local! {
        static WATCHDOG_FIXTURE: RefCell<Option<WatchdogFixture>> = const { RefCell::new(None) };
    }

    pub(super) fn configure_watchdog_child(command: &mut Command, pcm_dir: &Path) {
        WATCHDOG_FIXTURE.with_borrow_mut(|slot| {
            let Some(fixture) = slot else {
                command.stdin(Stdio::null());
                return;
            };
            let lines = fixture
                .attempts
                .pop_front()
                .expect("cyanrip 尝试次数超出计划");
            // 每条进度行后模拟静默一秒；成功时汇总行与 EOF 之间不模拟停顿。
            fixture.output = lines.iter().flat_map(|&line| [Some(line), None]).collect();
            if fixture.pcm_fill.is_some() {
                fixture.output.push_back(Some("Ripping errors: 0"));
            }
            fixture.attempt += 1;
            command
                .args([
                    "--nocapture",
                    "--exact",
                    "cd::cyanrip::tests::read_stall_recovery_also_stalling_fails_with_attempt_info",
                    "--test-threads=1",
                    "--",
                ])
                .env(
                    WATCHDOG_ARGS_ENV,
                    fixture.dir.join(format!("args-{}.txt", fixture.attempt)),
                )
                .stdin(Stdio::piped());
            if let Some(fill) = fixture.pcm_fill {
                fs::create_dir(pcm_dir).unwrap();
                for (index, byte) in fill.into_iter().enumerate() {
                    write_test_wav(
                        &pcm_dir.join(format!("{}.flac", index + 1)),
                        &vec![byte; 10 * BYTES_PER_SECTOR],
                    );
                }
            }
        });
    }

    pub(super) fn watchdog_now(real_now: Instant) -> Instant {
        WATCHDOG_FIXTURE.with_borrow(|slot| slot.as_ref().map_or(real_now, |fixture| fixture.now))
    }

    pub(super) fn receive_watchdog_stdout(
        child: &mut Child,
        events: &Receiver<Vec<CyanripEvent>>,
    ) -> Result<Vec<CyanripEvent>, mpsc::RecvTimeoutError> {
        WATCHDOG_FIXTURE.with_borrow_mut(|slot| {
            let Some(fixture) = slot else {
                return events.recv_timeout(POLL_INTERVAL);
            };
            match fixture.output.pop_front() {
                Some(Some(line)) => {
                    writeln!(child.stdin.as_mut().expect("夹具 stdin 管道"), "{line}").unwrap();
                    Ok(events
                        .recv_timeout(WATCHDOG_IO_TIMEOUT)
                        .unwrap_or_else(|error| panic!("夹具未返回 stdout 行 {line:?}：{error}")))
                }
                Some(None) => {
                    fixture.now += Duration::from_secs(1);
                    Err(mpsc::RecvTimeoutError::Timeout)
                }
                None => {
                    drop(child.stdin.take());
                    let result = events.recv_timeout(WATCHDOG_IO_TIMEOUT);
                    assert!(
                        matches!(result, Err(mpsc::RecvTimeoutError::Disconnected)),
                        "关闭 stdin 后夹具应结束并关闭 stdout：{result:?}"
                    );
                    result
                }
            }
        })
    }

    fn run_watchdog_fixture(
        dir: &TempDir,
        settings: &ReadSettings,
        attempts: &[&'static [&'static str]],
        pcm_fill: Option<[u8; 2]>,
    ) -> (Result<CapturedDisc, BackendError>, Vec<RipProgress>) {
        struct ResetFixture;
        impl Drop for ResetFixture {
            fn drop(&mut self) {
                WATCHDOG_FIXTURE.set(None);
            }
        }

        let scratch = dir.join("scratch");
        let mut backend = CyanripBackend::new(std::env::current_exe().unwrap())
            .with_scratch_root(scratch.as_path())
            .with_decoder(Box::new(FakeDecoder::new()));
        let _reset = ResetFixture;
        WATCHDOG_FIXTURE.set(Some(WatchdogFixture {
            now: Instant::now(),
            dir: dir.path().to_path_buf(),
            attempts: attempts.iter().copied().collect(),
            output: VecDeque::new(),
            attempt: 0,
            pcm_fill,
        }));
        let run = run_disc(&mut backend, &tiny_toc(), settings);
        assert!(!scratch.exists(), "尝试结束后必须清理临时目录");
        run
    }

    fn stall_settings(stall_ms: u64, overread: bool) -> ReadSettings {
        ReadSettings {
            overread_leadin_leadout: overread,
            read_stall: ReadStallPolicy {
                stall_timeout: Some(Duration::from_millis(stall_ms)),
                total_timeout: None,
                retry_without_overread: true,
                max_recovery_attempts: 1,
            },
            ..ReadSettings::default()
        }
    }

    #[test]
    fn read_stall_policy_plans_are_bounded_and_prefer_overread_off() {
        // R226：生产默认不传 -O → 计划只有 1 个（不会制造“关闭 -O”假恢复轮）。
        assert_eq!(read_attempt_plans(&ReadSettings::default()).len(), 1);

        // 显式开启 -O 时才是「首轮 +（关闭 -O）恢复轮」；overread 已关/策略关闭时
        // 不制造“假重试”。
        let mut with_overread = ReadSettings::default();
        with_overread.overread_leadin_leadout = true;
        let plans = read_attempt_plans(&with_overread);
        assert_eq!(plans.len(), 2);
        assert!(plans[0].settings.overread_leadin_leadout);
        assert!(plans[0].fallback.is_none());
        assert!(!plans[1].settings.overread_leadin_leadout);
        assert_eq!(plans[1].fallback, Some(ReadStallFallback::OverreadDisabled));

        let mut no_overread = ReadSettings::default();
        no_overread.overread_leadin_leadout = false;
        assert_eq!(read_attempt_plans(&no_overread).len(), 1);

        let mut disabled = ReadSettings::default();
        disabled.overread_leadin_leadout = true;
        disabled.read_stall.retry_without_overread = false;
        assert_eq!(read_attempt_plans(&disabled).len(), 1);

        let mut no_attempts = ReadSettings::default();
        no_attempts.overread_leadin_leadout = true;
        no_attempts.read_stall.max_recovery_attempts = 0;
        assert_eq!(read_attempt_plans(&no_attempts).len(), 1);
    }

    #[test]
    fn read_stall_is_killed_bounded_and_retried_without_overread() {
        // R134 复现形态：frames 停住 + 进程仍活 + CPU 忙循环（batch 死循环）。
        // 首轮：只报告一次进度后就忙等 → 看门狗判定停滞 → kill → 关闭 -O 重试 → 成功。
        let fake = FakeCyanrip::new("stall-recover");
        let track_flacs = fake.prewrite_track_flacs(&[(1, 10, 0x11), (2, 10, 0x22)]);
        let script = format!(
            concat!(
                "if exist \"%~dp0ran.flag\" goto second\r\n",
                "echo %* > \"%~dp0args-first.txt\"\r\n",
                "type nul > \"%~dp0ran.flag\"\r\n",
                "if not exist pcm mkdir pcm\r\n",
                "echo Ripping and encoding track 1, progress - 0.00%%\r\n",
                ":loop\r\n",
                "set /a n+=1\r\n",
                "goto loop\r\n",
                ":second\r\n",
                "echo %* > \"%~dp0args-second.txt\"\r\n",
                "if not exist pcm mkdir pcm\r\n",
                "{track_flacs}\r\n",
                "echo Ripping and encoding track 1, progress - 100.00%%\r\n",
                "echo Track 1 ripped and encoded successfully!\r\n",
                "echo Ripping and encoding track 2, progress - 100.00%%\r\n",
                "echo Track 2 ripped and encoded successfully!\r\n",
                "exit /b 0\r\n"
            ),
            track_flacs = track_flacs,
        );
        fake.write_script(&script);
        let mut backend = fake.backend();
        // 恢复轮只做毫秒级 copy（产物已由 Rust 预写），首条进度前给足 2s（仍远小于
        // 真实默认 120s）。
        let (result, events) = run_disc(&mut backend, &tiny_toc(), &stall_settings(2_000, true));
        let captured = result.expect("关闭 -O 恢复轮应成功");
        let recovery = captured
            .stall_recovery
            .clone()
            .expect("成功恢复必须带 stall_recovery 标记");
        assert_eq!(recovery.fallback, ReadStallFallback::OverreadDisabled);
        assert_eq!(recovery.attempts, 2);
        assert_eq!(recovery.stalls.len(), 1);
        assert_eq!(recovery.stalls[0].track_number, Some(1));
        assert_eq!(recovery.stalls[0].frames_read, 0);
        assert!(recovery.stalls[0].stall_seconds >= 1);
        assert!(recovery.stalls[0].kill_confirmed, "kill 必须有界确认回收");
        // 事件：先报停滞+fallback，再恢复正常进度。
        assert!(
            events.iter().any(|event| event.stall_seconds.is_some()
                && event.fallback == Some(ReadStallFallback::OverreadDisabled)),
            "缺少停滞/回退事件：{events:?}"
        );
        assert!(events.iter().any(|event| event.stall_seconds.is_none()));
        // 首轮带 -O，恢复轮不带；恢复轮参数确实生效。
        let first_args = fs::read_to_string(fake.dir().join("args-first.txt")).expect("首轮参数");
        let second_args =
            fs::read_to_string(fake.dir().join("args-second.txt")).expect("恢复轮参数");
        assert!(first_args.contains("-O"), "首轮应启用 -O：{first_args}");
        assert!(
            !second_args.contains("-O"),
            "恢复轮必须关闭 -O：{second_args}"
        );
        assert!(second_args.contains("-s 0"), "偏移参数应保留：{second_args}");
        assert!(!fake.scratch().exists(), "恢复后临时目录必须清理");
    }

    #[test]
    fn read_stall_without_possible_fallback_fails_honestly() {
        // overread 已关闭 → 没有可用的回退参数：停滞必须如实失败（不得无限重试）。
        let fake = FakeCyanrip::new("stall-no-fallback");
        fake.write_script(concat!(
            "if exist \"%~dp0ran.flag\" goto second\r\n",
            "type nul > \"%~dp0ran.flag\"\r\n",
            ":loop\r\n",
            "set /a n+=1\r\n",
            "goto loop\r\n",
            ":second\r\n",
            "echo second > \"%~dp0second.txt\"\r\n",
            "exit /b 0\r\n",
        ));
        let mut backend = fake.backend();
        let started = Instant::now();
        let error = run_disc(&mut backend, &tiny_toc(), &stall_settings(120, false))
            .0
            .unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(error.kind, BackendErrorKind::ReadStall, "{error}");
        let stall = error.stall.clone().expect("ReadStall 必须带结构化诊断");
        assert!(stall.kill_confirmed);
        assert!(stall.stall_seconds >= 1);
        assert!(error.message.contains("第 1 次读盘停滞"), "{}", error.message);
        assert!(error.message.contains("kill 已确认退出"), "{}", error.message);
        assert!(elapsed < Duration::from_secs(5), "有界失败耗时过长：{elapsed:?}");
        assert!(
            !fake.dir().join("second.txt").exists(),
            "无可用回退时不得二次启动 cyanrip"
        );
        assert!(!fake.scratch().exists(), "失败后临时目录必须清理");
    }

    #[test]
    fn read_stall_recovery_also_stalling_fails_with_attempt_info() {
        if let Some(args_path) = std::env::var_os(WATCHDOG_ARGS_ENV) {
            // "--" 后的 cyanrip 参数同时作为 libtest 的额外精确过滤项。
            let args: Vec<_> = std::env::args()
                .skip_while(|arg| arg != "--")
                .skip(1)
                .collect();
            fs::write(args_path, args.join("\n")).unwrap();
            let mut stdout = std::io::stdout().lock();
            // 断开单线程 libtest 的行首状态前缀。
            writeln!(stdout).unwrap();
            for line in std::io::stdin().lock().lines() {
                writeln!(stdout, "{}", line.unwrap()).unwrap();
                stdout.flush().unwrap();
            }
            return;
        }

        let dir = TempDir::new("stall-twice");
        let (result, events) = run_watchdog_fixture(
            &dir,
            &stall_settings(1_000, true),
            &[
                &["Ripping and encoding track 1, progress - 10.00%"],
                &["Ripping and encoding track 2, progress - 20.00%"],
            ],
            None,
        );
        let error = result.unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::ReadStall, "{error}");
        assert!(
            error.message.contains("第 2 次读盘停滞"),
            "应记录恢复轮也停滞：{}",
            error.message
        );
        let stall = error.stall.expect("恢复轮必须带结构化停滞诊断");
        assert_eq!(
            (stall.track_number, stall.frames_read, stall.elapsed_ms),
            (Some(2), 2, 1_000)
        );
        assert!(stall.kill_confirmed);

        let first_args = fs::read_to_string(dir.join("args-1.txt")).expect("首轮实际参数");
        let second_args = fs::read_to_string(dir.join("args-2.txt")).expect("恢复轮实际参数");
        assert!(first_args.lines().any(|arg| arg == "-O"));
        assert!(!second_args.lines().any(|arg| arg == "-O"));
        assert!(
            first_args
                .lines()
                .filter(|&arg| arg != "-O")
                .eq(second_args.lines())
        );

        let progress: Vec<_> = events
            .iter()
            .filter(|event| event.stall_seconds.is_none() || event.fallback.is_some())
            .map(|event| {
                (
                    event.track_number,
                    event.frames_read,
                    event.stall_seconds,
                    event.fallback,
                )
            })
            .collect();
        assert_eq!(
            progress,
            [
                (1, 1, None, None),
                (1, 1, Some(1), Some(ReadStallFallback::OverreadDisabled)),
                (2, 2, None, None),
            ]
        );
    }

    #[test]
    fn cancellation_during_stall_recovery_returns_cancelled_without_second_attempt() {
        // 停滞事件到达后用户取消 → 不再发起恢复读盘，终态 Cancelled（清理临时目录）。
        let fake = FakeCyanrip::new("stall-cancel");
        fake.write_script(concat!(
            "if exist \"%~dp0ran.flag\" goto second\r\n",
            "echo Ripping and encoding track 1, progress - 0.00%\r\n",
            "type nul > \"%~dp0ran.flag\"\r\n",
            ":loop\r\n",
            "set /a n+=1\r\n",
            "goto loop\r\n",
            ":second\r\n",
            "echo second > \"%~dp0second.txt\"\r\n",
            "exit /b 0\r\n",
        ));
        let mut backend = fake.backend();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_flag = cancelled.clone();
        let mut events = Vec::new();
        let error = backend
            .read_disc(
                "E:",
                &tiny_toc(),
                &stall_settings(120, true),
                &mut |progress| {
                    if progress.stall_seconds.is_some() {
                        cancel_flag.store(true, Ordering::SeqCst);
                    }
                    events.push(progress);
                },
                &|| cancelled.load(Ordering::SeqCst),
            )
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Cancelled);
        assert!(
            !fake.dir().join("second.txt").exists(),
            "取消后不得再启动恢复轮 cyanrip"
        );
        assert!(!fake.scratch().exists(), "取消后临时目录必须清理");
    }

    /* ---------------- R227：原始进度签名 / 心跳 / 有界回收 ---------------- */

    #[test]
    fn stall_watchdog_refreshes_on_repeat_pass_raw_progress_reset_and_trips_on_identical_stuck_line()
     {
        // R227 单元回归：`-Z` 重读同一轨时 raw percent 会 100% → 0% → 爬升，
        // RepeatCheck 的 matches/CRC 也会推进——这些都是真实活动；同一行被卡死
        // 进程原样反复打印则不得刷新活动时间。
        let mut watchdog = StallWatchdog::new(ReadStallPolicy {
            stall_timeout: Some(Duration::from_millis(400)),
            total_timeout: None,
            retry_without_overread: false,
            max_recovery_attempts: 0,
        });
        let t0 = Instant::now();
        let finished_pass = RawEventSignature::progress(TrackProgress {
            track_number: 1,
            percent: 100.0,
            errors: 0,
        });
        assert!(watchdog.observe_raw_at(finished_pass, t0));
        // `-Z` 第二遍：percent 回退到 0 再爬升，每一条都是真实变化。
        let reset_pass = RawEventSignature::progress(TrackProgress {
            track_number: 1,
            percent: 0.0,
            errors: 0,
        });
        assert!(watchdog.observe_raw_at(reset_pass, t0 + Duration::from_millis(300)));
        let climb = RawEventSignature::progress(TrackProgress {
            track_number: 1,
            percent: 1.0,
            errors: 0,
        });
        assert!(watchdog.observe_raw_at(climb, t0 + Duration::from_millis(320)));
        let repeat_check = RawEventSignature::repeat_check(RepeatRipCheck {
            track_number: Some(1),
            kind: RepeatRipKind::Repeating,
            matches: 1,
            required: 2,
            crc: Some(0x1234_ABCD),
            repeat_limit: None,
        });
        assert!(watchdog.observe_raw_at(repeat_check, t0 + Duration::from_millis(360)));
        assert!(
            watchdog.check(t0 + Duration::from_millis(759)).is_none(),
            "重复读/重复校验仍在推进，不得判定停滞"
        );
        // 卡死进程反复打印完全相同的 raw progress / RepeatCheck（交替也不刷新）。
        for offset in [400, 500, 600, 700] {
            assert!(
                !watchdog.observe_raw_at(climb, t0 + Duration::from_millis(offset)),
                "完全相同的原始进度行不得刷新活动时间（{offset}ms）"
            );
            assert!(
                !watchdog.observe_raw_at(repeat_check, t0 + Duration::from_millis(offset)),
                "完全相同的 RepeatCheck 不得刷新活动时间（{offset}ms）"
            );
        }
        let stall = watchdog
            .check(t0 + Duration::from_millis(761))
            .expect("最后一次真实变化后 400ms 无新原始输出，必须判定停滞");
        assert_eq!(stall.track_number, None, "没有归一化进度样本时轨道号未知");
        assert_eq!(stall.frames_read, 0, "没有归一化进度样本时帧数为 0");
        assert!(!stall.total_timeout);
    }

    #[test]
    fn stall_watchdog_emits_live_stall_seconds_heartbeat_without_resetting_activity() {
        // R227：静默到硬超时 1/4 后开始发 stall_seconds 心跳；心跳必须节流，
        // 且绝不能刷新 last_activity（否则 D-state 永远等不到硬超时）。
        let mut watchdog = StallWatchdog::new(ReadStallPolicy {
            stall_timeout: Some(Duration::from_millis(400)),
            total_timeout: None,
            retry_without_overread: false,
            max_recovery_attempts: 0,
        });
        let t0 = Instant::now();
        let signature = RawEventSignature::progress(TrackProgress {
            track_number: 3,
            percent: 25.0,
            errors: 2,
        });
        assert!(watchdog.observe_raw_at(signature, t0));
        watchdog.remember_progress(&RipProgress {
            track_number: 3,
            frames_read: 1_234,
            frames_total: 4_321,
            errors: 2,
            ..RipProgress::default()
        });
        assert!(
            watchdog
                .stall_heartbeat_at(t0 + Duration::from_millis(99))
                .is_none(),
            "未到 1/4 阈值前不得发心跳"
        );
        let heartbeat = watchdog
            .stall_heartbeat_at(t0 + Duration::from_millis(100))
            .expect("静默达到硬超时 1/4 必须发 stall_seconds 心跳");
        assert_eq!(heartbeat.stall_seconds, Some(1));
        assert_eq!(heartbeat.track_number, 3, "心跳复用最近一条进度样本");
        assert_eq!(heartbeat.frames_read, 1_234);
        assert_eq!(heartbeat.frames_total, 4_321);
        assert_eq!(heartbeat.errors, 2);
        // 心跳不得刷新活动时间：仍未到硬超时。
        assert!(watchdog.check(t0 + Duration::from_millis(399)).is_none());
        assert!(
            watchdog
                .stall_heartbeat_at(t0 + Duration::from_millis(120))
                .is_none(),
            "心跳必须按间隔节流（400/24 → 下限 50ms）"
        );
        let later = watchdog
            .stall_heartbeat_at(t0 + Duration::from_millis(151))
            .expect("超过节流间隔后应继续心跳");
        assert_eq!(later.stall_seconds, Some(1));
        // 心跳不续命：硬超时仍按原始活动时间触发。
        let stall = watchdog
            .check(t0 + Duration::from_millis(401))
            .expect("心跳不得重置 last_activity，硬超时必须触发");
        assert_eq!(stall.track_number, Some(3));
        assert_eq!(stall.frames_read, 1_234);
        assert!(
            watchdog
                .stall_heartbeat_at(t0 + Duration::from_millis(900))
                .is_none(),
            "已触发停滞后不得再发心跳"
        );
    }

    #[test]
    fn kill_child_bounded_and_drop_never_block_unbounded_on_unreaped_child() {
        fn spawn_sleeping_child() -> Child {
            // `ping -n 3` ≈ 2s，足以覆盖 Drop 的非阻塞断言；进程会自然退出，
            // 不依赖测试清理（真实 D-state 无法在单测里制造）。
            Command::new("cmd.exe")
                .args(["/C", "ping", "-n", "3", "127.0.0.1"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleeper child")
        }

        let mut child = spawn_sleeping_child();
        let started = Instant::now();
        assert!(
            kill_child_bounded(&mut child, Duration::from_secs(1)),
            "普通子进程必须在有界时限内被回收"
        );
        let kill_elapsed = started.elapsed();
        assert!(
            kill_elapsed < Duration::from_secs(2),
            "kill_child_bounded 不得无界阻塞：{kill_elapsed:?}"
        );

        // 模拟「已经 kill 但未确认回收」：Drop 只做一次非阻塞 try_wait，绝不 wait()。
        // 子进程此时仍在运行；若 Drop 退化为无界 wait()，耗时接近 2s。
        let child = spawn_sleeping_child();
        let (_sender, events) = mpsc::channel();
        let process = RipProcess {
            child,
            events,
            stdout_reader: None,
            stderr_reader: None,
            stdout_open: false,
            run: RunOutput::default(),
            toc: tiny_toc(),
            kill_attempted_unreaped: true,
        };
        let drop_started = Instant::now();
        drop(process);
        let drop_elapsed = drop_started.elapsed();
        assert!(
            drop_elapsed < Duration::from_millis(500),
            "kill 未确认回收的 D-state 子进程在 Drop 中不得阻塞：{drop_elapsed:?}"
        );
    }

    #[test]
    fn repeat_ripping_progress_prevents_false_stall() {
        // 第 3 秒收到 RepeatCheck 之前，看门狗已经检查过被钳在 10 帧的进度。
        let (result, events) = run_watchdog_fixture(
            &TempDir::new("repeat-progress"),
            &stall_settings(2_500, false),
            &[&[
                "Ripping track 1, progress - 100.00%",
                "Ripping track 1, progress - 0.00%",
                "Ripping track 1, progress - 100.00%",
                "Repeating ripping (0 out of 2 matches for current checksum 1234ABCD)",
                "Track 1 ripped and encoded successfully!",
                "Ripping track 2, progress - 100.00%",
                "Track 2 ripped and encoded successfully!",
            ]],
            Some([0x11, 0x22]),
        );
        let captured = result.expect("重复读期间有持续进度行，不得判定停滞");
        assert!(
            captured.stall_recovery.is_none(),
            "未真实停滞时不得伪造 stall_recovery"
        );
        // 证明本测试确实走到了“帧数被钳制”的重复读路径：轨道 1 的进度事件里
        // frames_read 停在 10（历史最大），percent 已回落到 0 的事件也被钳制成 10。
        let frozen_track1 = events
            .iter()
            .filter(|event| {
                event.stall_seconds.is_none() && event.track_number == 1 && event.frames_read == 10
            })
            .count();
        assert!(
            frozen_track1 >= 3,
            "应出现至少 3 条被钳制的重复读进度（100%/0%/100%）：{events:?}"
        );
    }

    #[test]
    fn htoa_track_zero_progress_and_repeat_check_refresh_stall_watchdog() {
        // 两段各有 5 秒模拟时间。Track 0 和 RepeatCheck 各自必须刷新看门狗。
        let mut settings = stall_settings(4_000, false);
        settings.capture_htoa = true;
        let (result, events) = run_watchdog_fixture(
            &TempDir::new("htoa-repeat-progress"),
            &settings,
            &[&[
                "Ripping track 0, progress - 10.00%",
                "Ripping track 0, progress - 30.00%",
                "Ripping track 0, progress - 50.00%",
                "Ripping track 0, progress - 70.00%",
                "Ripping track 0, progress - 90.00%",
                "Repeating ripping (1 out of 2 matches for current checksum 1234ABCD)",
                "Repeating ripping (1 out of 3 matches for current checksum 1234ABCD)",
                "Repeating ripping (2 out of 3 matches for current checksum 1234ABCD)",
                "Repeating ripping (2 out of 4 matches for current checksum 1234ABCD)",
                "Repeating ripping (3 out of 4 matches for current checksum 1234ABCD)",
                "Track 1 ripped and encoded successfully!",
                "Track 2 ripped and encoded successfully!",
            ]],
            Some([0x33, 0x44]),
        );
        let captured = result.expect("HTOA Track 0 进度/RepeatCheck 必须刷新看门狗");
        assert!(
            captured.stall_recovery.is_none(),
            "有 HTOA/RepeatCheck 进度行时不得伪造停滞恢复"
        );
        assert_eq!(captured.tracks.len(), 2);
        let progress: Vec<_> = events
            .iter()
            .filter(|event| event.stall_seconds.is_none())
            .map(|event| (event.track_number, event.frames_read))
            .collect();
        assert_eq!(progress, [(1, 10), (2, 10)]);
    }
}

/// P1-R/P2-6：真实 OS 子进程的停滞看门狗端到端证明（跨 Unix/Windows）。
///
/// 不依赖真实光驱/USB 桥（D-state 无法在验收机上复现）：启动一个**真的会打印
/// cyanrip 进度行、随后静默 30s** 的子进程，把它的真实 `Child` + stdout/stderr
/// 读线程装进 [`RipProcess`]，再用 900ms 的 [`ReadStallPolicy`] 驱动
/// [`RipProcess::pump`]（即生产路径的 `poll_until_exit`）。断言：
/// 1. 收到了真实 stdout 解析出的初始进度（`stall_seconds == None`）；
/// 2. 终止前收到至少 1 条 live `stallSeconds` 心跳；
/// 3. 有界返回 `ReadStall`（编排层映射为 `CD_READ_STALL`），耗时 < 6s；
/// 4. `Drop` 快速完成且子进程确实终止（不被 kill 后仍需阻塞 `wait()`）。
#[cfg(all(test, any(unix, windows)))]
mod stall_e2e_tests {
    use super::*;

    /// 真实子进程：先输出一条合法 cyanrip 进度行并 flush，然后静默睡 30s。
    ///
    /// - Unix：`exec sleep` 让被 kill 的 PID 就是 sleep 本身（不留持有 stdout 的孙进程）；
    /// - Windows：重入当前 libtest 可执行文件（同一镜像已在页缓存，CreateProcess
    ///   毫秒级），由环境变量切到「打印进度后 sleep」分支。不得改回
    ///   `powershell.exe` 冷启动：满载全量测试时它可能 >900ms 才写出第一行，
    ///   900ms 看门狗会在真实进度到达前触发，测到的是夹具启动延迟而非停滞路径。
    #[cfg(unix)]
    fn spawn_hung_progress_child() -> Child {
        Command::new("sh")
            .arg("-c")
            .arg("printf '%s\\n' 'Ripping and encoding track 1, progress - 10.00%'; exec sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh 停滞子进程")
    }

    #[cfg(windows)]
    fn spawn_hung_progress_child() -> Child {
        let executable = std::env::current_exe().expect("定位当前 libtest 可执行文件");
        Command::new(executable)
            .args([
                "--nocapture",
                "--test-threads=1",
                "e2e_real_subprocess_stall_emits_live_heartbeats_and_terminates_bounded",
            ])
            .env(STALL_E2E_SELF_CHILD_ENV, "1")
            .env(STALL_E2E_READY_ENV, stall_e2e_ready_path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn 当前测试可执行文件作为停滞子进程")
    }

    /// Windows e2e 子进程模式开关（只通过子进程 `Command::env` 注入）。
    #[cfg(windows)]
    const STALL_E2E_SELF_CHILD_ENV: &str = "BLUSHIFT_CYANRIP_STALL_E2E_SELF_CHILD";

    /// Windows e2e 子进程输出初始进度后写下的就绪标记路径。
    ///
    /// 父测试等该标记出现后才启动 900ms 看门狗：夹具启动（进程加载）耗时不能
    /// 计入“读盘停滞”窗口，否则满载时会误杀尚未输出第一行的夹具；标记前的
    /// 启动等待有独立上限（见 `e2e_...`）。
    #[cfg(windows)]
    const STALL_E2E_READY_ENV: &str = "BLUSHIFT_CYANRIP_STALL_E2E_READY_PATH";

    #[cfg(windows)]
    fn stall_e2e_ready_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "blushift-cyanrip-stall-e2e-ready-{}",
            std::process::id()
        ))
    }

    /// 进程是否仍存活（Unix：`kill(pid, 0)`；Windows：`OpenProcess + WaitForSingleObject(0)`）。
    #[cfg(unix)]
    fn process_is_alive(pid: u32) -> bool {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 只做存在性/权限检查，不向进程投递任何信号。
        unsafe { kill(pid, 0) == 0 }
    }

    #[cfg(windows)]
    fn process_is_alive(pid: u32) -> bool {
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const WAIT_TIMEOUT: u32 = 0x0000_0102;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(
                desired_access: u32,
                inherit_handle: i32,
                process_id: u32,
            ) -> *mut core::ffi::c_void;
            fn WaitForSingleObject(handle: *mut core::ffi::c_void, milliseconds: u32) -> u32;
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        }
        // SAFETY: 句柄在返回前关闭；只等待 0ms，不阻塞。
        unsafe {
            let handle = OpenProcess(SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return false;
            }
            let status = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            status == WAIT_TIMEOUT
        }
    }

    #[test]
    fn e2e_real_subprocess_stall_emits_live_heartbeats_and_terminates_bounded() {
        // Windows：本测试会被 `spawn_hung_progress_child` 以 current_exe 重新执行，
        // 环境变量存在时改为「真实子进程」行为——打印一条合法进度行后静默 30s。
        // 前置 `\n` 是为了断开 libtest 运行前无换行的 `test <name> ... ` 前缀，
        // 让进度从独立行开始（生产解析器只认行首，与真实 cyanrip 输出一致）。
        #[cfg(windows)]
        if std::env::var_os(STALL_E2E_SELF_CHILD_ENV).is_some() {
            use std::io::Write as _;
            let mut stdout = std::io::stdout();
            writeln!(stdout, "\nRipping and encoding track 1, progress - 10.00%")
                .expect("写出初始进度行");
            stdout.flush().expect("flush 初始进度行");
            if let Some(ready_path) = std::env::var_os(STALL_E2E_READY_ENV) {
                std::fs::write(ready_path, b"ready").expect("写停滞子进程就绪标记");
            }
            thread::sleep(Duration::from_secs(30));
            std::process::exit(0);
        }

        #[cfg(windows)]
        let ready_path = {
            let path = stall_e2e_ready_path();
            let _ = std::fs::remove_file(&path);
            path
        };
        let mut child = spawn_hung_progress_child();
        let pid = child.id();
        let stdout = child.stdout.take().expect("子进程 stdout 管道");
        let stderr = child.stderr.take().expect("子进程 stderr 管道");
        let (sender, events) = mpsc::channel();
        let stdout_reader = spawn_stdout_reader(stdout, sender);
        let stderr_reader = spawn_stderr_reader(stderr);
        let mut process = RipProcess {
            child,
            events,
            stdout_reader: Some(stdout_reader),
            stderr_reader: Some(stderr_reader),
            stdout_open: true,
            run: RunOutput::default(),
            toc: Toc::from_starts(&[0, 10], 20).expect("tiny TOC"),
            kill_attempted_unreaped: false,
        };
        // 只把“输出第一行之后的静默”交给 900ms 看门狗；夹具进程启动（Windows
        // 进程加载可能在满载时较慢）用独立 7s 上限等待，避免把夹具启动延迟
        // 误测成 read stall。就绪标记在初始进度 flush 之后才写，事件已进入管道。
        #[cfg(windows)]
        {
            let deadline = Instant::now() + Duration::from_secs(7);
            while !ready_path.exists() {
                assert!(
                    Instant::now() < deadline,
                    "停滞子进程未在 7s 内输出真实初始进度（夹具启动失败）"
                );
                thread::sleep(Duration::from_millis(5));
            }
            let _ = std::fs::remove_file(&ready_path);
        }
        let policy = ReadStallPolicy {
            stall_timeout: Some(Duration::from_millis(900)),
            total_timeout: Some(Duration::from_secs(10)),
            retry_without_overread: false,
            max_recovery_attempts: 0,
        };

        let mut progress_events: Vec<RipProgress> = Vec::new();
        let started = Instant::now();
        let result = process.pump(
            &policy,
            1,
            &mut |progress| progress_events.push(progress),
            &|| false,
        );
        let elapsed = started.elapsed();

        let error = result.expect_err("真实停滞子进程必须被看门狗终止并返回错误");
        assert_eq!(
            error.kind,
            BackendErrorKind::ReadStall,
            "必须映射为 CD_READ_STALL：{}",
            error.message
        );
        assert!(
            error.stall.is_some(),
            "停滞错误必须携带结构化诊断：{}",
            error.message
        );
        assert!(
            elapsed < Duration::from_secs(6),
            "900ms 停滞策略必须在有界时间内终止（实际 {elapsed:?}）"
        );

        // 1) 真实 stdout 解析出的初始进度（不是伪造/注入事件）。
        assert!(
            progress_events
                .iter()
                .any(|event| event.stall_seconds.is_none() && event.track_number == 1),
            "缺少真实初始进度事件：{progress_events:?}"
        );
        // 2) 终止前的 live stallSeconds 心跳（至少 1 条且 >= 1 秒）。
        let heartbeats: Vec<RipProgress> = progress_events
            .iter()
            .copied()
            .filter(|event| event.stall_seconds.is_some_and(|seconds| seconds >= 1))
            .collect();
        assert!(
            !heartbeats.is_empty(),
            "终止前必须发送 live stallSeconds 心跳：{progress_events:?}"
        );
        assert!(
            heartbeats.iter().all(|event| event.track_number == 1),
            "心跳必须复用最近的真实进度（轨道 1）：{heartbeats:?}"
        );

        // 4) 停滞路径已在 pump 内 kill + 有界回收；Drop 不得二次阻塞。
        assert!(
            process.child.try_wait().expect("try_wait").is_some(),
            "停滞终止后子进程必须已退出并被回收"
        );
        let drop_started = Instant::now();
        drop(process);
        assert!(
            drop_started.elapsed() < Duration::from_millis(500),
            "停滞后的 Drop 必须快速完成（实际 {:?}）",
            drop_started.elapsed()
        );
        assert!(!process_is_alive(pid), "子进程 {pid} 必须确实终止");
    }
}
