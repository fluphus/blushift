//! R57：CD「镜像验收」（真实 XLD 抓轨数据 → PCM → 整轨/分轨 FLAC + CUE/log 产物）。
//!
//! 与 [`crate::cd::real_fixture`]（R44，验证 `Toc`/`ids`/`crc` 协议层对真实
//! XLD 数据的兼容性）互补：本模块走**真实产物链路**——用官方 `flac.exe` 把
//! 真实 FLAC 解码成 PCM，再调用生产实现 [`crate::cd::encoder::XiphFlacEncoder`]
//! 生成整轨/分轨 FLAC，最后用官方 `flac`/`metaflac` 逐 block 断言产物。
//!
//! 参考版本（**音频/大文件不入库**）：日本 2025-11-26
//! 久保田利伸「1, 2, Play / Left & Right [期間生産限定盤]」（SECL-3276~7）：
//! 2 轨 FLAC 分轨 + 同名 CUE + XLD log + Cover.jpg。这是 XLD（macOS）抓轨，
//! 不是 EAC；`Gap status: Analyzed, Appended (except HTOA)` 表示 Track 02 的
//! 150 帧 pregap 被追加进 Track 01 文件尾部，所以两个分轨 FLAC 解码后的 PCM
//! **直接拼接即为整盘音频镜像**（29918 扇区），无需再合成 gap。
//!
//! ## 为什么全部 `#[ignore]` + env 门禁
//!
//! 真实数据与 FLAC 工具只存在于开发机，默认 `cargo test --lib` 必须离线可过，
//! 因此本模块全部测试 `#[ignore]`，且未设置 env / 缺工具/缺数据时打印
//! `[skip]` 后直接返回（即使 `--ignored` 也不会失败）；测试内不联网
//! （唯一的 live 测试还需 `BLUSHIFT_ONLINE_TEST=1`）。
//!
//! ## 环境变量与目录布局
//!
//! ```text
//! # 工作目录（工具 + 产物；.scratch/ 已被 .gitignore 忽略）
//! $env:BLUSHIFT_CD_ACCEPTANCE_DIR = "<repo>\.scratch\cd-acceptance"
//! # 真实数据目录（只读；路径含日文/全角字符）
//! $env:BLUSHIFT_CD_ACCEPTANCE_SRC = '<fixture-dir>\album'
//! ```
//!
//! 工具（官方 FLAC 1.5.0 Windows 构建，从 `.scratch/cd-deps/flac-1.5.0-win.zip`
//! 的 `Win64/` 解压；工具许可：FLAC 工具链 GNU GPL v2+ / libFLAC BSD-3-Clause）：
//!
//! ```text
//! .scratch/cd-acceptance/tools/flac.exe      # 编解码 + `flac -t`
//! .scratch/cd-acceptance/tools/libFLAC.dll   # 上面两个 exe 的依赖
//! .scratch/cd-acceptance/tools/metaflac.exe  # block/标签断言
//! ```
//!
//! 运行（`app/src-tauri` 下）：
//!
//! ```text
//! cargo test --lib acceptance -- --ignored --nocapture --test-threads=1
//! # 仅 live AR 404（可选、需联网）：
//! $env:BLUSHIFT_ONLINE_TEST = "1"
//! cargo test --lib acceptance_live -- --ignored --nocapture
//! ```
//!
//! ## 覆盖内容（真实数据 + 真实工具）
//!
//! 1. `acceptance_decode_pcm_ids_and_ar_crcs`：`flac -d` 解码两轨为 raw PCM →
//!    长度/TOC/disc ID（CDDB 11018E02、AR id1/id2、MB DiscID）与 R44 已知值一致；
//!    拼接整盘镜像；按 AR 语义（首轨跳前 5 扇区、末轨跳后 5 扇区）计算 v1/v2
//!    CRC 与 XLD log 的 4 个 signature 对账；EAC CRC32 与 log 2/2 对账；
//!    并验证「整盘镜像按轨切出的 PCM」与分轨文件解码 PCM 得到同一组 CRC
//!    （编码器整轨请求就是这样拼的）。
//! 2. `acceptance_whole_image_flac_blocks_and_tags`：用生产编码器生成整轨 FLAC
//!    （`-5 --verify --silent` + `--cuesheet` 净化 CUE + `--tag-from-file=CUESHEET=<完整CUE>`
//!    + `--picture=3|image/jpeg|||<Cover.jpg>`），再跑官方 `flac -t`、
//!    `metaflac --list --block-type=...` 断言 Type 0/4/5/6 block、CUESHEET
//!    的 CD lead-in/track/index 偏移、PICTURE 的 MIME/type/size、Vorbis Comment
//!    里的完整 CUE 文本与日文标签（严格 UTF-8、无 U+FFFD 乱码），最后整轨
//!    回解 PCM 与源 PCM **逐字节相等**。
//! 3. `acceptance_split_tracks_flac_tags_and_pictures`：分轨 FLAC ×2（PICTURE +
//!    标题/艺术家/ISRC/日期/DiscID/MB DiscID 标签），逐轨 `flac -t`、metaflac
//!    block/标签断言、回解 PCM 逐字节比对、确认分轨**没有** CUESHEET block。
//! 4. `acceptance_cue_and_log_products`：生成整轨/分轨 CUE（与源 XLD CUE 的
//!    TITLE/PERFORMER/ISRC/DISCID 关键字段一致、INDEX 偏移与 XLD log TOC 对账）
//!  + EAC 风格文本 log（TOC 表/读偏移/AR 段落/逐轨 CRC/自校验 SHA-256）与
//!    JSON sidecar（parse 回环）。
//! 5. `acceptance_live_accuraterip_expected_404`（可选）：AR 在线查询预期
//!    「未收录」（与 XLD log 一致；需 `BLUSHIFT_ONLINE_TEST=1`，本仓库 CI/
//!    默认验证不跑）。
//!
//! ## 未覆盖（实盘相关）
//!
//! - 不访问光驱：PCM 来自真实抓轨 FLAC 的解码，**不是**本次从盘上读取；
//!   drive offset 校正/PureRead/cache defeat/C2/重读/抖动等读盘行为未验证
//!   （由 R44 的 ±2939 偏移搜索与 cyanrip 后端单测覆盖语义，非实盘）。
//! - 未运行 cyanrip/backend/pipeline 全链路（无盘无法触发 `RippingBackend`）；
//!   pipeline 的 fake backend 单测覆盖编排。
//! - HTOA：本盘无 HTOA；HTOA 分割路径只由编码器 fake runner 单测覆盖。
//! - 在线 AR/CTDB/MB/CAA 只在可选 live 测试里查 AR「未收录」，不校验 confidence。

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::cd::crc::{ar_crc_v1_v2, eac_crc32};
use crate::cd::cue::{
    self, CueLayout, CueMetadata, CueOptions, CueTrackMetadata, GapPolicy, HtoaStatus,
};
use crate::cd::encoder::{
    AlbumTags, FlacEncoder, FlacEncoderConfig, PictureSpec, SplitTracksEncodeRequest,
    TrackEncodeSource, TrackTags, WholeImageEncodeRequest, XiphFlacEncoder, track_file_name,
};
use crate::cd::ids::{accurate_rip_ids, cddb_id, mb_discid, mb_toc_offsets, mb_toc_string};
use crate::cd::log::{
    self, ArVerdict, DiscIdentifiers, DriveLogInfo, HtoaLog, OffsetSource, OutputFileLog,
    OutputKind, ReadModeLog, RipLog, ToolInfo, TrackLog,
};
use crate::cd::toc::{Toc, TrackKind, format_msf, parse_msf};

// ----------------------------------------------------------------------
// 环境变量 / 源文件 / 期望值
// ----------------------------------------------------------------------

/// 工作目录（放 tools/ 与产物；`.scratch/` 已被 gitignore，不入库）。
const ENV_ACCEPTANCE_DIR: &str = "BLUSHIFT_CD_ACCEPTANCE_DIR";
/// 真实数据目录（只读）。
const ENV_ACCEPTANCE_SRC: &str = "BLUSHIFT_CD_ACCEPTANCE_SRC";
/// live 网络查询总开关（与 `cd::real_fixture` / `cd::online` 同一约定）。
const ENV_ONLINE: &str = "BLUSHIFT_ONLINE_TEST";

const SRC_FLAC_TRACK1: &str = "01 1, 2, Play.flac";
const SRC_FLAC_TRACK2: &str = "02 Left & Right.flac";
const SRC_CUE: &str = "1, 2, Play ／ Left & Right [期間生産限定盤].cue";
const SRC_LOG: &str = "1, 2, Play ／ Left & Right [期間生産限定盤].log";
const SRC_COVER: &str = "Cover.jpg";

const TRACK1_TITLE: &str = "1, 2, Play";
const TRACK2_TITLE: &str = "Left & Right";
const ALBUM_TITLE: &str = "1, 2, Play / Left & Right [期間生産限定盤]";
const ALBUM_ARTIST: &str = "久保田利伸";
const TRACK1_ISRC: &str = "JPU902503122";
const TRACK2_ISRC: &str = "JPU902503123";
const ALBUM_DATE: &str = "2025";
const GENRE: &str = "R&B";

