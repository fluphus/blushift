//! `makemkvcon64.exe` 命令行构造（**只构造 `Vec<String>`，从不执行**）。
//!
//! 依据官方 `usage.txt` 与 ARM 长期使用
//! 的参数组合（`--robot --messages=-stdout` + `info/mkv/backup`）：
//!
//! - `info <source>`：读取盘/标题列表；
//! - `mkv <source> <title id|all> <destination folder>`：转封装为 MKV；
//! - `backup <source> <destination folder>`：整盘备份（默认**不**解密，`--decrypt` 才解密）；
//! - source：`disc:<index>` / `dev:<device>` / `iso:<file>` / `file:<dir>`；
//! - 全局/命令开关：`-r`/`--robot`、`--messages=-stdout`、`--progress=-same`、
//!   `--noscan`、`--cache=<MB>`（BD 1024 / DVD 512 / 流式·备份 128）、
//!   `--minlength=<秒>`、`--decrypt`。
//!
//! ## 参数顺序约定（R64 真机修正）
//!
//! 选项以**结构化字段**保存（同名字段只会输出一次），[`MakemkvCommand::build`] 统一
//! 按固定协议顺序输出：`program, -r, --messages, --progress, --noscan, --cache,
//! --minlength, --decrypt(仅 backup), 扩展选项..., verb, positionals...`。
//!
//! **所有开关必须排在命令动词（`info`/`mkv`/`backup`）之前**。2026-11-28 真机冒烟
//! （R64）：app 旧实现输出 `makemkvcon64 mkv -r --messages=-stdout … disc:0 1 dir`
//! （verb 在最前），makemkvcon 把动词后的开关当成未知/位置参数处理，`--minlength=0`
//! 实际未生效 → 退回默认 `--minlength=120`，短标题在 `mkv` 阶段被 `MSG:3025` 全部跳过
//! （93s 无产物、PRGV 到 100% 后挂死）；手动把开关移到 `mkv` 前（并显式
//! `--minlength=0`）后 1 条命令即产出 `title_t01.mkv`。因此本构建器的契约是：
//!
//! - 开关**永远**在 verb 之前（usage.txt 的示例也是 `makemkvcon -r --cache=1 info disc:9999`）；
//! - 即使调用方乱序链式调用，`--progress` 仍固定在 `--messages` 之后；
//! - `--decrypt` 只在 `backup` 命令输出、不会重复追加。
//!
//! ## 硬约束
//!
//! 本模块**不执行任何命令、不访问光驱**；调用方（后续抓取编排模块）负责进程管理、
//! Job Object 绑定、`--noscan` 共存策略与光驱占用互斥。构造结果可直接用于
//! `std::process::Command::args`，但本任务范围内不允许真实运行。

use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::makemkv::model::{
    MediaKind, letter_token_in_text, normalize_drive_letter, parse_drive_letter_token,
    strip_dev_prefix,
};

/// 默认可执行文件名（Windows 安装目录下为 `makemkvcon64.exe`）。
pub const DEFAULT_MAKEMKVCON: &str = "makemkvcon64.exe";

/// `disc:9999` = 扫描全部盘位（官方 usage 示例：`makemkvcon -r --cache=1 info disc:9999`）。
pub const DISC_INDEX_ALL_DRIVES: u32 = 9999;

/// BD 转换建议缓存（MB）。来源：usage.txt「1024MB for Blu-ray conversion」。
pub const CACHE_MB_BLURAY: u32 = 1024;
/// DVD 转换建议缓存（MB）。来源：usage.txt「512MB for DVD conversion」。
pub const CACHE_MB_DVD: u32 = 512;
/// 流式/备份建议缓存（MB）。来源：usage.txt「About 128 MB is recommended for streaming and backup」。
pub const CACHE_MB_STREAM: u32 = 128;
/// 扫描盘位用的小缓存（MB）。来源：usage.txt 示例 `--cache=1`。
pub const CACHE_MB_SCAN: u32 = 1;