/// Track 01 INDEX 01 绝对 LBA。
const EXP_TRACK1_START: u32 = 0;
/// Track 02 INDEX 01 绝对 LBA。
const EXP_TRACK2_START: u32 = 13_159;
/// 整盘 lead-out（Track 02 结束扇区 29917 + 1）。
const EXP_LEADOUT: u32 = 29_918;
/// Track 02 标准 2 秒 pregap（XLD `Gap status: Appended` 追加到 Track 01 文件尾）。
const EXP_TRACK2_PREGAP: u32 = 150;
/// XLD log `Read offset correction`（PIONEER BD-RW BDR-X13U）。
const EXP_READ_OFFSET: i32 = 667;
/// CUE `REM DISCID`（CDDB/FreeDB ID）。
const EXP_CDDB_ID: u32 = 0x1101_8E02;
/// AccurateRip disc id v1 / v2。
const EXP_AR_ID1: u32 = 0x0000_A845;
const EXP_AR_ID2: u32 = 0x0001_C569;
/// MusicBrainz DiscID（由 TOC 计算；物理 CD 版未提交到 MB）。
const EXP_MB_DISCID: &str = "bfkgp.21RQcbDQU4i0hkyp2DJ4I-";
/// XLD log 每轨 EAC 风格 CRC32（整轨 PCM，null sample 参与）。
const EXP_TRACK1_CRC32: u32 = 0x2100_6F82;
const EXP_TRACK2_CRC32: u32 = 0xF492_D4C6;
/// XLD log 每轨 AccurateRip v1/v2 signature（= AR 逐轨 CRC）。
const EXP_TRACK1_AR_V1: u32 = 0x1DAF_C6AB;
const EXP_TRACK1_AR_V2: u32 = 0xB423_E3E4;
const EXP_TRACK2_AR_V1: u32 = 0x948F_C145;
const EXP_TRACK2_AR_V2: u32 = 0x0B1A_6BC6;
/// 官方 DriveOffsets.bin 里 PIONEER BD-RW BDR-X13U 的提交次数（快照 2026-11）。
const EXP_DRIVE_SUBMISSIONS: u32 = 191;
/// 真实源分轨 FLAC 的 STREAMINFO 总采样数（= 扇区 × 588）。
const EXP_TRACK1_SAMPLES: u64 = 13_159 * 588;
const EXP_TRACK2_SAMPLES: u64 = 16_759 * 588;
/// 整盘镜像总采样数 / 字节数。
const EXP_IMAGE_SAMPLES: u64 = EXP_LEADOUT as u64 * 588;
/// 整盘镜像 PCM（70,367,136 B）的 MD5 / SHA-256，由 FLAC STREAMINFO MD5 与
/// 独立 Get-FileHash 双算得到（用于校验 `--verify`/回解 MD5）。
const EXP_IMAGE_MD5: &str = "7d8e9a3b8a2f5de9d518d1473995ed06";
const EXP_IMAGE_SHA256: &str = "797e738a762da1009f0d1a1dd455ea08bc6f3d21731de01d2721847d67d25ae2";
/// Cover.jpg 的真实字节数（PICTURE block `data length` 断言用）。
const EXP_COVER_BYTES: u64 = 5_086_865;
/// 整轨 FLAC 输出文件名（ASCII，便于跨平台；元数据里的标题仍是日文）。
const IMAGE_FILE_NAME: &str = "Bluray-SECL-3276.flac";
const CUE_STEM: &str = "Bluray-SECL-3276";
/// log 生成时间固定，保证 `--nocapture` 输出可复现（SHA-256 自校验只依赖 body）。
const LOG_GENERATED_AT: &str = "2026-11-28T15:04:35+08:00";

const AR_SKIP_BYTES: usize = 5 * 588 * 4;
const BYTES_PER_SECTOR: usize = 2352;

// ----------------------------------------------------------------------
// 环境装载 / 工具调用
// ----------------------------------------------------------------------

/// 验收环境：工作目录 + 真实数据目录 + 官方 FLAC 工具路径。
struct AcceptanceEnv {
    work: PathBuf,
    src: PathBuf,
    flac: PathBuf,
    metaflac: PathBuf,
}

impl AcceptanceEnv {
    /// 读取 env；未设置/缺源文件/缺工具时打印 `[skip]` 返回 `None`。
    fn load(test: &str) -> Option<Self> {
        let Some(work) = env_path_or_skip(ENV_ACCEPTANCE_DIR, test) else {
            return None;
        };
        let Some(src) = env_path_or_skip(ENV_ACCEPTANCE_SRC, test) else {
            return None;
        };
        for name in [
            SRC_FLAC_TRACK1,
            SRC_FLAC_TRACK2,
            SRC_CUE,
            SRC_LOG,
            SRC_COVER,
        ] {
            if !src.join(name).is_file() {
                eprintln!("[skip] {test}: 源目录缺少 {name}（{}）", src.display());
                return None;
            }
        }
        let tools = work.join("tools");
        let flac = tools.join("flac.exe");
        let metaflac = tools.join("metaflac.exe");
        if !flac.is_file() || !metaflac.is_file() {
            eprintln!(
                "[skip] {test}: 缺少官方工具 {} / {}（从 flac-1.5.0-win.zip 的 Win64/ 解压）",
                flac.display(),
                metaflac.display()
            );
            return None;
        }
        Some(Self {
            work,
            src,
            flac,
            metaflac,
        })
    }

    /// 源数据文件（只读）。
    fn source(&self, name: &str) -> PathBuf {
        self.src.join(name)
    }

    /// 读取源文本（UTF-8，无 BOM 由调用方断言）。
    fn source_text(&self, name: &str) -> String {
        let path = self.source(name);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("读取 {} 失败：{error}", path.display()))
    }

    /// 清空并重建工作子目录（可重复运行，避免旧产物干扰断言）。
    fn fresh_dir(&self, name: &str) -> PathBuf {
        let dir = self.work.join(name);
        if dir.is_dir() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        std::fs::create_dir_all(&dir)
            .unwrap_or_else(|error| panic!("创建 {} 失败：{error}", dir.display()));
        dir
    }

    fn flac_version(&self) -> String {
        let output = run_tool(&self.flac, &["--version"], None);
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// `flac -d --force-raw-format ...` 解码成 headerless PCM。
    fn decode_raw(&self, source: &Path, output: &Path, label: &str) -> Vec<u8> {
        if output.is_file() {
            let _ = std::fs::remove_file(output);
        }
        let output_arg = output.display().to_string();
        let source_arg = source.display().to_string();
        let args = [
            "-d",
            "-s",
            "-f",
            "--force-raw-format",
            "--endian=little",
            "--sign=signed",
            "-o",
            output_arg.as_str(),
            source_arg.as_str(),
        ];
        let result = run_tool(&self.flac, &args, None);
        assert!(
            result.success(),
            "{label}: flac -d 失败（exit={:?}）：{}",
            result.code,
            String::from_utf8_lossy(&result.stderr)
        );
        std::fs::read(output).unwrap_or_else(|error| {
            panic!("{label}: 读取解码产物 {} 失败：{error}", output.display())
        })
    }

    /// `flac -t --totally-silent <file>`：解码校验（真实产物必过）。
    fn assert_flac_test(&self, file: &Path, label: &str) {
        let file_arg = file.display().to_string();
        let result = run_tool(&self.flac, &["-t", "--totally-silent", &file_arg], None);
        assert!(
            result.success(),
            "{label}: flac -t 失败（exit={:?}）：{}",
            result.code,
            String::from_utf8_lossy(&result.stderr)
        );
    }

    /// 执行 metaflac 并返回严格 UTF-8 stdout（Windows 上 pipe 输出是 UTF-8；
    /// 非法 UTF-8 直接说明产物标签乱码，断言失败）。
    ///
    /// 注意：官方 Windows 构建的 metaflac 以**文本模式**写 stdout，多行标签值
    /// 里的 LF 会被转成 CRLF；这里统一归一化，并另用 FLAC 文件字节断言标签
    /// 的真实存储内容（见测试 2），避免把 stdout 转行当成元数据差异。
    fn metaflac_text(&self, args: &[&str], label: &str) -> String {
        let result = run_tool(&self.metaflac, args, None);
        assert!(
            result.success(),
            "{label}: metaflac 失败（exit={:?}）：{}",
            result.code,
            String::from_utf8_lossy(&result.stderr)
        );
        let text = String::from_utf8(result.stdout).unwrap_or_else(|error| {
            panic!("{label}: metaflac 输出不是合法 UTF-8（标签乱码）：{error}")
        });
        text.replace("\r\n", "\n")
    }

    /// `metaflac --list --block-type=...`（断言 block 用）。
    fn metaflac_list(&self, file: &Path, block_types: &str, label: &str) -> String {
        let file_arg = file.display().to_string();
        let block_arg = format!("--block-type={block_types}");
        self.metaflac_text(&["--list", &block_arg, &file_arg], label)
    }

    /// `metaflac --show-tag=NAME`（返回标签值，去掉行尾换行）。
    fn show_tag(&self, file: &Path, name: &str) -> String {
        let file_arg = file.display().to_string();
        let flag = format!("--show-tag={name}");
        let text = self.metaflac_text(&[&flag, &file_arg], &format!("show-tag {name}"));
        let prefix = format!("{name}=");
        let value = text
            .strip_prefix(&prefix)
            .unwrap_or_else(|| panic!("{name}: 输出不以 {prefix:?} 开头：{text:?}"));
        value.trim_end_matches(['\r', '\n']).to_string()
    }

    /// `metaflac --show-FLAG`（STREAMINFO 单项）。
    fn streaminfo(&self, file: &Path, flag: &str) -> String {
        let file_arg = file.display().to_string();
        self.metaflac_text(&[flag, &file_arg], flag)
            .trim()
            .to_string()
    }
}

fn env_path_or_skip(name: &str, test: &str) -> Option<PathBuf> {
    let Some(raw) = std::env::var_os(name) else {
        eprintln!("[skip] {test}: 未设置 {name}（真实夹具/工具不入库，见模块文档）");
        return None;
    };
    let path = PathBuf::from(raw);
    if !path.is_dir() {
        eprintln!("[skip] {test}: {name}={} 不是目录", path.display());
        return None;
    }
    Some(path)
}