/// 按媒体类型选转换缓存（MB）。
///
/// `Unknown` 按 BD 上限处理（MakeMKV 默认缓存远大于 1024MB，这里只是下限建议）；
/// CD 不经过 MakeMKV，返回流式/备份建议值仅作兜底。
pub fn cache_mb_for(media: MediaKind) -> u32 {
    match media {
        MediaKind::BluRay | MediaKind::Unknown => CACHE_MB_BLURAY,
        MediaKind::Dvd => CACHE_MB_DVD,
        MediaKind::Cd => CACHE_MB_STREAM,
    }
}

/// makemkvcon 的 source 参数（`disc:` / `dev:` / `iso:` / `file:`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiscSource {
    /// `disc:<index>`：按 MakeMKV 的 disc index 选盘（index 由 `DRV` 映射）。
    Disc { index: u32 },
    /// `dev:<device>`：按 OS 设备名选盘。Windows 形如 `dev:F:`。
    Dev { device: String },
    /// `iso:<file>`：本地 ISO 镜像。
    Iso { path: String },
    /// `file:<dir>`：已 dump 的 BDMV/VIDEO_TS 目录树。
    File { path: String },
}

impl DiscSource {
    /// `disc:<index>`。
    pub fn disc(index: u32) -> Self {
        DiscSource::Disc { index }
    }

    /// `disc:9999`（扫描全部盘位）。
    pub fn all_drives() -> Self {
        DiscSource::Disc {
            index: DISC_INDEX_ALL_DRIVES,
        }
    }

    /// `dev:<device>`；设备名原样保存（调用方负责合法形式）。
    pub fn dev(device: impl Into<String>) -> Self {
        DiscSource::Dev {
            device: device.into(),
        }
    }

    /// 按盘符/槽位构造 `dev:` 设备名。
    ///
    /// - Windows：`dev:F:`；
    /// - Linux：槽位 `'0'..='9'` / `'a'..='z'` → `dev:/dev/srN`（MakeMKV 的
    ///   `dev:` source 接受 `/dev/srN`）；非槽位字符保留 Windows 风格 `dev:X:` 兜底。
    pub fn dev_letter(letter: char) -> Self {
        #[cfg(target_os = "linux")]
        {
            if let Some(device) = blushift_core::linux_sys::device_path_for_slot(letter) {
                return DiscSource::Dev { device };
            }
        }
        DiscSource::Dev {
            device: format!("{}:", letter.to_ascii_uppercase()),
        }
    }

    /// `iso:<file>`。
    pub fn iso(path: impl Into<String>) -> Self {
        DiscSource::Iso { path: path.into() }
    }

    /// `file:<dir>`。
    pub fn file(path: impl Into<String>) -> Self {
        DiscSource::File { path: path.into() }
    }

    /// 生成命令行参数（含 `disc:` 等前缀）。
    pub fn to_arg(&self) -> String {
        match self {
            DiscSource::Disc { index } => format!("disc:{index}"),
            DiscSource::Dev { device } => format!("dev:{device}"),
            DiscSource::Iso { path } => format!("iso:{path}"),
            DiscSource::File { path } => format!("file:{path}"),
        }
    }
}

impl fmt::Display for DiscSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_arg())
    }
}

/// `mkv` 命令的标题选择：`all` 或单个 title id。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSelection {
    /// 抓取全部标题（`mkv <source> all <dir>`）。
    All,
    /// 抓取单个标题（`mkv <source> <id> <dir>`）。
    Title(u32),
}

impl TitleSelection {
    /// 生成命令行参数。
    pub fn to_arg(self) -> String {
        match self {
            TitleSelection::All => "all".to_string(),
            TitleSelection::Title(id) => id.to_string(),
        }
    }
}

impl From<u32> for TitleSelection {
    fn from(id: u32) -> Self {
        TitleSelection::Title(id)
    }
}

impl fmt::Display for TitleSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_arg())
    }
}