struct ToolOutput {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl ToolOutput {
    fn success(&self) -> bool {
        self.code == Some(0)
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 运行外部工具（真实 FLAC 1.5.0）；可选把某个文件接到 stdin。
fn run_tool(program: &Path, args: &[&str], stdin_path: Option<&Path>) -> ToolOutput {
    let mut command = Command::new(program);
    command.args(args);
    if let Some(path) = stdin_path {
        let file = std::fs::File::open(path)
            .unwrap_or_else(|error| panic!("打开 stdin 文件 {} 失败：{error}", path.display()));
        command.stdin(Stdio::from(file));
    } else {
        command.stdin(Stdio::null());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|error| panic!("启动 {} 失败：{error}", program.display()));
    ToolOutput {
        code: output.status.code(),
        stdout: output.stdout,
        stderr: output.stderr,
    }
}

fn write_text_file(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .unwrap_or_else(|error| panic!("创建 {} 失败：{error}", parent.display()));
    }
    std::fs::write(path, text.as_bytes())
        .unwrap_or_else(|error| panic!("写入 {} 失败：{error}", path.display()));
}

/// 严格 UTF-8 + 无替换字符（U+FFFD）断言：Windows 代码页/argv 处理错误最典型
/// 症状就是日文变成 U+FFFD。调用方还会逐项断言日文标签值等于原文。
fn assert_clean_utf8(text: &str, label: &str) {
    assert!(
        !text.contains('\u{fffd}'),
        "{label}: 出现 U+FFFD 替换字符（编码损坏）"
    );
}

/// 字节串包含判断（线性扫描；用于在 FLAC 文件字节里找 Vorbis Comment 值）。
fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    let mut offset = 0usize;
    while let Some(position) = haystack[offset..].iter().position(|byte| *byte == first) {
        let start = offset + position;
        if haystack[start..].starts_with(needle) {
            return true;
        }
        offset = start + 1;
    }
    false
}

// ----------------------------------------------------------------------
// TOC / 元数据 / 期望 CUE 文本
// ----------------------------------------------------------------------

/// 真实夹具 TOC：由 XLD log TOC 表 + 实测 gap 追加策略构造（与 R44 一致）。
fn acceptance_toc() -> Toc {
    Toc::from_layout(
        &[
            (EXP_TRACK1_START, TrackKind::Audio, None),
            (
                EXP_TRACK2_START,
                TrackKind::Audio,
                Some(EXP_TRACK2_START - EXP_TRACK2_PREGAP),
            ),
        ],
        EXP_LEADOUT,
    )
    .expect("真实夹具 TOC 合法")
}

fn album_tags() -> AlbumTags {
    AlbumTags {
        album: Some(ALBUM_TITLE.to_string()),
        album_artist: Some(ALBUM_ARTIST.to_string()),
        date: Some(ALBUM_DATE.to_string()),
        genre: None,
        cddb_id: Some(format!("{EXP_CDDB_ID:08X}")),
        musicbrainz_disc_id: Some(EXP_MB_DISCID.to_string()),
        musicbrainz_album_id: None,
    }
}

fn cue_metadata() -> CueMetadata {
    CueMetadata {
        catalog: None,
        cddb_id: Some(EXP_CDDB_ID),
        mb_discid: Some(EXP_MB_DISCID.to_string()),
        album_performer: Some(ALBUM_ARTIST.to_string()),
        album_title: Some(ALBUM_TITLE.to_string()),
        genre: None,
        date: None,
        tracks: vec![
            CueTrackMetadata {
                number: 1,
                title: Some(TRACK1_TITLE.to_string()),
                performer: Some(ALBUM_ARTIST.to_string()),
                isrc: Some(TRACK1_ISRC.to_string()),
                pre_emphasis: false,
            },
            CueTrackMetadata {
                number: 2,
                title: Some(TRACK2_TITLE.to_string()),
                performer: Some(ALBUM_ARTIST.to_string()),
                isrc: Some(TRACK2_ISRC.to_string()),
                pre_emphasis: false,
            },
        ],
    }
}

fn track_tags(album: &AlbumTags, number: u8) -> Vec<crate::cd::encoder::Tag> {
    let (title, isrc) = match number {
        1 => (TRACK1_TITLE, TRACK1_ISRC),
        2 => (TRACK2_TITLE, TRACK2_ISRC),
        other => panic!("夹具只有 2 轨，收到轨号 {other}"),
    };
    TrackTags {
        album: album.clone(),
        title: Some(title.to_string()),
        artist: Some(ALBUM_ARTIST.to_string()),
        number: Some(number),
        total: Some(2),
        isrc: Some(isrc.to_string()),
        musicbrainz_track_id: None,
    }
    .to_tags()
}

fn cue_common_options(layout: CueLayout) -> CueOptions {
    CueOptions::new(layout)
        .with_metadata(cue_metadata())
        .with_htoa(HtoaStatus::NotCandidate)
        .with_gap_policy(GapPolicy::AppendedToPrevious)
        .with_comment(format!("Blushift {}", env!("CARGO_PKG_VERSION")))
}

/// 期望的整轨 CUE（`render_cue` 确定性输出回归锚点）。
fn expected_image_cue() -> String {
    let version = env!("CARGO_PKG_VERSION");
    concat!(
        "REM COMMENT \"Blushift ",
        "{}",
        "\"\n",
        "REM DISCID 11018E02\n",
        "REM MUSICBRAINZ_DISCID bfkgp.21RQcbDQU4i0hkyp2DJ4I-\n",
        "PERFORMER \"久保田利伸\"\n",
        "TITLE \"1, 2, Play / Left & Right [期間生産限定盤]\"\n",
        "FILE \"Bluray-SECL-3276.flac\" WAVE\n",
        "  TRACK 01 AUDIO\n",
        "    TITLE \"1, 2, Play\"\n",
        "    PERFORMER \"久保田利伸\"\n",
        "    ISRC JPU902503122\n",
        "    INDEX 01 00:00:00\n",
        "  TRACK 02 AUDIO\n",
        "    TITLE \"Left & Right\"\n",
        "    PERFORMER \"久保田利伸\"\n",
        "    ISRC JPU902503123\n",
        "    INDEX 00 02:53:34\n",
        "    INDEX 01 02:55:34\n",
    )
    .replace("{}", version)
}

fn expected_split_cue() -> String {
    let version = env!("CARGO_PKG_VERSION");
    concat!(
        "REM COMMENT \"Blushift ",
        "{}",
        "\"\n",
        "REM DISCID 11018E02\n",
        "REM MUSICBRAINZ_DISCID bfkgp.21RQcbDQU4i0hkyp2DJ4I-\n",
        "PERFORMER \"久保田利伸\"\n",
        "TITLE \"1, 2, Play / Left & Right [期間生産限定盤]\"\n",
        "FILE \"01 - 1, 2, Play.flac\" WAVE\n",
        "  TRACK 01 AUDIO\n",
        "    TITLE \"1, 2, Play\"\n",
        "    PERFORMER \"久保田利伸\"\n",
        "    ISRC JPU902503122\n",
        "    INDEX 01 00:00:00\n",
        "  TRACK 02 AUDIO\n",
        "    TITLE \"Left & Right\"\n",
        "    PERFORMER \"久保田利伸\"\n",
        "    ISRC JPU902503123\n",
        "    INDEX 00 02:53:34\n",
        "FILE \"02 - Left & Right.flac\" WAVE\n",
        "    INDEX 01 00:00:00\n",
    )
    .replace("{}", version)
}

/// 解码真实分轨 FLAC 并校验长度（整盘镜像 = 两轨 PCM 直接拼接）。
fn decode_source_tracks(env: &AcceptanceEnv, subdir: &str) -> (Vec<u8>, Vec<u8>) {
    let dir = env.fresh_dir(subdir);
    let track1 = env.decode_raw(
        &env.source(SRC_FLAC_TRACK1),
        &dir.join("track01.raw"),
        "Track 01",
    );
    let track2 = env.decode_raw(
        &env.source(SRC_FLAC_TRACK2),
        &dir.join("track02.raw"),
        "Track 02",
    );
    assert_eq!(
        track1.len(),
        13_159 * BYTES_PER_SECTOR,
        "Track 01 解码长度应含下一轨 pregap（13159 扇区）"
    );
    assert_eq!(
        track2.len(),
        16_759 * BYTES_PER_SECTOR,
        "Track 02 解码长度应到 lead-out"
    );
    assert_eq!(
        (track1.len() + track2.len()) / BYTES_PER_SECTOR,
        EXP_LEADOUT as usize,
        "两轨拼接应等于整盘音频长度"
    );
    // raw 文件随后由内存副本使用；删掉中间文件省磁盘（70MB/份）。
    let _ = std::fs::remove_file(dir.join("track01.raw"));
    let _ = std::fs::remove_file(dir.join("track02.raw"));
    (track1, track2)
}

fn merge_image(track1: &[u8], track2: &[u8]) -> Vec<u8> {
    let mut image = Vec::with_capacity(track1.len() + track2.len());
    image.extend_from_slice(track1);
    image.extend_from_slice(track2);
    assert_eq!(
        image.len(),
        EXP_IMAGE_SAMPLES as usize * 4,
        "整盘镜像字节数"
    );
    image
}

// ----------------------------------------------------------------------
// 源 CUE / XLD log 解析（测试内最小解析器；cd::cue/cd::log 只有生成器）
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct SourceCueTrack {
    number: u8,
    title: Option<String>,
    performer: Option<String>,
    isrc: Option<String>,
    index01: Option<u32>,
    index00: Option<u32>,
}

#[derive(Debug, Clone, Default)]
struct SourceCue {
    album_title: Option<String>,
    album_performer: Option<String>,
    genre: Option<String>,
    date: Option<String>,
    discid: Option<u32>,
    replaygain_lines: usize,
    files: Vec<String>,
    tracks: Vec<SourceCueTrack>,
}

fn unquote(text: &str) -> String {
    let trimmed = text.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(trimmed)
        .to_string()
}

fn first_quoted_or_token(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return rest[..end].to_string();
        }
    }
    trimmed
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string()
}

fn parse_hex_u32(text: &str) -> Option<u32> {
    u32::from_str_radix(text.trim(), 16).ok()
}

/// 解析源 XLD CUE（也用于解析我们自己生成的 CUE）。
fn parse_source_cue(text: &str) -> SourceCue {
    let mut cue = SourceCue::default();
    let mut current: Option<usize> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("REM ") {
            let (key, value) = rest.split_once(' ').unwrap_or((rest, ""));
            match key.trim().to_ascii_uppercase().as_str() {
                "GENRE" => cue.genre = Some(unquote(value)),
                "DATE" => cue.date = Some(unquote(value)),
                "DISCID" => cue.discid = parse_hex_u32(value),
                key if key.starts_with("REPLAYGAIN") => cue.replaygain_lines += 1,
                _ => {}
            }
            continue;
        }
        let (keyword, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        match keyword.to_ascii_uppercase().as_str() {
            "TITLE" | "PERFORMER" => {
                let value = unquote(rest);
                match current.and_then(|index| cue.tracks.get_mut(index)) {
                    Some(track) if keyword.eq_ignore_ascii_case("TITLE") => {
                        track.title = Some(value);
                    }
                    Some(track) => track.performer = Some(value),
                    None if keyword.eq_ignore_ascii_case("TITLE") => {
                        cue.album_title = Some(value);
                    }
                    None => cue.album_performer = Some(value),
                }
            }
            "FILE" => cue.files.push(first_quoted_or_token(rest)),
            "TRACK" => {
                if let Some(number) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|token| token.parse::<u8>().ok())
                {
                    cue.tracks.push(SourceCueTrack {
                        number,
                        ..SourceCueTrack::default()
                    });
                    current = Some(cue.tracks.len() - 1);
                }
            }
            "ISRC" => {
                if let Some(track) = current.and_then(|index| cue.tracks.get_mut(index)) {
                    track.isrc = Some(rest.trim().to_string());
                }
            }
            "INDEX" => {
                if let (Some(index), Some((kind, position))) =
                    (current, rest.trim().split_once(' '))
                {
                    if let Some(track) = cue.tracks.get_mut(index) {
                        match kind.trim() {
                            "01" => track.index01 = parse_msf(position),
                            "00" => track.index00 = parse_msf(position),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    cue
}

#[derive(Debug, Clone, Default)]
struct SourceLogTrack {
    number: u8,
    crc32: Option<u32>,
    crc32_test_run: Option<u32>,
    ar_v1: Option<u32>,
    ar_v2: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default)]
struct SourceLogTocRow {
    number: u8,
    start_frames: u32,
    length_frames: u32,
    start_sector: u32,
    end_sector: u32,
}

#[derive(Debug, Clone, Default)]
struct SourceXldLog {
    tool_version: String,
    artist_album: Option<String>,
    drive: Option<String>,
    gap_status: Option<String>,
    read_offset: Option<i32>,
    max_retry: Option<u32>,
    toc: Vec<SourceLogTocRow>,
    tracks: Vec<SourceLogTrack>,
    disc_listed_in_ar: bool,
    signed: bool,
    no_errors: bool,
}

/// 解析 XLD 文本 log 中验收用到的字段。
fn parse_source_xld_log(text: &str) -> SourceXldLog {
    let mut log = SourceXldLog::default();
    let mut current: Option<usize> = None;
    let mut expect_artist_album = false;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("X Lossless Decoder version ") {
            log.tool_version = rest.trim().to_string();
            continue;
        }
        if let Some(_rest) = line.strip_prefix("XLD extraction logfile from ") {
            expect_artist_album = true;
            continue;
        }
        if expect_artist_album {
            log.artist_album = Some(line.to_string());
            expect_artist_album = false;
            continue;
        }
        if let Some(rest) = line.strip_prefix("Track ") {
            if let Ok(number) = rest.trim().parse::<u8>() {
                log.tracks.push(SourceLogTrack {
                    number,
                    ..SourceLogTrack::default()
                });
                current = Some(log.tracks.len() - 1);
                continue;
            }
        }
        if line.contains('|') {
            let parts: Vec<&str> = line.split('|').collect();
            if parts.len() == 5 {
                if let Ok(number) = parts[0].trim().parse::<u8>() {
                    if let (Some(start), Some(length)) = (parse_msf(parts[1]), parse_msf(parts[2]))
                    {
                        if let (Ok(start_sector), Ok(end_sector)) = (
                            parts[3].trim().parse::<u32>(),
                            parts[4].trim().parse::<u32>(),
                        ) {
                            log.toc.push(SourceLogTocRow {
                                number,
                                start_frames: start,
                                length_frames: length,
                                start_sector,
                                end_sector,
                            });
                        }
                    }
                    continue;
                }
            }
        }
        if line == "Disc not found in AccurateRip DB." {
            log.disc_listed_in_ar = false;
            continue;
        }
        if line == "No errors occurred" {
            log.no_errors = true;
            continue;
        }
        if line.starts_with("-----BEGIN XLD SIGNATURE-----") {
            log.signed = true;
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Used drive" => log.drive = Some(value.to_string()),
            "Read offset correction" => log.read_offset = value.parse::<i32>().ok(),
            "Max retry count" => log.max_retry = value.parse::<u32>().ok(),
            "Gap status" => log.gap_status = Some(value.to_string()),
            _ => {}
        }
        let Some(index) = current else { continue };
        let Some(track) = log.tracks.get_mut(index) else {
            continue;
        };
        match key {
            "CRC32 hash (test run)" => track.crc32_test_run = parse_hex_u32(value),
            "CRC32 hash" => track.crc32 = parse_hex_u32(value),
            "AccurateRip v1 signature" => track.ar_v1 = parse_hex_u32(value),
            "AccurateRip v2 signature" => track.ar_v2 = parse_hex_u32(value),
            _ => {}
        }
    }
    log
}

// ----------------------------------------------------------------------
// 测试 1：解码 → PCM / TOC / disc IDs / AR CRC 与 XLD log 对账
// ----------------------------------------------------------------------

#[test]
#[ignore = "真实夹具：需要 BLUSHIFT_CD_ACCEPTANCE_DIR/SRC + 官方 flac/metaflac"]
fn acceptance_decode_pcm_ids_and_ar_crcs() {
    let Some(env) = AcceptanceEnv::load("acceptance_decode_pcm_ids_and_ar_crcs") else {
        return;
    };
    eprintln!("[info] 工具版本：{}", env.flac_version());

    let (track1, track2) = decode_source_tracks(&env, "decode-ids");

    // ---- 源 FLAC STREAMINFO 与解码长度交叉验证（真实工具，不信文件扩展名） ----
    assert_eq!(
        env.streaminfo(&env.source(SRC_FLAC_TRACK1), "--show-total-samples"),
        EXP_TRACK1_SAMPLES.to_string()
    );
    assert_eq!(
        env.streaminfo(&env.source(SRC_FLAC_TRACK2), "--show-total-samples"),
        EXP_TRACK2_SAMPLES.to_string()
    );
    for flag in ["--show-sample-rate", "--show-channels", "--show-bps"] {
        assert_eq!(
            env.streaminfo(&env.source(SRC_FLAC_TRACK1), flag),
            match flag {
                "--show-sample-rate" => "44100",
                "--show-channels" => "2",
                _ => "16",
            },
            "源 FLAC {flag} 应为 CD 音频参数"
        );
    }

    // ---- TOC → disc IDs（与 CUE REM DISCID / R44 已知值一致）----
    let toc = acceptance_toc();
    assert_eq!(toc.len(), 2);
    assert_eq!(toc.audio_track_count(), 2);
    assert_eq!(toc.leadout_lba(), EXP_LEADOUT);
    assert_eq!(
        toc.track(1).map(|track| track.start_lba),
        Some(EXP_TRACK1_START)
    );
    assert_eq!(
        toc.track(2).map(|track| track.start_lba),
        Some(EXP_TRACK2_START)
    );
    assert_eq!(toc.pregap_frames(1), EXP_TRACK2_PREGAP);
    assert_eq!(toc.htoa_candidate(), None, "本盘无 HTOA");
    let ids = accurate_rip_ids(&toc).expect("AR ids");
    assert_eq!(ids.id1, EXP_AR_ID1);
    assert_eq!(ids.id2, EXP_AR_ID2);
    assert_eq!(ids.cddb, EXP_CDDB_ID);
    assert_eq!(
        cddb_id(&toc).unwrap(),
        EXP_CDDB_ID,
        "CUE REM DISCID 口径一致"
    );
    assert_eq!(mb_discid(&toc).unwrap(), EXP_MB_DISCID);
    let mb_offsets = mb_toc_offsets(&toc).unwrap();
    assert_eq!(mb_offsets.track_offset(1), Some(150));
    assert_eq!(mb_offsets.track_offset(2), Some(13_309));
    assert_eq!(mb_offsets.leadout_offset(), 30_068);
    assert_eq!(mb_toc_string(&mb_offsets), "1+2+30068+150+13309");

    // ---- XLD log 对账：读偏移 / TOC 表 / 每轨 signature ----
    let log = parse_source_xld_log(&env.source_text(SRC_LOG));
    assert_eq!(log.tool_version, "20250302 (157.2)", "真实 log 是 XLD");
    assert_eq!(
        log.artist_album.as_deref(),
        Some("久保田利伸 / 1, 2, Play / Left & Right [期間生産限定盤]")
    );
    assert_eq!(log.read_offset, Some(EXP_READ_OFFSET));
    assert_eq!(log.max_retry, Some(20));
    assert_eq!(
        log.gap_status.as_deref(),
        Some("Analyzed, Appended (except HTOA)")
    );
    assert!(!log.disc_listed_in_ar, "XLD log 声明 AR 数据库未收录");
    assert!(log.signed, "XLD log 应带签名段");
    assert!(log.no_errors, "XLD log 声明 No errors occurred");
    assert!(log.drive.as_deref().unwrap_or("").contains("PIONEER BD-RW"));
    assert_eq!(log.toc.len(), 2);
    assert_eq!(log.toc[0].start_sector, EXP_TRACK1_START);
    assert_eq!(log.toc[0].length_frames, 13_159);
    assert_eq!(log.toc[0].end_sector, 13_158);
    assert_eq!(format_msf(log.toc[0].length_frames), "02:55:34");
    assert_eq!(log.toc[1].start_sector, EXP_TRACK2_START);
    assert_eq!(log.toc[1].length_frames, 16_759);
    assert_eq!(log.toc[1].end_sector, EXP_LEADOUT - 1);
    assert_eq!(format_msf(log.toc[1].length_frames), "03:43:34");
    assert_eq!(log.tracks.len(), 2);
    assert_eq!(log.tracks[0].crc32, Some(EXP_TRACK1_CRC32));
    assert_eq!(log.tracks[0].ar_v1, Some(EXP_TRACK1_AR_V1));
    assert_eq!(log.tracks[0].ar_v2, Some(EXP_TRACK1_AR_V2));
    assert_eq!(log.tracks[1].crc32, Some(EXP_TRACK2_CRC32));
    assert_eq!(log.tracks[1].ar_v1, Some(EXP_TRACK2_AR_V1));
    assert_eq!(log.tracks[1].ar_v2, Some(EXP_TRACK2_AR_V2));

    // ---- AR v1/v2 CRC：首轨跳前 5 扇区、末轨跳后 5 扇区 → 4/4 对账 ----
    let crc1 = ar_crc_v1_v2(&track1, true, false).expect("Track 01 AR CRC");
    let crc2 = ar_crc_v1_v2(&track2, false, true).expect("Track 02 AR CRC");
    assert_eq!(crc1.v1, log.tracks[0].ar_v1.unwrap());
    assert_eq!(crc1.v2, log.tracks[0].ar_v2.unwrap());
    assert_eq!(crc2.v1, log.tracks[1].ar_v1.unwrap());
    assert_eq!(crc2.v2, log.tracks[1].ar_v2.unwrap());
    eprintln!(
        "[info] AR CRC 4/4 命中 XLD log：T1 v1={:08X} v2={:08X}；T2 v1={:08X} v2={:08X}",
        crc1.v1, crc1.v2, crc2.v1, crc2.v2
    );

    // ---- EAC 风格 CRC32 2/2 对账 ----
    assert_eq!(eac_crc32(&track1), EXP_TRACK1_CRC32);
    assert_eq!(eac_crc32(&track2), EXP_TRACK2_CRC32);
    eprintln!(
        "[info] EAC CRC32 2/2 命中：T1={:08X} T2={:08X}",
        eac_crc32(&track1),
        eac_crc32(&track2)
    );

    // ---- 整盘镜像（编码器整轨请求的输入）：按轨切片应复现同一组 CRC ----
    let image = merge_image(&track1, &track2);
    let slice1_end = 13_159 * BYTES_PER_SECTOR;
    let slice1 = &image[..slice1_end];
    let slice2 = &image[slice1_end..];
    assert_eq!(slice1, track1.as_slice());
    assert_eq!(slice2, track2.as_slice());
    let image_crc1 = ar_crc_v1_v2(slice1, true, false).unwrap();
    let image_crc2 = ar_crc_v1_v2(slice2, false, true).unwrap();
    assert_eq!(
        (image_crc1.v1, image_crc1.v2),
        (EXP_TRACK1_AR_V1, EXP_TRACK1_AR_V2)
    );
    assert_eq!(
        (image_crc2.v1, image_crc2.v2),
        (EXP_TRACK2_AR_V1, EXP_TRACK2_AR_V2)
    );
    let image_sha = log::sha256_hex(&image);
    assert_eq!(image_sha, EXP_IMAGE_SHA256, "整盘镜像 SHA-256");
    eprintln!(
        "[info] 整盘镜像：{} 字节 = {} 扇区；SHA256={}",
        image.len(),
        image.len() / BYTES_PER_SECTOR,
        image_sha
    );
    eprintln!(
        "[info] AR 首/末轨跳过语义：首轨前 {} 字节 / 末轨后 {} 字节",
        AR_SKIP_BYTES, AR_SKIP_BYTES
    );

    // ---- 目标端到端镜像数：整轨 FLAC 帧数 = TOC 音频区 ----
    assert_eq!(
        cue::flac_image_total_frames(&toc, HtoaStatus::NotCandidate),
        Some(EXP_LEADOUT),
        "音频区帧数 = 两分轨拼接长度"
    );
}

// ----------------------------------------------------------------------
// 测试 2：整轨 FLAC（CUESHEET 双写 + PICTURE + --verify）真实 block 断言
// ----------------------------------------------------------------------

#[test]
#[ignore = "真实夹具：需要 BLUSHIFT_CD_ACCEPTANCE_DIR/SRC + 官方 flac/metaflac"]
fn acceptance_whole_image_flac_blocks_and_tags() {
    let Some(env) = AcceptanceEnv::load("acceptance_whole_image_flac_blocks_and_tags") else {
        return;
    };
    let (track1, track2) = decode_source_tracks(&env, "whole-image-decode");
    let image = merge_image(&track1, &track2);
    let toc = acceptance_toc();
    let htoa = HtoaStatus::NotCandidate;
    let out_dir = env.fresh_dir("whole-image");

    // ---- 生产 CUE 生成 + 确定性回归锚点 ----
    let image_file_name = IMAGE_FILE_NAME.to_string();
    let cue_text = cue::render_cue(
        &toc,
        &cue_common_options(CueLayout::SingleImage {
            file_name: image_file_name.clone(),
        }),
    )
    .expect("渲染整轨 CUE");
    assert_eq!(
        cue_text,
        expected_image_cue(),
        "整轨 CUE 文本与回归锚点不一致"
    );
    assert!(!cue_text.starts_with('\u{feff}'), "CUE 不应有 BOM");
    assert!(!cue_text.contains("\r\n"), "CUE 应为 LF 换行");
    let cue_path = out_dir.join(format!("{CUE_STEM}.cue"));
    write_text_file(&cue_path, &cue_text);

    // ---- 生产编码器：flac -5 --verify --silent + --cuesheet + CUESHEET 标签 + PICTURE ----
    let picture = PictureSpec::from_file(env.source(SRC_COVER)).expect("识别真实 Cover.jpg 魔数");
    assert_eq!(picture.mime, "image/jpeg", "封面魔数应为 JPEG");
    let config = FlacEncoderConfig::new(&env.flac)
        .with_compression_level(5)
        .with_verify(true)
        .with_silent(true)
        .with_verify_output(true);
    let encoder = XiphFlacEncoder::new(config);
    let output_path = out_dir.join(&image_file_name);
    let cancel = || false;
    let mut progress_calls = 0usize;
    let request = WholeImageEncodeRequest::new(
        &image,
        &toc,
        htoa,
        &cue_text,
        output_path.clone(),
        album_tags().to_tags(),
        &cancel,
    )
    .with_picture(picture);
    let outcome = encoder
        .encode_whole_image(&request, &mut |progress| {
            progress_calls += 1;
            eprintln!(
                "[info] 编码进度：{}（{}/{}）",
                progress.label, progress.completed, progress.total
            );
        })
        .expect("整轨 FLAC 编码必须成功");
    assert_eq!(progress_calls, 1);
    assert_eq!(outcome.files.len(), 1);
    let file = &outcome.files[0];
    assert_eq!(file.output_path, output_path);
    assert_eq!(file.input_bytes, image.len());
    assert!(!file.is_htoa);
    assert_eq!(file.track_number, None);
    let flac_bytes = std::fs::metadata(&output_path)
        .expect("整轨 FLAC 产物")
        .len();
    assert!(flac_bytes > 40_000_000, "整轨 FLAC 大小异常：{flac_bytes}");
    eprintln!(
        "[info] 整轨 FLAC 产物：{}（{} 字节，输入 PCM {} 字节，耗时 {} ms）",
        output_path.display(),
        flac_bytes,
        image.len(),
        outcome.elapsed_ms
    );

    // ---- 官方 flac -t（独立于编码器内部 --verify 的第二道校验） ----
    env.assert_flac_test(&output_path, "整轨 FLAC");

    // ---- metaflac --list：Type 0/4/5/6 block 断言 ----
    let list = env.metaflac_list(
        &output_path,
        "STREAMINFO,CUESHEET,PICTURE,VORBIS_COMMENT",
        "整轨 FLAC block",
    );
    assert_clean_utf8(&list, "metaflac --list");
    for needle in [
        "type: 0 (STREAMINFO)",
        "type: 4 (VORBIS_COMMENT)",
        "type: 5 (CUESHEET)",
        "type: 6 (PICTURE)",
    ] {
        assert!(list.contains(needle), "缺少 block：{needle}\n{list}");
    }
    // STREAMINFO：CD 音频参数 + 整盘采样数（= 29918 扇区 × 588）。
    for needle in [
        "sample_rate: 44100 Hz",
        "channels: 2",
        "bits-per-sample: 16",
        &format!("total samples: {EXP_IMAGE_SAMPLES}"),
    ] {
        assert!(list.contains(needle), "STREAMINFO 缺 {needle}");
    }
    // CUESHEET（Type 5）：CD lead-in 88200、3 个 track（含 LEAD-OUT 170）、
    // Track 02 INDEX 00 在 13009 扇区（7649292 samples）、INDEX 01 相对 88200。
    for needle in [
        "lead-in: 88200",
        "is CD: true",
        "number of tracks: 3",
        "offset: 7649292",
        "number of index points: 2",
        "offset: 88200",
        &format!("offset: {EXP_IMAGE_SAMPLES}"),
        "number: 170 (LEAD-OUT)",
    ] {
        assert!(list.contains(needle), "CUESHEET 缺 {needle}\n{list}");
    }
    // PICTURE（Type 6）：front cover / JPEG / 真实封面字节数。
    for needle in [
        "type: 3 (Cover (front))",
        "MIME type: image/jpeg",
        &format!("data length: {EXP_COVER_BYTES}"),
    ] {
        assert!(list.contains(needle), "PICTURE 缺 {needle}");
    }
    // VORBIS_COMMENT：完整 CUE 文本在 CUESHEET 标签里（双写的「元数据」一半）。
    // 生成 CUE 的第一行是 REM COMMENT（版本号），所以 comment[0] 以它开头。
    let cue_head = format!(
        "comment[0]: CUESHEET=REM COMMENT \"Blushift {}\"",
        env!("CARGO_PKG_VERSION")
    );
    for needle in [
        cue_head.as_str(),
        "REM DISCID 11018E02",
        "REM MUSICBRAINZ_DISCID bfkgp.21RQcbDQU4i0hkyp2DJ4I-",
        "PERFORMER \"久保田利伸\"",
        "TITLE \"1, 2, Play / Left & Right [期間生産限定盤]\"",
        "comment[1]: ALBUM=1, 2, Play / Left & Right [期間生産限定盤]",
        "comment[2]: ALBUMARTIST=久保田利伸",
        "comment[3]: DATE=2025",
        "comment[4]: DISCID=11018E02",
        "comment[5]: MUSICBRAINZ_DISCID=bfkgp.21RQcbDQU4i0hkyp2DJ4I-",
        "comments: 6",
    ] {
        assert!(list.contains(needle), "VORBIS_COMMENT 缺 {needle}");
    }

    // ---- 标签逐项取回：完整 CUE 文本 == 生成文本；日文无乱码 ----
    let tag_cuesheet = env.show_tag(&output_path, "CUESHEET");
    assert_eq!(
        tag_cuesheet.trim_end_matches('\n'),
        cue_text.trim_end_matches('\n'),
        "Vorbis Comment 的 CUESHEET 应与完整外部 CUE 文本逐字一致"
    );
    for (name, expected) in [
        ("ALBUM", ALBUM_TITLE),
        ("ALBUMARTIST", ALBUM_ARTIST),
        ("DATE", ALBUM_DATE),
        ("DISCID", "11018E02"),
        ("MUSICBRAINZ_DISCID", EXP_MB_DISCID),
    ] {
        let value = env.show_tag(&output_path, name);
        assert_eq!(value, expected, "整轨 FLAC 标签 {name} 乱码/不一致");
        assert_clean_utf8(&value, name);
    }
    assert!(!tag_cuesheet.contains('\u{fffd}'));

    // 直接查 FLAC 文件字节：CUESHEET 标签值必须与完整 CUE 文本逐字一致（LF 原样
    // 存储）。这绕开 metaflac stdout 的 Windows 文本模式转行，证明双写没有丢内容。
    let product_bytes = std::fs::read(&output_path).expect("读取整轨 FLAC");
    let expected_tag_bytes = format!("CUESHEET={cue_text}").into_bytes();
    assert!(
        contains_subslice(&product_bytes, &expected_tag_bytes),
        "Vorbis Comment 的 CUESHEET 标签未按原始 CUE 文本（LF）逐字存储"
    );
    assert!(!cue_text.contains("\r\n"), "生成 CUE 应为 LF 换行");
    eprintln!("[info] FLAC 文件字节内 CUESHEET= 标签与完整 CUE 文本逐字一致（LF 原样）");

    // ---- STREAMINFO MD5 == 源 PCM 独立算出的 MD5（--verify 的持久化证据） ----
    let md5 = env.streaminfo(&output_path, "--show-md5sum");
    assert_eq!(md5, EXP_IMAGE_MD5, "STREAMINFO MD5 != 源 PCM MD5");

    // ---- 回解逐字节比对（编码器 --verify + flac -t 的最终证据） ----
    let roundtrip = env.decode_raw(
        &output_path,
        &out_dir.join("roundtrip.raw"),
        "整轨 FLAC 回解",
    );
    assert_eq!(roundtrip.len(), image.len(), "回解 PCM 长度");
    assert_eq!(
        log::sha256_hex(&roundtrip),
        log::sha256_hex(&image),
        "整轨 FLAC 回解 PCM 与源 PCM 不逐字节一致"
    );
    assert_eq!(roundtrip, image, "整轨 FLAC 回解 PCM 与源 PCM 不逐字节一致");
    let _ = std::fs::remove_file(out_dir.join("roundtrip.raw"));
    eprintln!("[info] 整轨 FLAC 回解 PCM 与源 PCM 逐字节一致（MD5/SHA-256 命中）");
}

// ----------------------------------------------------------------------
// 测试 3：分轨 FLAC ×2（PICTURE + 标签）真实 block 断言
// ----------------------------------------------------------------------

#[test]
#[ignore = "真实夹具：需要 BLUSHIFT_CD_ACCEPTANCE_DIR/SRC + 官方 flac/metaflac"]
fn acceptance_split_tracks_flac_tags_and_pictures() {
    let Some(env) = AcceptanceEnv::load("acceptance_split_tracks_flac_tags_and_pictures") else {
        return;
    };
    let (track1, track2) = decode_source_tracks(&env, "split-decode");
    let toc = acceptance_toc();
    let album = album_tags();
    let out_dir = env.fresh_dir("split-tracks");

    // ---- 分轨 CUE（生产生成器；gap 追加到上一轨文件尾，与 XLD 抓轨一致） ----
    let file_names = vec![
        track_file_name(1, TRACK1_TITLE),
        track_file_name(2, TRACK2_TITLE),
    ];
    assert_eq!(file_names[0], "01 - 1, 2, Play.flac");
    assert_eq!(file_names[1], "02 - Left & Right.flac");
    let split_cue = cue::render_cue(
        &toc,
        &cue_common_options(CueLayout::SplitTracks {
            file_names: file_names.clone(),
        }),
    )
    .expect("渲染分轨 CUE");
    assert_eq!(
        split_cue,
        expected_split_cue(),
        "分轨 CUE 文本与回归锚点不一致"
    );
    write_text_file(&out_dir.join(format!("{CUE_STEM}.cue")), &split_cue);

    // ---- 生产编码器分轨（PICTURE + 逐轨标签） ----
    let picture = PictureSpec::from_file(env.source(SRC_COVER)).expect("识别真实 Cover.jpg 魔数");
    let encoder = XiphFlacEncoder::new(
        FlacEncoderConfig::new(&env.flac)
            .with_verify(true)
            .with_silent(true)
            .with_verify_output(true),
    );
    let cancel = || false;
    let sources = vec![
        TrackEncodeSource::audio(&out_dir, 1, TRACK1_TITLE, &track1, track_tags(&album, 1)),
        TrackEncodeSource::audio(&out_dir, 2, TRACK2_TITLE, &track2, track_tags(&album, 2)),
    ];
    let request = SplitTracksEncodeRequest::new(sources, &cancel).with_picture(picture);
    let mut progress = Vec::new();
    let outcome = encoder
        .encode_tracks(&request, &mut |snapshot| {
            progress.push(snapshot.label.clone())
        })
        .expect("分轨 FLAC 编码必须成功");
    assert_eq!(outcome.files.len(), 2);
    assert_eq!(progress.len(), 2);
    eprintln!(
        "[info] 分轨 FLAC 产物：{:?}（耗时 {} ms）",
        outcome
            .files
            .iter()
            .map(|file| (file.label.clone(), file.input_bytes))
            .collect::<Vec<_>>(),
        outcome.elapsed_ms
    );

    let expected = [
        (
            1u8,
            &track1,
            EXP_TRACK1_SAMPLES,
            TRACK1_TITLE,
            TRACK1_ISRC,
            "01",
        ),
        (
            2u8,
            &track2,
            EXP_TRACK2_SAMPLES,
            TRACK2_TITLE,
            TRACK2_ISRC,
            "02",
        ),
    ];
    for (position, (number, pcm, samples, title, isrc, track_number_text)) in
        expected.iter().enumerate()
    {
        let file = &outcome.files[position];
        assert_eq!(file.track_number, Some(*number));
        assert_eq!(file.label, file_names[position]);
        assert_eq!(file.output_path, out_dir.join(&file_names[position]));
        assert_eq!(file.input_bytes, pcm.len());
        assert!(!file.is_htoa);
        let label = format!("分轨 Track {number}");

        // 官方 flac -t + metaflac block/标签断言。
        env.assert_flac_test(&file.output_path, &label);
        let list = env.metaflac_list(
            &file.output_path,
            "STREAMINFO,CUESHEET,PICTURE,VORBIS_COMMENT",
            &label,
        );
        assert_clean_utf8(&list, &label);
        for needle in [
            "type: 0 (STREAMINFO)",
            "type: 4 (VORBIS_COMMENT)",
            "type: 6 (PICTURE)",
            "type: 3 (Cover (front))",
            "MIME type: image/jpeg",
            &format!("total samples: {samples}"),
            &format!("data length: {EXP_COVER_BYTES}"),
            "comments: 10",
        ] {
            assert!(list.contains(needle), "{label} block 缺 {needle}");
        }
        assert!(
            !list.contains("type: 5 (CUESHEET)"),
            "{label} 不应有 CUESHEET block（分轨不写 --cuesheet）"
        );

        // 标签逐项取回（日文标签必须无乱码）。
        for (name, value) in [
            ("TITLE", *title),
            ("ARTIST", ALBUM_ARTIST),
            ("ALBUM", ALBUM_TITLE),
            ("ALBUMARTIST", ALBUM_ARTIST),
            ("TRACKNUMBER", *track_number_text),
            ("TRACKTOTAL", "02"),
            ("DATE", ALBUM_DATE),
            ("DISCID", "11018E02"),
            ("MUSICBRAINZ_DISCID", EXP_MB_DISCID),
            ("ISRC", *isrc),
        ] {
            let tag = env.show_tag(&file.output_path, name);
            assert_eq!(tag, value, "{label} 标签 {name} 不一致/乱码");
            assert_clean_utf8(&tag, name);
        }

        // 回解 PCM 与源分轨 PCM 逐字节一致。
        let roundtrip = env.decode_raw(
            &file.output_path,
            &out_dir.join(format!("roundtrip-{number:02}.raw")),
            &label,
        );
        assert_eq!(
            roundtrip,
            pcm.as_slice(),
            "{label} 回解 PCM 与源 PCM 不逐字节一致"
        );
        let _ = std::fs::remove_file(out_dir.join(format!("roundtrip-{number:02}.raw")));
        eprintln!(
            "[info] {label}：{} → {} 字节 FLAC；回解一致；TITLE={title}",
            pcm.len(),
            std::fs::metadata(&file.output_path).unwrap().len()
        );
    }
    // 分轨 CUE 的 INDEX 00（gap 追加语义）必须指向 Track 01 文件内的 02:53:34。
    assert!(split_cue.contains("    INDEX 00 02:53:34"));
    assert!(split_cue.contains("FILE \"01 - 1, 2, Play.flac\" WAVE"));
    assert!(split_cue.contains("FILE \"02 - Left & Right.flac\" WAVE"));
    assert_eq!(toc.pregap_frames(1), EXP_TRACK2_PREGAP);
}

// ----------------------------------------------------------------------
// 测试 4：CUE / EAC 风格 log 产物与源数据对账
// ----------------------------------------------------------------------

#[test]
#[ignore = "真实夹具：需要 BLUSHIFT_CD_ACCEPTANCE_DIR/SRC + 官方 flac/metaflac"]
fn acceptance_cue_and_log_products() {
    let Some(env) = AcceptanceEnv::load("acceptance_cue_and_log_products") else {
        return;
    };
    let (track1, track2) = decode_source_tracks(&env, "products-decode");
    let toc = acceptance_toc();
    let out_dir = env.fresh_dir("products");

    // ---- 源 CUE 解析 + 与生成 CUE 关键字段对账 ----
    let source_cue_text = env.source_text(SRC_CUE);
    assert!(
        !source_cue_text.starts_with('\u{feff}'),
        "源 CUE 不应有 BOM"
    );
    let source_cue = parse_source_cue(&source_cue_text);
    assert_eq!(source_cue.album_title.as_deref(), Some(ALBUM_TITLE));
    assert_eq!(source_cue.album_performer.as_deref(), Some(ALBUM_ARTIST));
    assert_eq!(source_cue.genre.as_deref(), Some(GENRE));
    assert_eq!(source_cue.date.as_deref(), Some(ALBUM_DATE));
    assert_eq!(source_cue.discid, Some(EXP_CDDB_ID));
    assert_eq!(source_cue.files, vec![SRC_FLAC_TRACK1, SRC_FLAC_TRACK2]);
    assert_eq!(source_cue.tracks.len(), 2);
    assert_eq!(source_cue.tracks[0].title.as_deref(), Some(TRACK1_TITLE));
    assert_eq!(
        source_cue.tracks[0].performer.as_deref(),
        Some(ALBUM_ARTIST)
    );
    assert_eq!(source_cue.tracks[0].isrc.as_deref(), Some(TRACK1_ISRC));
    assert_eq!(source_cue.tracks[0].index01, Some(0));
    assert_eq!(source_cue.tracks[0].index00, None);
    assert_eq!(source_cue.tracks[1].title.as_deref(), Some(TRACK2_TITLE));
    assert_eq!(source_cue.tracks[1].isrc.as_deref(), Some(TRACK2_ISRC));
    assert_eq!(source_cue.tracks[1].index01, Some(0));
    assert_eq!(
        source_cue.tracks[1].index00, None,
        "XLD 分轨 CUE 不写 INDEX 00（gap 信息只在 TOC/文件长度里）"
    );

    // ---- 生成整轨/分轨 CUE（生产实现）并落盘 ----
    let image_cue = cue::render_cue(
        &toc,
        &cue_common_options(CueLayout::SingleImage {
            file_name: IMAGE_FILE_NAME.to_string(),
        }),
    )
    .expect("整轨 CUE");
    let file_names = vec![
        track_file_name(1, TRACK1_TITLE),
        track_file_name(2, TRACK2_TITLE),
    ];
    let split_cue = cue::render_cue(
        &toc,
        &cue_common_options(CueLayout::SplitTracks {
            file_names: file_names.clone(),
        }),
    )
    .expect("分轨 CUE");
    assert_eq!(image_cue, expected_image_cue());
    assert_eq!(split_cue, expected_split_cue());
    let image_cue_path = out_dir.join(format!("{CUE_STEM}.image.cue"));
    let split_cue_path = out_dir.join(format!("{CUE_STEM}.split.cue"));
    write_text_file(&image_cue_path, &image_cue);
    write_text_file(&split_cue_path, &split_cue);

    // 关键字段：与源 CUE 一致；INDEX 偏移与 XLD log TOC 对账。
    let parsed_image = parse_source_cue(&image_cue);
    let parsed_split = parse_source_cue(&split_cue);
    for overall in [&parsed_image, &parsed_split] {
        assert_eq!(
            overall.album_title.as_deref(),
            source_cue.album_title.as_deref()
        );
        assert_eq!(
            overall.album_performer.as_deref(),
            source_cue.album_performer.as_deref()
        );
        assert_eq!(overall.discid, source_cue.discid, "DISCID 必须一致");
        assert_eq!(overall.tracks.len(), source_cue.tracks.len());
        for (generated, source) in overall.tracks.iter().zip(source_cue.tracks.iter()) {
            assert_eq!(generated.number, source.number);
            assert_eq!(generated.title, source.title);
            assert_eq!(generated.performer, source.performer);
            assert_eq!(generated.isrc, source.isrc);
        }
    }
    // 整轨 CUE 的 INDEX 01 是相对镜像起点的绝对偏移 → 等于 XLD log TOC 的
    // `Start sector`（0 / 13159，即 00:00:00 / 02:55:34）。
    let log = parse_source_xld_log(&env.source_text(SRC_LOG));
    assert_eq!(log.toc.len(), 2);
    assert_eq!(
        parsed_image.tracks[0].index01,
        Some(log.toc[0].start_sector)
    );
    assert_eq!(
        parsed_image.tracks[1].index01,
        Some(log.toc[1].start_sector)
    );
    assert_eq!(
        parsed_image.tracks[1].index01.map(format_msf).as_deref(),
        Some("02:55:34")
    );
    // 分轨 CUE 的 INDEX 00 = 上一轨文件内的 gap 追加偏移（13159 - 150 = 13009）。
    assert_eq!(
        parsed_split.tracks[1].index00,
        Some(EXP_TRACK2_START - EXP_TRACK2_PREGAP)
    );
    assert_eq!(
        parsed_split.tracks[1].index00.map(format_msf).as_deref(),
        Some("02:53:34")
    );
    // 已知模型缺口（R44 已记录）：CueMetadata 不覆盖 GENRE/DATE/REPLAYGAIN 等 REM。
    assert!(source_cue_text.contains("REM GENRE"));
    assert!(source_cue_text.contains("REM REPLAYGAIN_ALBUM_GAIN"));
    assert!(!image_cue.contains("REM GENRE"));
    assert!(!image_cue.contains("REPLAYGAIN"));
    eprintln!("[info] CUE 对账：关键字段一致；INDEX 00(gap)/INDEX 01(绝对) 与 XLD log TOC 一致");

    // ---- EAC 风格 log（生产 `log::RipLog` 渲染）+ JSON sidecar ----
    let crc1 = ar_crc_v1_v2(&track1, true, false).unwrap();
    let crc2 = ar_crc_v2_or_v1(&track2);
    let ids = accurate_rip_ids(&toc).unwrap();
    let outputs = vec![
        output_entry(OutputKind::Cue, &image_cue_path),
        output_entry(OutputKind::Cue, &split_cue_path),
        output_entry(OutputKind::Cover, &env.source(SRC_COVER)),
    ];
    let mut tracks = Vec::new();
    for (index, (number, pcm, eac, ar)) in [
        (1u8, &track1, EXP_TRACK1_CRC32, crc1),
        (2u8, &track2, EXP_TRACK2_CRC32, crc2),
    ]
    .into_iter()
    .enumerate()
    {
        tracks.push(TrackLog {
            number,
            filename: Some(file_names[index].clone()),
            title: Some(
                if number == 1 {
                    TRACK1_TITLE
                } else {
                    TRACK2_TITLE
                }
                .to_string(),
            ),
            start_lba: toc.audio_tracks().nth(index).unwrap().start_lba,
            length_frames: toc.audio_track_length_frames(index).unwrap(),
            pregap_frames: toc.pregap_frames(index),
            peak_level_percent: None,
            // R103：验收夹具没有真实 -Z 多读观测 → 不伪造 test&copy/quality。
            pre_emphasis: false,
            track_quality_percent: None,
            test_crc: None,
            eac_crc: Some(eac_crc32(pcm)),
            ar_v1: Some(ar.v1),
            ar_v2: Some(ar.v2),
            ar: ArVerdict::DatabaseMissing,
            sha256: None,
            copy_ok: true,
            errors: 0,
            repeat_read: None,
        });
        assert_eq!(tracks[index].eac_crc, Some(eac));
    }
    let log_record = RipLog {
        schema_version: log::LOG_SCHEMA_VERSION,
        generated_at: LOG_GENERATED_AT.to_string(),
        tool: ToolInfo {
            name: "Blushift".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
        album_performer: Some(ALBUM_ARTIST.to_string()),
        album_title: Some(ALBUM_TITLE.to_string()),
        metadata_source: None,
        lyrics: None,
        identifiers: DiscIdentifiers {
            cddb_id: Some(EXP_CDDB_ID),
            mb_discid: Some(EXP_MB_DISCID.to_string()),
            ar_id1: Some(ids.id1),
            ar_id2: Some(ids.id2),
            audio_tracks: Some(2),
        },
        drive: DriveLogInfo {
            vendor: "PIONEER".to_string(),
            product: "BD-RW   BDR-X13U".to_string(),
            firmware: Some("1.03".to_string()),
            read_offset: EXP_READ_OFFSET,
            offset_source: OffsetSource::AccurateRipTable,
            offset_submissions: Some(EXP_DRIVE_SUBMISSIONS),
            // R93：验收夹具使用开发期偏移表，来源标注为内置快照（已验证）。
            offset_table_source: Some(crate::cd::offsets::OffsetTableOrigin::Bundled),
            offset_table_records: Some(crate::cd::offsets::BUNDLED_SNAPSHOT_RECORDS),
            offset_table_date: None,
            offset_verified: true,
            // R94：验收夹具未使用校准记录。
            offset_calibration: None,
        },
        read_mode: ReadModeLog {
            mode: ReadModeLog::mode_for_paranoia_level(3).to_string(),
            paranoia_level: 3,
            max_retries: 20,
            repeat_rips: 2,
            read_speed: None,
            attempts: 1,
            retry_rounds: 0,
            c2_pointers: false,
            // 当前 cyanrip 后端不查询/不利用 accurate stream，也不做 EAC cache
            // defeat；验收夹具不得保留未验证的 Yes。
            accurate_stream: false,
            cache_defeat: false,
            overread_leadin_leadout: true,
            fill_missing_with_silence: true,
        },
        gap_policy: GapPolicy::AppendedToPrevious.label().to_string(),
        htoa: HtoaLog {
            present: false,
            frames: 0,
            kept_separate: false,
            file_name: None,
            unverified: false,
            unverified_reason: None,
        },
        toc: RipLog::toc_table_from(&toc),
        tracks,
        ctdb: None,
        ctdb_repair: None,
        outputs,
        notes: vec!["镜像验收（R57）：PCM 来自真实 XLD 抓轨 FLAC 解码，未访问光驱".to_string()],
    };
    let log_text = log_record.render_text();
    assert!(log::verify_log_checksum(&log_text), "log 自校验必须通过");
    let log_json = log_record.render_json().expect("JSON sidecar");
    let parsed_log = RipLog::parse_json(&log_json).expect("JSON sidecar 可解析");
    assert_eq!(parsed_log, log_record, "JSON sidecar 回环不一致");
    let log_path = out_dir.join(format!("{CUE_STEM}.log"));
    let json_path = out_dir.join(format!("{CUE_STEM}.log.json"));
    write_text_file(&log_path, &log_text);
    write_text_file(&json_path, &log_json);

    // ---- log 内容逐段断言（TOC / offset / AR / CRC / 自校验） ----
    assert_clean_utf8(&log_text, "EAC 风格 log");
    let field_line = |label: &str, value: &str| format!("{label:<27}: {value}");
    let track_line = |label: &str, value: &str| format!("     {label:<24}: {value}");
    let expected_lines = vec![
        "Blushift secure CD ripper log".to_string(),
        field_line("Album performer", ALBUM_ARTIST),
        field_line("Album title", ALBUM_TITLE),
        field_line("CDDB ID", "11018E02"),
        field_line("MusicBrainz DiscID", EXP_MB_DISCID),
        field_line("AccurateRip disc ID 1", "0000A845"),
        field_line("AccurateRip disc ID 2", "0001C569"),
        field_line("Audio tracks", "2"),
        field_line("Used drive", "PIONEER BD-RW   BDR-X13U"),
        field_line("Firmware", "1.03"),
        field_line("Read offset correction", "+667 (191 submissions)"),
        field_line("Gap handling", "Appended to previous track (EAC-style)"),
        field_line("HTOA", "Not present"),
        "TOC of the extracted CD".to_string(),
        "     Track | Type  |   Start  |  Length  | Start sector | End sector".to_string(),
        "pregap: 0:02.00 (150 frames, Audio)".to_string(),
        "2:55.34".to_string(),
        "3:43.34".to_string(),
        "13159".to_string(),
        "29917".to_string(),
        "Track 01".to_string(),
        "Track 02".to_string(),
        track_line("Copy CRC", "21006F82"),
        track_line("Copy CRC", "F492D4C6"),
        track_line("AccurateRip v1 CRC", "1DAFC6AB"),
        track_line("AccurateRip v2 CRC", "B423E3E4"),
        track_line("AccurateRip v1 CRC", "948FC145"),
        track_line("AccurateRip v2 CRC", "0B1A6BC6"),
        track_line(
            "AccurateRip",
            "Cannot be verified as accurate (database entry not found)",
        ),
        "Output files".to_string(),
        "No errors occurred".to_string(),
        "End of status report".to_string(),
        log::LOG_CHECKSUM_PREFIX.to_string(),
    ];
    for needle in &expected_lines {
        assert!(log_text.contains(needle), "log 缺少：{needle}\n{log_text}");
    }
    // log TOC 表数值与源 XLD log TOC 对账（start/length/end sector）。
    let toc_rows = RipLog::toc_table_from(&toc);
    for (row, source_row) in toc_rows.iter().zip(log.toc.iter()) {
        assert_eq!(row.number, source_row.number);
        assert_eq!(row.start_lba, source_row.start_sector);
        assert_eq!(row.length_frames, source_row.length_frames);
        assert_eq!(
            row.start_lba + row.length_frames - 1,
            source_row.end_sector,
            "log TOC end sector 与 XLD log 不一致"
        );
    }
    // 源 XLD log 的读偏移 / gap 策略与生成 log 的语义一致性（措辞不同，见报告）。
    assert_eq!(log.read_offset, Some(EXP_READ_OFFSET));
    eprintln!(
        "[info] CUE/log 产物：{}（{} B，自校验通过）、{}（{} B）",
        log_path.display(),
        log_text.len(),
        json_path.display(),
        log_json.len()
    );
    eprintln!(
        "[info] log TOC 对账行：{:?}",
        toc_rows
            .iter()
            .map(|row| (row.number, row.start_lba, row.length_frames))
            .collect::<Vec<_>>()
    );
}

fn output_entry(kind: OutputKind, path: &Path) -> OutputFileLog {
    OutputFileLog {
        kind,
        path: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string()),
        sha256: log::sha256_file(path).ok(),
        size_bytes: std::fs::metadata(path).ok().map(|meta| meta.len()),
    }
}

/// Track 02 的 AR v1/v2（末轨跳后 5 扇区）；小工具函数避免测试主体里重复布尔参数。
fn ar_crc_v2_or_v1(track2: &[u8]) -> crate::cd::crc::ArChecksums {
    ar_crc_v1_v2(track2, false, true).expect("Track 02 AR CRC")
}

// ----------------------------------------------------------------------
// 测试 5（可选、live 网络）：AR 在线查询预期「未收录」
// ----------------------------------------------------------------------

#[test]
#[ignore = "live 网络（可选）：需要 BLUSHIFT_CD_ACCEPTANCE_* + BLUSHIFT_ONLINE_TEST=1"]
fn acceptance_live_accuraterip_expected_404() {
    if std::env::var(ENV_ONLINE).as_deref() != Ok("1") {
        eprintln!("[skip] acceptance_live_accuraterip_expected_404: 未设置 {ENV_ONLINE}=1");
        return;
    }
    let Some(_env) = AcceptanceEnv::load("acceptance_live_accuraterip_expected_404") else {
        return;
    };
    let toc = acceptance_toc();
    let ids = accurate_rip_ids(&toc).expect("AR ids");
    let client = crate::cd::online::OnlineClient::new();
    let lookup = client.ar().lookup(&ids);
    eprintln!("[info] AR lookup({}) => {lookup}", ids.db_path());
    assert!(
        lookup.is_not_listed(),
        "本盘应未被 AccurateRip 收录（2025-11 新碟；XLD log 同样未收录）：{lookup}"
    );
    eprintln!("[info] AR 线上 404 预期命中（未入库，与 XLD log 一致）");
}