/// `makemkvcon` 命令行构造器（builder）。
///
/// ```ignore
/// let args = MakemkvCommand::default_program()
///     .robot_io()
///     .noscan()
///     .cache_for_media(MediaKind::BluRay)
///     .info(DiscSource::disc(0))
///     .build();
/// // => ["makemkvcon64.exe", "-r", "--messages=-stdout", "--progress=-same",
/// //     "--noscan", "--cache=1024", "info", "disc:0"]
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MakemkvCommand {
    program: String,
    verb: Option<String>,
    robot: bool,
    messages_stdout: bool,
    progress_same: bool,
    noscan: bool,
    cache_mb: Option<u32>,
    minlength_seconds: Option<u32>,
    decrypt: bool,
    extra_options: Vec<String>,
    positionals: Vec<String>,
}

impl MakemkvCommand {
    /// 指定可执行文件（或含路径的程序名）。
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            verb: None,
            robot: false,
            messages_stdout: false,
            progress_same: false,
            noscan: false,
            cache_mb: None,
            minlength_seconds: None,
            decrypt: false,
            extra_options: Vec::new(),
            positionals: Vec::new(),
        }
    }

    /// 使用默认程序名 [`DEFAULT_MAKEMKVCON`]。
    pub fn default_program() -> Self {
        Self::new(DEFAULT_MAKEMKVCON)
    }

    /// 可执行文件名/路径。
    pub fn program(&self) -> &str {
        &self.program
    }

    /// 当前 `--minlength`（`None` = 不追加）。
    pub fn minlength_seconds(&self) -> Option<u32> {
        self.minlength_seconds
    }

    /// 替换 `--minlength`（用于 MakeMKV 2.0.0 BD+ 崩溃的受控重试）。
    pub fn with_minlength(mut self, seconds: u32) -> Self {
        self.minlength_seconds = Some(seconds);
        self
    }

    /// 当前命令动词（`info`/`mkv`/`backup`），未设置时 `None`。
    pub fn verb(&self) -> Option<&str> {
        self.verb.as_deref()
    }

    /// 已启用的选项（不含 program/verb/位置参数；顺序与 [`MakemkvCommand::build`]
    /// 一致）。选项是结构化字段，同名选项只出现一次。
    pub fn options(&self) -> Vec<String> {
        self.build_options()
    }

    /// 已追加的位置参数。
    pub fn positionals(&self) -> &[String] {
        &self.positionals
    }

    /// 是否启用 robot 模式（`-r` 或 `--robot`）。
    pub fn is_robot(&self) -> bool {
        self.robot
    }

    // ---- 命令动词 ------------------------------------------------------

    fn begin(&mut self, verb: &str) {
        self.verb = Some(verb.to_string());
        self.positionals.clear();
        // 切换 verb 时清理「只属于 backup」的旧选项，避免脏状态泄漏。
        if verb != "backup" {
            self.decrypt = false;
        }
    }

    /// `info <source>`：读取盘/标题信息。
    pub fn info(mut self, source: DiscSource) -> Self {
        self.begin("info");
        self.positionals.push(source.to_arg());
        self
    }

    /// `mkv <source> <title|all> <destination>`：转封装 MKV。
    pub fn mkv(
        mut self,
        source: DiscSource,
        title: impl Into<TitleSelection>,
        destination: impl AsRef<Path>,
    ) -> Self {
        self.begin("mkv");
        self.positionals.push(source.to_arg());
        self.positionals.push(title.into().to_arg());
        self.positionals.push(path_to_arg(destination.as_ref()));
        self
    }

    /// `backup <source> <destination>`：整盘备份；`decrypt = true` 时追加 `--decrypt`。
    pub fn backup(
        mut self,
        source: DiscSource,
        destination: impl AsRef<Path>,
        decrypt: bool,
    ) -> Self {
        self.begin("backup");
        self.decrypt = decrypt;
        self.positionals.push(source.to_arg());
        self.positionals.push(path_to_arg(destination.as_ref()));
        self
    }

    /// 追加**任意命令动词 + 位置参数**（R79：隐藏 `list` 命令等非 `info`/`mkv`/`backup`
    /// 的 robot 命令）。
    ///
    /// 开关仍按 [`MakemkvCommand::build`] 的固定顺序输出在动词**之前**（R64 真机修正）；
    /// 位置参数原样输出（调用方保证合法）。从不执行。
    pub fn action(mut self, verb: impl Into<String>, positionals: Vec<String>) -> Self {
        let verb = verb.into();
        self.begin(&verb);
        self.positionals = positionals;
        self
    }

    // ---- 选项 ----------------------------------------------------------

    /// `-r`（robot 模式；长别名 `--robot`）。
    pub fn robot(mut self) -> Self {
        self.robot = true;
        self
    }

    /// `--messages=-stdout`：MSG 输出到 stdout（robot 行式输出）。
    pub fn messages_stdout(mut self) -> Self {
        self.messages_stdout = true;
        self
    }

    /// `--progress=-same`：进度与消息输出到同一文件（须在 `--messages` 之后）。
    pub fn progress_same(mut self) -> Self {
        self.progress_same = true;
        self
    }

    /// robot 输出三件套：`-r --messages=-stdout --progress=-same`（顺序由 `build`
    /// 统一保证：`--progress` 在 `--messages` 之后）。
    pub fn robot_io(self) -> Self {
        self.robot().messages_stdout().progress_same()
    }

    /// `--noscan`：不主动扫描/轮询其它盘（与其他程序占用光驱共存；官方为此设计）。
    pub fn noscan(mut self) -> Self {
        self.noscan = true;
        self
    }

    /// `--cache=<MB>`：读缓存大小（MB）。
    pub fn cache(mut self, megabytes: u32) -> Self {
        self.cache_mb = Some(megabytes);
        self
    }

    /// 按媒体类型追加推荐的 `--cache`（BD 1024 / DVD 512）。
    pub fn cache_for_media(self, media: MediaKind) -> Self {
        self.cache(cache_mb_for(media))
    }

    /// `--minlength=<seconds>`：最小标题时长（mkv 转换会跳过更短的标题）。
    pub fn minlength(mut self, seconds: u32) -> Self {
        self.minlength_seconds = Some(seconds);
        self
    }

    /// `--decrypt`（仅 `backup` 有意义；`enabled = false` 时不追加，重复设置只输出一次）。
    pub fn decrypt(mut self, enabled: bool) -> Self {
        self.decrypt = enabled;
        self
    }

    /// 追加一个原样开关（供未来选项如 `--directio=true` 使用；调用方保证合法）。
    ///
    /// 重复追加同一字符串会被去重。
    pub fn option(mut self, arg: impl Into<String>) -> Self {
        let arg = arg.into();
        if !self.extra_options.contains(&arg) {
            self.extra_options.push(arg);
        }
        self
    }

    // ---- 输出 ----------------------------------------------------------

    /// 按固定协议顺序生成选项列表（保证 `--messages` 在 `--progress` 之前，
    /// `--decrypt` 只属于 `backup`）。
    fn build_options(&self) -> Vec<String> {
        let mut options = Vec::new();
        if self.robot {
            options.push("-r".to_string());
        }
        if self.messages_stdout {
            options.push("--messages=-stdout".to_string());
        }
        if self.progress_same {
            options.push("--progress=-same".to_string());
        }
        if self.noscan {
            options.push("--noscan".to_string());
        }
        if let Some(megabytes) = self.cache_mb {
            options.push(format!("--cache={megabytes}"));
        }
        if let Some(seconds) = self.minlength_seconds {
            options.push(format!("--minlength={seconds}"));
        }
        if self.decrypt && self.verb.as_deref() == Some("backup") {
            options.push("--decrypt".to_string());
        }
        options.extend(self.extra_options.iter().cloned());
        options
    }

    /// 生成完整参数向量：`[program, options..., verb?, positionals...]`。
    ///
    /// **所有开关必须在 verb 之前**（R64 真机修正，见模块文档）；`verb` 未设置时只
    /// 输出 program + 选项。
    ///
    /// **不执行**；可直接作为 `std::process::Command` 的 `program + args`。
    pub fn build(&self) -> Vec<String> {
        let options = self.build_options();
        let mut args = Vec::with_capacity(2 + options.len() + self.positionals.len());
        args.push(self.program.clone());
        args.extend(options);
        if let Some(verb) = &self.verb {
            args.push(verb.clone());
        }
        args.extend(self.positionals.iter().cloned());
        args
    }

    /// 供日志展示的单行命令（含简单引号转义；**不是**可直接执行的安全转义）。
    pub fn command_line(&self) -> String {
        self.build()
            .iter()
            .map(|arg| {
                if arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
                    format!("\"{}\"", arg.replace('"', "\\\""))
                } else {
                    arg.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl Default for MakemkvCommand {
    fn default() -> Self {
        Self::default_program()
    }
}

fn path_to_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// 解析 `DRV` 第 7 字段（设备路径/盘符）为盘符。
///
/// 接受 `F:`、`F:\`、`\\.\F:`、`dev:F:`；`/dev/sr0` 等无盘符路径返回 `None`。
/// 若输入本身是带盘符 `X:` 的驱动器名，也能找出 token（见
/// [`crate::makemkv::model::letter_token_in_text`]）。
pub fn parse_drv_letter(input: &str) -> Option<char> {
    normalize_drive_letter(input).or_else(|| letter_token_in_text(input))
}

/// Windows `dev:` source 参数：盘符 → `dev:F:`。
pub fn dev_arg_for_letter(letter: char) -> String {
    format!("dev:{}:", letter.to_ascii_uppercase())
}

/// 从 `dev:F:` 形式的参数解析盘符（非法返回 `None`）。
///
/// 要求显式 `dev:` 前缀（大小写不敏感）与盘符后的 `:`；只剥一次 `dev:`，
/// 因此 `dev:dev:F:` 非法、`dev:F`（缺冒号）也非法。剥离顺序与
/// [`normalize_drive_letter`] 一致：先 `dev:` 再 `\\.\`，故 `dev:\\.\F:` 也接受。
pub fn letter_from_dev_arg(input: &str) -> Option<char> {
    let rest = strip_dev_prefix(input.trim())?.trim();
    let rest = rest.strip_prefix(r"\\.\").unwrap_or(rest);
    parse_drive_letter_token(rest.trim(), true)
}

/// 常用命令便捷构造：`info` 读取指定源（robot 输出 + `--noscan` + 按媒体类型缓存）。
///
/// 选项全部输出在 `info` 动词**之前**（R64 真机修正；makemkvcon 只识别位于动词前的开关）。
///
/// ⚠ `--noscan` 是产品「播放/抓取共存」策略（官方为该场景设计）；它是否影响
/// 显式 `disc:<N>` 的盘面读取需 M0 实测（r2 待实测项）。如实测有影响，
/// 调用方可改用 [`MakemkvCommand::default_program`] 自行组合。
pub fn info_command(source: DiscSource, media: MediaKind) -> MakemkvCommand {
    MakemkvCommand::default_program()
        .robot_io()
        .noscan()
        .cache_for_media(media)
        .info(source)
}

/// 扫描全部盘位并列出驱动器（`info disc:9999`，官方示例的 1MB 小缓存）。
pub fn list_drives_command() -> MakemkvCommand {
    MakemkvCommand::default_program()
        .robot_io()
        .cache(CACHE_MB_SCAN)
        .info(DiscSource::all_drives())
}

/// 读取 DRV 盘位映射。`--noscan` 仍枚举设备，但跳过其它光驱的介质访问与插拔轮询。
pub fn drive_mapping_command() -> MakemkvCommand {
    list_drives_command().noscan()
}

/// 抓取单个/全部标题为 MKV。
pub fn mkv_command(
    source: DiscSource,
    title: impl Into<TitleSelection>,
    destination: impl AsRef<Path>,
    media: MediaKind,
) -> MakemkvCommand {
    MakemkvCommand::default_program()
        .robot_io()
        .noscan()
        .cache_for_media(media)
        .mkv(source, title, destination)
}

/// 整盘备份（`decrypt = true` 时解密视频流）。
///
/// 缓存固定用 [`CACHE_MB_STREAM`]（usage.txt：「About 128 MB is recommended for
/// streaming and backup」）；BD 转换用的 1024MB 不适用于 backup。
pub fn backup_command(
    source: DiscSource,
    destination: impl AsRef<Path>,
    decrypt: bool,
) -> MakemkvCommand {
    MakemkvCommand::default_program()
        .robot_io()
        .noscan()
        .cache(CACHE_MB_STREAM)
        .backup(source, destination, decrypt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_command_has_robot_io_and_cache() {
        let args = info_command(DiscSource::disc(0), MediaKind::BluRay).build();
        // R64 真机修正：所有开关在 `info` 之前。
        assert_eq!(
            args,
            vec![
                "makemkvcon64.exe",
                "-r",
                "--messages=-stdout",
                "--progress=-same",
                "--noscan",
                "--cache=1024",
                "info",
                "disc:0",
            ]
        );
    }

    #[test]
    fn list_drives_uses_disc_9999_and_small_cache() {
        let args = list_drives_command().build();
        assert_eq!(
            args,
            vec![
                "makemkvcon64.exe",
                "-r",
                "--messages=-stdout",
                "--progress=-same",
                "--cache=1",
                "info",
                "disc:9999",
            ]
        );
        assert_eq!(DiscSource::all_drives().to_arg(), "disc:9999");
    }

    #[test]
    fn drive_mapping_disables_media_access_during_enumeration() {
        let command = drive_mapping_command();
        assert_eq!(command.verb(), Some("info"));
        assert_eq!(command.positionals(), &["disc:9999"]);
        assert!(
            command
                .options()
                .iter()
                .any(|argument| argument == "--noscan")
        );
    }

    #[test]
    fn progress_follows_messages() {
        let args = MakemkvCommand::default_program().robot_io().build();
        let messages = args.iter().position(|a| a == "--messages=-stdout").unwrap();
        let progress = args.iter().position(|a| a == "--progress=-same").unwrap();
        assert!(messages < progress);
    }

    #[test]
    fn option_order_is_fixed_regardless_of_call_order() {
        // review Minor 9②：任何调用顺序下 build 都保证 --messages 先于 --progress。
        let args = MakemkvCommand::default_program()
            .progress_same()
            .noscan()
            .option("--directio=true")
            .messages_stdout()
            .minlength(90)
            .robot()
            .info(DiscSource::disc(2))
            .build();
        assert_eq!(
            args,
            vec![
                "makemkvcon64.exe",
                "-r",
                "--messages=-stdout",
                "--progress=-same",
                "--noscan",
                "--minlength=90",
                "--directio=true",
                "info",
                "disc:2",
            ]
        );
        // 重复追加同一扩展选项会去重。
        let cmd = MakemkvCommand::default_program()
            .option("--directio=true")
            .option("--directio=true");
        assert_eq!(cmd.options(), vec!["--directio=true"]);
        assert_eq!(cmd.build(), vec!["makemkvcon64.exe", "--directio=true"]);
    }

    #[test]
    fn mkv_all_titles() {
        let args = mkv_command(
            DiscSource::disc(1),
            TitleSelection::All,
            r"D:\Rips",
            MediaKind::BluRay,
        )
        .build();
        assert_eq!(
            args,
            vec![
                "makemkvcon64.exe",
                "-r",
                "--messages=-stdout",
                "--progress=-same",
                "--noscan",
                "--cache=1024",
                "mkv",
                "disc:1",
                "all",
                r"D:\Rips",
            ]
        );
    }

    #[test]
    fn mkv_single_title_accepts_u32() {
        let args = MakemkvCommand::default_program()
            .mkv(DiscSource::disc(0), 2u32, "out")
            .build();
        assert_eq!(args, vec!["makemkvcon64.exe", "mkv", "disc:0", "2", "out"]);
    }

    #[test]
    fn backup_decrypt_flag_is_emitted_once_and_only_for_backup() {
        let plain = backup_command(DiscSource::disc(0), "backup", false).build();
        assert!(!plain.iter().any(|a| a == "--decrypt"));
        // review Minor 9③：backup 使用流式/备份建议缓存 128MB。
        assert!(plain.iter().any(|a| a == "--cache=128"));
        assert!(!plain.iter().any(|a| a == "--cache=1024"));

        let decrypted = backup_command(DiscSource::disc(0), "backup", true).build();
        assert_eq!(decrypted.iter().filter(|a| *a == "--decrypt").count(), 1);
        // R64：开关（含 --decrypt）全部在 `backup` 动词之前。
        let verb = decrypted
            .iter()
            .position(|arg| arg == "backup")
            .expect("必须包含 backup 动词");
        let decrypt = decrypted
            .iter()
            .position(|arg| arg == "--decrypt")
            .expect("必须包含 --decrypt");
        assert!(decrypt < verb, "{decrypted:?}");
        assert_eq!(
            verb,
            decrypted.len() - 3,
            "backup 动词后只有 source+destination"
        );

        // review Minor 9①：decrypt(true) 与 backup(..., true) 同时设置也只输出一次。
        let duplicate = MakemkvCommand::default_program()
            .decrypt(true)
            .backup(DiscSource::disc(0), "backup", true)
            .build();
        assert_eq!(duplicate.iter().filter(|a| *a == "--decrypt").count(), 1);

        // 非 backup 命令不输出 --decrypt（切换 verb 后旧 decrypt 不泄漏）。
        let info = MakemkvCommand::default_program()
            .backup(DiscSource::disc(0), "backup", true)
            .info(DiscSource::disc(0))
            .build();
        assert!(!info.iter().any(|a| a == "--decrypt"));
    }

    #[test]
    fn cache_for_media_mapping() {
        assert_eq!(cache_mb_for(MediaKind::BluRay), 1024);
        assert_eq!(cache_mb_for(MediaKind::Dvd), 512);
        assert_eq!(cache_mb_for(MediaKind::Unknown), 1024);
        assert_eq!(cache_mb_for(MediaKind::Cd), 128);
        let args = MakemkvCommand::default_program()
            .cache_for_media(MediaKind::Dvd)
            .build();
        assert!(args.iter().any(|a| a == "--cache=512"));
    }

    #[test]
    fn source_arguments() {
        assert_eq!(DiscSource::disc(3).to_arg(), "disc:3");
        #[cfg(not(target_os = "linux"))]
        assert_eq!(DiscSource::dev_letter('f').to_arg(), "dev:F:");
        #[cfg(target_os = "linux")]
        assert_eq!(DiscSource::dev_letter('f').to_arg(), "dev:/dev/sr15");
        assert_eq!(DiscSource::dev_letter('F').to_arg(), "dev:F:");
        assert_eq!(DiscSource::dev("/dev/sr0").to_arg(), "dev:/dev/sr0");
        assert_eq!(
            DiscSource::iso(r"D:\movie.iso").to_arg(),
            r"iso:D:\movie.iso"
        );
        assert_eq!(DiscSource::file(r"D:\BDMV").to_arg(), r"file:D:\BDMV");
        assert_eq!(DiscSource::disc(1).to_string(), "disc:1");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_dev_letter_uses_sr_device_path() {
        assert_eq!(DiscSource::dev_letter('0').to_arg(), "dev:/dev/sr0");
        assert_eq!(DiscSource::dev_letter('9').to_arg(), "dev:/dev/sr9");
        assert_eq!(DiscSource::dev_letter('a').to_arg(), "dev:/dev/sr10");
        assert_eq!(DiscSource::dev_letter('z').to_arg(), "dev:/dev/sr35");
        // 非 Linux 槽位保留既有 Windows 风格兜底（不静默拼非法设备路径）。
        assert_eq!(DiscSource::dev_letter('F').to_arg(), "dev:F:");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn parse_drv_letter_forms() {
        assert_eq!(parse_drv_letter("F:"), Some('F'));
        assert_eq!(parse_drv_letter(r"F:\"), Some('F'));
        assert_eq!(parse_drv_letter(r"\\.\F:"), Some('F'));
        assert_eq!(parse_drv_letter("dev:F:"), Some('F'));
        assert_eq!(parse_drv_letter(r"dev:\\.\F:"), Some('F'));
        assert_eq!(
            parse_drv_letter("BD-RE PIONEER BD-RW BDR-211M 1.53 F:"),
            Some('F')
        );
        assert_eq!(parse_drv_letter("/dev/sr0"), None);
        assert_eq!(parse_drv_letter(""), None);
        assert_eq!(parse_drv_letter("先锋"), None);
        assert_eq!(dev_arg_for_letter('f'), "dev:F:");
    }

    #[test]
    fn letter_from_dev_arg_is_strict() {
        assert_eq!(letter_from_dev_arg("dev:F:"), Some('F'));
        assert_eq!(letter_from_dev_arg("DEV:f:"), Some('F'));
        assert_eq!(letter_from_dev_arg(r"dev:\\.\F:"), Some('F'));
        assert_eq!(letter_from_dev_arg("dev:F:\\"), Some('F'));
        // review Minor 10：缺冒号 / 重复 dev: / 无盘符路径都拒绝。
        assert_eq!(letter_from_dev_arg("F:"), None);
        assert_eq!(letter_from_dev_arg("dev:F"), None);
        assert_eq!(letter_from_dev_arg("dev:dev:F:"), None);
        assert_eq!(letter_from_dev_arg("dev:/dev/sr0"), None);
        assert_eq!(letter_from_dev_arg("dev:先锋"), None);
    }

    #[test]
    fn title_selection_args() {
        assert_eq!(TitleSelection::All.to_arg(), "all");
        assert_eq!(TitleSelection::Title(7).to_arg(), "7");
        assert_eq!(TitleSelection::from(3).to_arg(), "3");
    }

    #[test]
    fn options_are_ordered_and_verb_replaced() {
        let cmd = MakemkvCommand::default_program()
            .robot_io()
            .noscan()
            .minlength(120)
            .info(DiscSource::disc(0));
        let args = cmd.build();
        assert_eq!(
            args,
            vec![
                "makemkvcon64.exe",
                "-r",
                "--messages=-stdout",
                "--progress=-same",
                "--noscan",
                "--minlength=120",
                "info",
                "disc:0",
            ],
            "R64：开关必须在 info 动词之前"
        );
        assert_eq!(cmd.verb(), Some("info"));
        assert!(cmd.is_robot());

        // 后设置 verb 会清空旧位置参数，避免 info 参数混入 mkv。
        let cmd = MakemkvCommand::default_program()
            .info(DiscSource::disc(0))
            .mkv(DiscSource::disc(0), TitleSelection::All, "out");
        assert_eq!(cmd.verb(), Some("mkv"));
        assert_eq!(cmd.positionals(), &["disc:0", "all", "out"]);
    }

    #[test]
    fn command_line_quotes_arguments_with_spaces() {
        let cmd = MakemkvCommand::default_program().mkv(
            DiscSource::file(r"D:\My Disc\BDMV"),
            TitleSelection::All,
            r"D:\Out Dir",
        );
        assert_eq!(
            cmd.command_line(),
            r#"makemkvcon64.exe mkv "file:D:\My Disc\BDMV" all "D:\Out Dir""#
        );
    }
}
