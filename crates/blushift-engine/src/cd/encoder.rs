//! FLAC 编码器（R53）：Xiph 官方 `flac.exe` 外部进程 + stdin 原始 PCM。
//!
//! ## 定位
//!
//! 抓轨后端交出单次读盘的原始 PCM（16-bit stereo 44.1 kHz LE）后，**零重读**派生：
//! 整轨 FLAC + 分轨 FLAC（可同时）、真实 HTOA 独立文件。本模块只负责**编码**：
//!
//! - 用 `flac.exe` 的 **stdin 管道** 喂 `--force-raw-format` PCM，配合
//!   `--input-size=<exact bytes>` 让 flac 编码前即知精确总采样数（一次性写
//!   `STREAMINFO`/`SEEKTABLE`/校验 `CUESHEET` 边界），**不写临时 WAV**；
//! - 整轨：`--cuesheet=<净化内部CUE>`（Type 5 `CUESHEET` block，精确 seek）+
//!   `--tag-from-file=CUESHEET=<完整CUE>`（Vorbis Comment 双写，保留中文
//!   TITLE/PERFORMER/REM）+ `--picture=3|mime|||<cover>` + `--verify`；
//! - 分轨：2–4 个并发 worker（`std::thread::scope`，默认 2），每轨独立
//!   `--picture`/Vorbis tags；真实 HTOA 单独 `00 - HTOA.flac`
//!   （`TRACKNUMBER=00`，无 `MUSICBRAINZ_TRACKID`，**不进 AccurateRip 轨列表**）；
//! - `--verify`（边编边解码复验 MD5）+ 可选 `flac -t --totally-silent` 产物复检；
//! - 取消：`is_cancelled` 每写 256 KiB PCM 至少检查一次，命中即 kill 子进程，
//!   清理本任务创建的所有产物/临时 CUE（staging 目录由编排层最终兜底删除）；
//! - 错误分类稳定（[`EncodeErrorKind::code`]），退出码/ stderr 诊断可展示。
//!
//! ## 为什么必须写 `--no-utf8-convert`
//!
//! Windows 中文系统（CP936）下，`flac.exe` 默认会把 `--tag` / `--tag-from-file`
//! 读入的文本从系统代码页转成 UTF-8；如果外部 `.cue`/标签本身已经是 UTF-8
//!（R44 夹具含 `久保田利伸` 等），二次转码会全部乱码。因此**恒定**传
//! `--no-utf8-convert`。
//!
//! 更进一步：命令行参数在 Windows 上会经 MSVC CRT 从 UTF-16 转成 **ANSI（CP936）**，
//! 直接传 `--tag=TITLE=中文` 可能被系统代码页破坏。本模块对**非 ASCII 标签值**
//! 自动改走 `--tag-from-file=NAME=<UTF-8 临时文件>`（与 `CUESHEET` 标签同一机制），
//! 只有纯 ASCII 标签才用 `--tag=NAME=VALUE`；两条路径都受 fake runner 单测覆盖。
//!
//! ## 净化内部 CUE / 双写
//!
//! RFC 9639 §8.7 的二进制 `CUESHEET` block 只保存 CATALOG/lead-out/ISRC/
//! `FLAGS PRE`/INDEX 采样偏移，不保存 TITLE/PERFORMER/REM，且 `flac.exe
//! --cuesheet` **拒绝**含 `PREGAP`/`POSTGAP`/非音频轨的 CUE。因此：
//! - 内部 CUE 由 [`crate::cd::cue::render_flac_cuesheet`] 按构造生成（只有
//!   FILE/TRACK AUDIO/INDEX），编码器再经
//!   [`crate::cd::cue::validate_flac_cuesheet`] 校验 INDEX 偏移落在镜像内；
//! - 完整 CUE（含中文元数据）由调用方传入文本，编码器写临时 UTF-8 文件作为
//!   `--tag-from-file=CUESHEET=...`。
//!
//! ## 进程与测试边界
//!
//! - 进程抽象 [`FlacCommandRunner`]：生产实现 [`StdProcessRunner`]（`CreateProcess`
//!   直接调用，不经 shell；`--silent` + 经 `job_guard::spawn_in_current_job` 统一
//!   设置 `CREATE_NO_WINDOW` 并零竞态加入抓轨 Job）；
//! - **单元测试只用 [`tests::FakeRunner`]** 断言参数/PCM 切片/中文 UTF-8/并发/
//!   取消/清理/退出码分类，**绝不运行真实 flac.exe、不访问光驱、不联网**；
//! - 真实二进制测试留给命令层/真机验收（`BLUSHIFT_FLAC_EXE` 门禁，见报告）。
//!
//! ## 已知限制
//!
//! - 取消的响应延迟上限 = 单次 PCM 写块（256 KiB）或 flac 自身 `--verify` 解码
//!   阶段（该阶段不再读 stdin，只能等进程退出）；对 80 分钟整轨仍在秒级内；
//! - `flac.exe` CLI 为 GPL-2.0-or-later（`libFLAC` 库本体是 BSD-3-Clause），
//!   许可义务见 `docs/DEPENDENCIES.md` 与咨询报告 §E，本模块仅以独立进程调用。

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::cd::cue::{self, HtoaStatus};
use crate::cd::toc::{BYTES_PER_SECTOR, Toc};

/// 默认压缩级别（`-5`：速度/体积平衡，咨询报告 §B.3）。
pub const DEFAULT_COMPRESSION_LEVEL: u8 = 5;
/// `flac.exe` 支持的压缩级别上限（`-0..-8`）。
pub const MAX_COMPRESSION_LEVEL: u8 = 8;
/// 分轨并发下限（咨询报告要求 2–4 并发）。
pub const MIN_PARALLEL_JOBS: usize = 2;
/// 分轨并发上限。
pub const MAX_PARALLEL_JOBS: usize = 4;
/// 默认并发数（2：机械盘/低核心数下 IO 与 CPU 平衡）。
pub const DEFAULT_PARALLEL_JOBS: usize = 2;
/// HTOA 独立文件的固定文件名（与 [`crate::cd::cue::HTOA_FILE_NAME`] 一致）。
pub const HTOA_FILE_NAME: &str = crate::cd::cue::HTOA_FILE_NAME;
/// HTOA 独立文件的 `TRACKNUMBER`（`00`，不是 TOC 轨道；不进 AccurateRip）。
pub const HTOA_TRACK_NUMBER: &str = "00";
/// HTOA 独立文件的 `TITLE` 默认值。
pub const HTOA_TITLE: &str = "Hidden Track One Audio (HTOA)";
/// `--picture` 的类型：3 = front cover（ID3 APIC / FLAC PICTURE 定义）。
pub const PICTURE_TYPE_FRONT_COVER: u8 = 3;
/// 输出 PCM 格式：2 声道。
pub const PCM_CHANNELS: u16 = 2;
/// 输出 PCM 格式：16 bit。
pub const PCM_BITS_PER_SAMPLE: u16 = 16;
/// 输出 PCM 格式：44.1 kHz。
pub const PCM_SAMPLE_RATE: u32 = 44100;
/// 一个 stereo 16-bit sample-pair 的字节数（2352 字节 CD 帧 = 588 对）。
pub const BYTES_PER_PCM_FRAME: usize = 4;
/// 写 stdin 的块大小：取消响应粒度（也是 fake runner 断言/真实写循环单位）。
pub const PCM_WRITE_CHUNK_BYTES: usize = 256 * 1024;
/// 单个标签临时文件 / stderr 尾部保留上限。
const STDERR_TAIL_LIMIT: usize = 64 * 1024;
/// 错误消息里 stderr 末尾保留行数（最接近真实失败点）。
const STDERR_TAIL_LINES: usize = 4;
/// 错误消息里单行截断上限。
const MESSAGE_LINE_LIMIT: usize = 400;
/// 产物文件名里标题部分的最大字符数（避免 Windows MAX_PATH 溢出）。
const MAX_TITLE_STEM_CHARS: usize = 80;

// ─── 标签 ───────────────────────────────────────────────────────────────────

/// 一个 Vorbis Comment 标签（`NAME=VALUE`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Tag {
    /// 标签名（大写 ASCII 字母/数字/下划线；如 `ALBUM`、`MUSICBRAINZ_TRACKID`）。
    pub name: String,
    /// 标签值（任意 UTF-8；空值在编码时被忽略）。
    pub value: String,
}

impl Tag {
    /// 构造标签（不在构造时校验；[`validate_tags`] 在编码前统一校验）。
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }

    /// 标签值是否为空/全空白（空值不写入 FLAC）。
    pub fn is_blank(&self) -> bool {
        self.value.trim().is_empty()
    }

    /// 规范化后的 `NAME=VALUE`（用于 ASCII 标签的 `--tag=` 参数）。
    pub fn as_pair(&self) -> String {
        format!("{}={}", self.name, self.value.trim())
    }
}

/// 专辑级标签（整轨 / 分轨每轨共用）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumTags {
    /// `ALBUM`。
    pub album: Option<String>,
    /// `ALBUMARTIST`。
    pub album_artist: Option<String>,
    /// `DATE`（建议 `YYYY` 或 `YYYY-MM-DD`）。
    pub date: Option<String>,
    /// `GENRE`（空值不写）。
    pub genre: Option<String>,
    /// `DISCID`（CDDB/FreeDB 8 位大写十六进制）。
    pub cddb_id: Option<String>,
    /// `MUSICBRAINZ_DISCID`。
    pub musicbrainz_disc_id: Option<String>,
    /// `MUSICBRAINZ_ALBUMID`。
    pub musicbrainz_album_id: Option<String>,
}

impl AlbumTags {
    /// 转为标签列表（顺序稳定：ALBUM / ALBUMARTIST / DATE / GENRE / DISCID /
    /// MUSICBRAINZ_DISCID / MUSICBRAINZ_ALBUMID；空值跳过）。
    pub fn to_tags(&self) -> Vec<Tag> {
        let mut tags = Vec::new();
        let mut push = |name: &str, value: &Option<String>| {
            if let Some(value) = value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                tags.push(Tag::new(name, value));
            }
        };
        push("ALBUM", &self.album);
        push("ALBUMARTIST", &self.album_artist);
        push("DATE", &self.date);
        push("GENRE", &self.genre);
        push("DISCID", &self.cddb_id);
        push("MUSICBRAINZ_DISCID", &self.musicbrainz_disc_id);
        push("MUSICBRAINZ_ALBUMID", &self.musicbrainz_album_id);
        tags
    }
}

/// 单轨标签（分轨 FLAC 每轨一份；HTOA 用 [`htoa_tags`] 生成）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackTags {
    /// 专辑级公共标签。
    pub album: AlbumTags,
    /// `TITLE`。
    pub title: Option<String>,
    /// `ARTIST`（逐轨艺术家覆盖；缺省时由调用方决定是否回退专辑艺术家）。
    pub artist: Option<String>,
    /// `TRACKNUMBER`（1..=99；HTOA 固定写 `00`，见 [`htoa_tags`]）。
    pub number: Option<u8>,
    /// `TRACKTOTAL`。
    pub total: Option<u8>,
    /// `ISRC`。
    pub isrc: Option<String>,
    /// `MUSICBRAINZ_TRACKID`（HTOA 不写）。
    pub musicbrainz_track_id: Option<String>,
}

impl TrackTags {
    /// 音频轨标签（顺序：TITLE / ARTIST / 专辑级标签（ALBUM / ALBUMARTIST / DATE /
    /// DISCID / MUSICBRAINZ_DISCID / MUSICBRAINZ_ALBUMID）/ TRACKNUMBER / TRACKTOTAL /
    /// ISRC / MUSICBRAINZ_TRACKID；空值跳过）。
    pub fn to_tags(&self) -> Vec<Tag> {
        let mut tags = Vec::new();
        if let Some(title) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            tags.push(Tag::new("TITLE", title));
        }
        if let Some(artist) = self
            .artist
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            tags.push(Tag::new("ARTIST", artist));
        }
        tags.extend(self.album.to_tags());
        if let Some(number) = self.number {
            tags.push(Tag::new("TRACKNUMBER", format!("{number:02}")));
        }
        if let Some(total) = self.total {
            tags.push(Tag::new("TRACKTOTAL", format!("{total:02}")));
        }
        // 专辑级标签已含 DATE 等；ISRC 与 MB track id 追加在末尾。
        if let Some(isrc) = self
            .isrc
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            tags.push(Tag::new("ISRC", isrc));
        }
        if let Some(track_id) = self
            .musicbrainz_track_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            tags.push(Tag::new("MUSICBRAINZ_TRACKID", track_id));
        }
        tags
    }
}

/// 真实 HTOA 独立文件的标签（`TRACKNUMBER=00`、固定 TITLE、**无**
/// `MUSICBRAINZ_TRACKID`、无 ISRC；不进入 AccurateRip 轨列表）。
pub fn htoa_tags(album: &AlbumTags) -> Vec<Tag> {
    let mut tags = vec![
        Tag::new("TITLE", HTOA_TITLE),
        Tag::new("TRACKNUMBER", HTOA_TRACK_NUMBER),
    ];
    tags.extend(album.to_tags());
    // TRACKTOTAL 不含 HTOA（HTOA 不是 TOC 轨道），由调用方按需补。
    tags
}

// ─── 歌词标签（R107）─────────────────────────────────────────────────────────

/// 纯文本歌词的 Vorbis Comment 字段名（FLAC 通用约定）。
pub const LYRICS_TAG: &str = "LYRICS";
/// 兼容标签：部分播放器/工具识别 `UNSYNCEDLYRICS`（默认不写，设置可选）。
pub const UNSYNCED_LYRICS_TAG: &str = "UNSYNCEDLYRICS";
/// 同步歌词（LRC）的 Vorbis Comment 字段名（默认只写 `.lrc` sidecar，设置可选）。
pub const SYNCED_LYRICS_TAG: &str = "SYNCEDLYRICS";

/// 构造分轨 FLAC 的歌词标签（R107）。
///
/// - `plain`：纯文本（写 `LYRICS`；`unsynced_compat=true` 时额外写
///   `UNSYNCEDLYRICS`）；
/// - `synced`：同步歌词（仅 `embed_synced_tag=true` 时写 `SYNCEDLYRICS`；
///   默认通过 `.lrc` sidecar 保存，避免 FLAC 体积/兼容面扩大）；
/// - 空/全空白值忽略（不伪造空标签）；换行/中文值由 [`tag_arguments`] 自动
///   改走 UTF-8 临时文件（Windows ANSI argv 安全）。
///
/// **版权**：标签值来自用户显式选择的歌词，仅写用户自己的产物；调用方负责
/// 设置开启/模式与法律提示（见 `cd::online::lyrics_settings`）。
pub fn lyrics_tags(
    plain: Option<&str>,
    unsynced_compat: bool,
    synced: Option<&str>,
    embed_synced_tag: bool,
) -> Vec<Tag> {
    let mut tags = Vec::new();
    let plain = plain.map(str::trim).filter(|value| !value.is_empty());
    if let Some(plain) = plain {
        tags.push(Tag::new(LYRICS_TAG, plain));
        if unsynced_compat {
            tags.push(Tag::new(UNSYNCED_LYRICS_TAG, plain));
        }
    }
    if embed_synced_tag {
        if let Some(synced) = synced.map(str::trim).filter(|value| !value.is_empty()) {
            tags.push(Tag::new(SYNCED_LYRICS_TAG, synced));
        }
    }
    tags
}

/// 校验标签名/值（编码前统一调用）。
///
/// - 名称：非空大写 ASCII 字母/数字/下划线（Vorbis Comment 字段名约束）；
/// - 值：不含 NUL；空/全空白值会被忽略（不算错误，便于可选字段）。
pub fn validate_tags(tags: &[Tag]) -> Result<(), EncodeError> {
    for tag in tags {
        if tag.is_blank() {
            continue;
        }
        if tag.name.is_empty()
            || !tag
                .name
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        {
            return Err(EncodeError::new(
                EncodeErrorKind::InvalidTags,
                format!(
                    "标签名 {:?} 非法（必须是非空大写 ASCII 字母/数字/下划线）",
                    tag.name
                ),
            ));
        }
        if tag.value.contains('\0') {
            return Err(EncodeError::new(
                EncodeErrorKind::InvalidTags,
                format!("标签 {} 的值含 NUL 字节", tag.name),
            ));
        }
    }
    Ok(())
}

// ─── 封面 ───────────────────────────────────────────────────────────────────

/// `flac.exe --picture` 入参（`TYPE|MIME|||FILE`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureSpec {
    /// 封面图片路径（JPEG/PNG）。
    pub path: PathBuf,
    /// MIME（由**文件魔数**判定，不硬编码；见 [`detect_image_mime`]）。
    pub mime: &'static str,
}

impl PictureSpec {
    /// 从文件读取魔数判定 MIME 并构造（不复制图片，只读前 16 字节）。
    pub fn from_file(path: impl Into<PathBuf>) -> Result<Self, EncodeError> {
        let path = path.into();
        let mut file = fs::File::open(&path).map_err(|error| {
            EncodeError::new(
                EncodeErrorKind::InvalidPicture,
                format!("打开封面文件失败（{}）：{error}", path.display()),
            )
        })?;
        let mut header = [0u8; 16];
        let read = file.read(&mut header).map_err(|error| {
            EncodeError::new(
                EncodeErrorKind::InvalidPicture,
                format!("读取封面文件失败（{}）：{error}", path.display()),
            )
        })?;
        let mime = detect_image_mime(&header[..read]).ok_or_else(|| {
            EncodeError::new(
                EncodeErrorKind::InvalidPicture,
                format!(
                    "无法识别封面图片格式（{}）：只支持 JPEG/PNG 魔数，拒绝按扩展名猜测",
                    path.display()
                ),
            )
        })?;
        Ok(Self { path, mime })
    }

    /// `--picture=` 参数值：`3|image/jpeg|||<path>`（类型 3 = front cover）。
    pub fn picture_argument(&self) -> String {
        format!(
            "{PICTURE_TYPE_FRONT_COVER}|{}|||{}",
            self.mime,
            self.path.display()
        )
    }
}

/// 按魔数识别图片 MIME（只支持 FLAC PICTURE 常用格式 JPEG/PNG；不按扩展名猜）。
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() >= PNG_SIGNATURE.len() && bytes[..PNG_SIGNATURE.len()] == PNG_SIGNATURE {
        return Some("image/png");
    }
    None
}

// ─── 文件命名 ───────────────────────────────────────────────────────────────

/// 分轨 FLAC 文件名：`NN - <标题>.flac`（轨道号两位补零；标题做 Windows
/// 非法字符清洗与长度截断；标题为空时退回 `NN.flac`）。
pub fn track_file_name(number: u8, title: &str) -> String {
    let stem = sanitize_file_stem(title);
    if stem.is_empty() {
        format!("{number:02}.flac")
    } else {
        format!("{number:02} - {stem}.flac")
    }
}

/// HTOA 独立文件名（固定 `00 - HTOA.flac`，与 CUE 的 `FILE` 行一致）。
pub fn htoa_file_name() -> &'static str {
    HTOA_FILE_NAME
}

/// 清洗标题为 Windows 安全文件名主干：
/// - `< > : " / \ | ? *` 与控制字符 → `_`；
/// - 去首尾空白/句点（Windows 不允许结尾句点/空格）；
/// - 连续空白折叠为单个空格；
/// - 最长 [`MAX_TITLE_STEM_CHARS`] 字符（按 char 截断，不破坏 UTF-8）。
pub fn sanitize_file_stem(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut pending_space = false;
    for ch in title.chars() {
        let mapped = match ch {
            // 空白（含制表/换行）先折叠为单个空格：标题里的换行不应变成下划线。
            ch if ch.is_whitespace() => {
                pending_space = !out.is_empty();
                continue;
            }
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            ch if ch.is_control() => '_',
            other => other,
        };
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(mapped);
    }
    let trimmed = out.trim_matches(|ch: char| ch.is_whitespace() || ch == '.');
    let mut stem: String = trimmed.chars().take(MAX_TITLE_STEM_CHARS).collect();
    stem = stem
        .trim_end_matches(|ch: char| ch.is_whitespace() || ch == '.')
        .to_string();
    // Windows 保留设备名（CON/PRN/AUX/NUL/COM1..9/LPT1..9）即使带扩展名也不能
    // 作为文件名（`CON.flac` 写盘会失败）：加前缀下划线。
    if is_windows_reserved_stem(&stem) {
        stem = format!("_{stem}");
    }
    stem
}

/// 是否为 Windows 保留文件名主干（大小写不敏感；含 `CONIN$`/`CONOUT$`）。
///
/// Win32 解析设备名时只看**首个 `.` 之前**的主干（并忽略尾随空格）：
/// `CON.0`、`NUL.txt`、`COM1.foo.bar` 都会被当成保留设备，只比较整个 stem
/// 会漏检。
fn is_windows_reserved_stem(stem: &str) -> bool {
    let upper = stem.trim().to_ascii_uppercase();
    let device = upper.split('.').next().unwrap_or("").trim_end();
    if matches!(device, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let bytes = device.as_bytes();
    bytes.len() == 4
        && (device.starts_with("COM") || device.starts_with("LPT"))
        && bytes[3].is_ascii_digit()
        && bytes[3] != b'0'
}

/// 两个输出路径是否会在文件系统上落到同一个文件。
///
/// Windows（NTFS）路径大小写不敏感：仅大小写不同的两个路径会被同一 worker
/// 池并发写同一文件，必须按「重复」拒绝（与 pipeline 的整轨/分轨撞名检查
/// `eq_ignore_ascii_case` 同口径）。
fn paths_conflict(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        let left = left.to_string_lossy();
        let right = right.to_string_lossy();
        left.as_ref().eq_ignore_ascii_case(right.as_ref())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

// ─── 配置与请求 ─────────────────────────────────────────────────────────────

/// 编码器配置（可注入的进程运行器见 [`XiphFlacEncoder::with_runner`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlacEncoderConfig {
    /// `flac.exe` 路径（依赖管理模块负责部署/校验；本模块不做网络下载）。
    pub executable: PathBuf,
    /// 压缩级别 `0..=8`（对应 flac `-0..-8`）。
    pub compression_level: u8,
    /// 是否传 `--verify`（边编边解码复验 MD5；默认开）。
    pub verify: bool,
    /// 是否传 `--silent`（不打印编码统计；错误仍走 stderr）。
    pub silent: bool,
    /// 分轨并发数（会被钳制到 [`MIN_PARALLEL_JOBS`]..=[`MAX_PARALLEL_JOBS`]）。
    pub parallel_jobs: usize,
    /// 编码成功后是否再跑 `flac -t --totally-silent <产物>` 复检（默认关；
    /// 抓轨流水线可按需开启，失败不保留产物）。
    pub verify_output: bool,
}

impl FlacEncoderConfig {
    /// 以 `flac.exe` 路径创建默认配置（`-5 --verify --silent`、2 并发）。
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            compression_level: DEFAULT_COMPRESSION_LEVEL,
            verify: true,
            silent: true,
            parallel_jobs: DEFAULT_PARALLEL_JOBS,
            verify_output: false,
        }
    }

    /// 设置压缩级别（不合法值在编码时返回 [`EncodeErrorKind::InvalidConfig`]）。
    pub fn with_compression_level(mut self, level: u8) -> Self {
        self.compression_level = level;
        self
    }

    /// 设置 `--verify`。
    pub fn with_verify(mut self, verify: bool) -> Self {
        self.verify = verify;
        self
    }

    /// 设置 `--silent`。
    pub fn with_silent(mut self, silent: bool) -> Self {
        self.silent = silent;
        self
    }

    /// 设置分轨并发数（越界会被钳制，不报错）。
    pub fn with_parallel_jobs(mut self, jobs: usize) -> Self {
        self.parallel_jobs = jobs;
        self
    }

    /// 设置产物复检（`flac -t`）。
    pub fn with_verify_output(mut self, verify_output: bool) -> Self {
        self.verify_output = verify_output;
        self
    }

    /// 实际生效的分轨并发数（钳制到 2..=4；轨道数更少时由调用方再取 min）。
    pub fn effective_parallel_jobs(&self) -> usize {
        self.parallel_jobs
            .clamp(MIN_PARALLEL_JOBS, MAX_PARALLEL_JOBS)
    }

    /// 校验配置（压缩级别范围）。
    pub fn validate(&self) -> Result<(), EncodeError> {
        if self.compression_level > MAX_COMPRESSION_LEVEL {
            return Err(EncodeError::new(
                EncodeErrorKind::InvalidConfig,
                format!(
                    "FLAC 压缩级别 {} 非法（只支持 0..={MAX_COMPRESSION_LEVEL}）",
                    self.compression_level
                ),
            ));
        }
        Ok(())
    }
}

/// 取消检查回调（必须 `Sync`：分轨并发时被多个 worker 共享）。
pub type CancelCheck<'a> = &'a (dyn Fn() -> bool + Sync);

/// 整轨 FLAC 编码请求。
#[derive(Clone)]
pub struct WholeImageEncodeRequest<'a> {
    /// 整轨原始 PCM（16-bit stereo 44.1 kHz LE；长度必须是 2352 的整数倍）。
    ///
    /// 真实 HTOA 时由调用方把 HTOA 区间 PCM 前缀拼到音频镜像之前
    /// （镜像起点 = Track 01 INDEX 00），编码器会用 TOC 校验帧数一致。
    pub pcm: &'a [u8],
    /// 已探测 TOC（用于生成/校验内部 CUE 与镜像帧数）。
    pub toc: &'a Toc,
    /// HTOA 判定结果（决定镜像起点；`Real` 时 pcm 必须含 HTOA 前缀）。
    pub htoa: HtoaStatus,
    /// 完整外部 CUE 文本（UTF-8 无 BOM；由 [`crate::cd::cue::render_cue`] 生成，
    /// 会作为 `--tag-from-file=CUESHEET=...` 写进 Vorbis Comment）。
    pub external_cue: &'a str,
    /// 完整 CUE 元数据：把 CATALOG / 逐轨 ISRC / `FLAGS PRE` 透传进内部
    /// Type 5 `CUESHEET`（RFC 9639 原生支持这些字段；TITLE/PERFORMER 不写入）。
    pub cuesheet_metadata: cue::CueMetadata,
    /// 输出 FLAC 路径（通常是 staging 目录下的 `<Album>.flac`）。
    pub output_path: PathBuf,
    /// 专辑级标签。
    pub tags: Vec<Tag>,
    /// 可选封面（`--picture`）。
    pub picture: Option<PictureSpec>,
    /// 取消检查。
    pub cancel: CancelCheck<'a>,
}

impl<'a> WholeImageEncodeRequest<'a> {
    /// 构造整轨请求（无封面）。
    pub fn new(
        pcm: &'a [u8],
        toc: &'a Toc,
        htoa: HtoaStatus,
        external_cue: &'a str,
        output_path: impl Into<PathBuf>,
        tags: Vec<Tag>,
        cancel: CancelCheck<'a>,
    ) -> Self {
        Self {
            pcm,
            toc,
            htoa,
            external_cue,
            cuesheet_metadata: cue::CueMetadata::default(),
            output_path: output_path.into(),
            tags,
            picture: None,
            cancel,
        }
    }

    /// 设置完整 CUE 元数据（CATALOG/ISRC/FLAGS PRE 透传到内部 CUESHEET）。
    pub fn with_cuesheet_metadata(mut self, metadata: cue::CueMetadata) -> Self {
        self.cuesheet_metadata = metadata;
        self
    }

    /// 附加封面。
    pub fn with_picture(mut self, picture: PictureSpec) -> Self {
        self.picture = Some(picture);
        self
    }
}

/// 分轨编码的一轨（音频轨或真实 HTOA）。
#[derive(Debug, Clone)]
pub struct TrackEncodeSource<'a> {
    /// 该轨原始 PCM（16-bit stereo 44.1 kHz LE；长度必须是 2352 的整数倍）。
    pub pcm: &'a [u8],
    /// 输出 FLAC 路径（由调用方在 staging 目录拼好；可用
    /// [`track_file_name`] / [`htoa_file_name`]）。
    pub output_path: PathBuf,
    /// 该轨标签（HTOA 用 [`htoa_tags`]）。
    pub tags: Vec<Tag>,
    /// TOC 轨道号（`None` = 真实 HTOA 独立文件）。
    pub number: Option<u8>,
    /// 进度展示名（通常 = 输出文件名）。
    pub label: String,
}

impl<'a> TrackEncodeSource<'a> {
    /// 音频轨源（输出文件名按 `NN - <title>.flac` 生成）。
    pub fn audio(
        output_dir: impl AsRef<Path>,
        number: u8,
        title: &str,
        pcm: &'a [u8],
        tags: Vec<Tag>,
    ) -> Self {
        let file_name = track_file_name(number, title);
        Self {
            pcm,
            output_path: output_dir.as_ref().join(&file_name),
            tags,
            number: Some(number),
            label: file_name,
        }
    }

    /// 真实 HTOA 独立文件源（固定 `00 - HTOA.flac`）。
    pub fn htoa(output_dir: impl AsRef<Path>, pcm: &'a [u8], tags: Vec<Tag>) -> Self {
        Self {
            pcm,
            output_path: output_dir.as_ref().join(HTOA_FILE_NAME),
            tags,
            number: None,
            label: HTOA_FILE_NAME.to_string(),
        }
    }

    /// 是否为 HTOA 独立文件。
    pub fn is_htoa(&self) -> bool {
        self.number.is_none()
    }
}

/// 分轨编码请求。
#[derive(Clone)]
pub struct SplitTracksEncodeRequest<'a> {
    /// 待编码的轨（顺序 = 进度/结果顺序；HTOA 轨道号 `None`）。
    pub tracks: Vec<TrackEncodeSource<'a>>,
    /// 每轨都嵌入的封面（可选）。
    pub picture: Option<PictureSpec>,
    /// 取消检查。
    pub cancel: CancelCheck<'a>,
}

impl<'a> SplitTracksEncodeRequest<'a> {
    /// 构造分轨请求（无封面）。
    pub fn new(tracks: Vec<TrackEncodeSource<'a>>, cancel: CancelCheck<'a>) -> Self {
        Self {
            tracks,
            picture: None,
            cancel,
        }
    }

    /// 每轨嵌入封面。
    pub fn with_picture(mut self, picture: PictureSpec) -> Self {
        self.picture = Some(picture);
        self
    }
}

// ─── 进度 / 结果 ────────────────────────────────────────────────────────────

/// 编码进度快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeProgress {
    /// 当前完成的文件展示名。
    pub label: String,
    /// 已完成文件数（1-based）。
    pub completed: usize,
    /// 总文件数。
    pub total: usize,
    /// 该文件输入的 PCM 字节数。
    pub input_bytes: usize,
}

/// 单个编码产物记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFile {
    /// 进度展示名（= 文件名）。
    pub label: String,
    /// 输出路径。
    pub output_path: PathBuf,
    /// 输入 PCM 字节数（= `--input-size`）。
    pub input_bytes: usize,
    /// 是否含真实 HTOA：整轨 = 镜像起点为 Track 01 INDEX 00（PCM 前缀是 HTOA）；
    /// 分轨 = 本文件是 `00 - HTOA.flac` 独立文件。
    pub is_htoa: bool,
    /// TOC 轨道号（HTOA 为 `None`）。
    pub track_number: Option<u8>,
}

/// 一次编码（整轨或分轨）的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncodeOutcome {
    /// 产物列表（分轨按请求顺序）。
    pub files: Vec<EncodedFile>,
    /// 总耗时（毫秒）。
    pub elapsed_ms: u64,
}

impl EncodeOutcome {
    /// 产物总数。
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// 是否没有任何产物（成功结果不应为空）。
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

// ─── 错误 ───────────────────────────────────────────────────────────────────

/// 编码错误分类（给 UI/日志的稳定分类）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeErrorKind {
    /// 压缩级别/并发等配置非法。
    InvalidConfig,
    /// `flac.exe` 不存在或无法启动。
    MissingExecutable,
    /// 子进程启动失败（权限/参数长度等）。
    SpawnFailed,
    /// PCM 不是 16-bit stereo 44.1 kHz 的整 CD 帧。
    InvalidPcm,
    /// PCM 帧数与 TOC/镜像期望不一致（HTOA 前缀或音频区有误）。
    PcmMismatch,
    /// 内部 CUE 非法（flac 会拒绝）。
    InvalidCuesheet,
    /// 标签名/值非法。
    InvalidTags,
    /// 封面文件无法识别。
    InvalidPicture,
    /// `--verify` 或 `flac -t` 复检失败。
    VerifyFailed,
    /// 目标磁盘空间不足。
    DiskFull,
    /// flac 退出码非 0（其它原因）。
    ProcessFailed,
    /// 用户取消（子进程已 kill、本任务产物已清理）。
    Cancelled,
    /// 文件/管道 IO 错误。
    Io,
}

impl EncodeErrorKind {
    /// 稳定错误码（`[CODE]` 前缀，给前端/日志）。
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidConfig => "CD_ENCODER_INVALID_CONFIG",
            Self::MissingExecutable => "CD_ENCODER_MISSING",
            Self::SpawnFailed => "CD_ENCODER_SPAWN_FAILED",
            Self::InvalidPcm => "CD_ENCODE_INVALID_PCM",
            Self::PcmMismatch => "CD_ENCODE_PCM_MISMATCH",
            Self::InvalidCuesheet => "CD_ENCODE_INVALID_CUESHEET",
            Self::InvalidTags => "CD_ENCODE_INVALID_TAGS",
            Self::InvalidPicture => "CD_ENCODE_INVALID_PICTURE",
            Self::VerifyFailed => "CD_ENCODE_VERIFY_FAILED",
            Self::DiskFull => "CD_ENCODE_DISK_FULL",
            Self::ProcessFailed => "CD_ENCODE_FAILED",
            Self::Cancelled => "CD_ENCODE_CANCELLED",
            Self::Io => "CD_ENCODE_IO_ERROR",
        }
    }
}

/// 编码错误（分类 + 可展示消息 + 可选退出码/stderr 尾部）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeError {
    /// 稳定分类。
    pub kind: EncodeErrorKind,
    /// 出错的产物展示名（整轨为文件名；分轨为具体轨）。
    pub label: Option<String>,
    /// 人类可读描述。
    pub message: String,
    /// flac 退出码（进程失败时）。
    pub exit_code: Option<i32>,
    /// stderr 尾部（截断，便于排障）。
    pub stderr_tail: Option<String>,
}

impl EncodeError {
    /// 构造错误。
    pub fn new(kind: EncodeErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            label: None,
            message: message.into(),
            exit_code: None,
            stderr_tail: None,
        }
    }

    /// 附加产物名。
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// 附加退出码与 stderr 尾部。
    pub fn with_process(mut self, exit_code: Option<i32>, stderr_tail: Option<String>) -> Self {
        self.exit_code = exit_code;
        self.stderr_tail = stderr_tail;
        self
    }

    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    /// 是否为用户取消。
    pub fn is_cancelled(&self) -> bool {
        self.kind == EncodeErrorKind::Cancelled
    }
}

impl fmt::Display for EncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "FLAC 编码失败 [{}]",
            EncodeErrorKind::code(self.kind)
        )?;
        if let Some(label) = &self.label {
            write!(formatter, "（{label}）")?;
        }
        write!(formatter, "：{}", self.message)?;
        if let Some(code) = self.exit_code {
            write!(formatter, "（flac 退出码 {code}）")?;
        }
        if let Some(tail) = &self.stderr_tail {
            if !tail.trim().is_empty() {
                write!(formatter, "；stderr：{}", tail.trim())?;
            }
        }
        Ok(())
    }
}

impl Error for EncodeError {}

impl From<cue::CueError> for EncodeError {
    fn from(error: cue::CueError) -> Self {
        let kind = match &error {
            cue::CueError::NoAudioTracks
            | cue::CueError::InvalidAudioRegion
            | cue::CueError::DataTrackInAudioRegion { .. }
            | cue::CueError::InvalidHtoa { .. } => EncodeErrorKind::InvalidCuesheet,
            cue::CueError::CuesheetUnsupported { .. }
            | cue::CueError::CuesheetMalformed { .. }
            | cue::CueError::CuesheetBadIndex { .. } => EncodeErrorKind::InvalidCuesheet,
            cue::CueError::Io { .. } => EncodeErrorKind::Io,
            _ => EncodeErrorKind::InvalidCuesheet,
        };
        EncodeError::new(kind, error.to_string())
    }
}

// ─── 进程抽象 ───────────────────────────────────────────────────────────────

/// 一次 `flac.exe` 调用的完整描述（纯数据；fake runner 直接断言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlacInvocation<'a> {
    /// `flac.exe` 路径。
    pub program: PathBuf,
    /// 参数列表（顺序稳定）。
    pub args: Vec<String>,
    /// 写入子进程 stdin 的原始 PCM（空 = 不写；`flac -t` 复检用空）。
    pub stdin: &'a [u8],
    /// 预期输出文件（清理与断言用；`flac -t/--totally-silent` 复检时 = 被检文件）。
    pub target_path: PathBuf,
    /// 进度展示名。
    pub label: String,
}

impl FlacInvocation<'_> {
    /// 查找 `--name=VALUE` 形式的参数值。
    pub fn arg_value(&self, name: &str) -> Option<&str> {
        let prefix = format!("--{name}=");
        self.args.iter().find_map(|arg| arg.strip_prefix(&prefix))
    }
}

/// 子进程运行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerOutput {
    /// 是否成功退出（退出码 0）。
    pub success: bool,
    /// 退出码（被信号终止时为 `None`；Windows 一般不出现）。
    pub exit_code: Option<i32>,
    /// stderr 尾部（已截断；`--silent` 下通常只有错误）。
    pub stderr: String,
}

/// 运行器错误（与「进程正常退出但退出码非 0」区分开）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    /// 无法启动子进程（含 `std::io::ErrorKind`，用于区分「exe 不存在」）。
    SpawnFailed {
        /// 原始错误描述。
        message: String,
        /// 原始错误分类。
        kind: ErrorKind,
    },
    /// 用户取消（运行器已 kill 子进程）。
    Cancelled,
    /// 写 stdin / 等待进程失败。
    Io {
        /// 出错阶段。
        operation: &'static str,
        /// 原始错误描述。
        message: String,
    },
}

/// `flac.exe` 进程运行器抽象：生产 = [`StdProcessRunner`]；
/// 单测 = fake runner（**不运行真实 flac**）。
pub trait FlacCommandRunner: Send + Sync {
    /// 运行一次 flac 调用（把 `invocation.stdin` 写完、等待退出、收集 stderr）。
    fn run(
        &self,
        invocation: &FlacInvocation<'_>,
        cancel: CancelCheck<'_>,
    ) -> Result<RunnerOutput, RunnerError>;
}

/// 生产运行器：`Command::new(flac.exe)` 直接 `CreateProcess`（不经 shell）。
#[derive(Debug, Default, Clone, Copy)]
pub struct StdProcessRunner;

impl FlacCommandRunner for StdProcessRunner {
    fn run(
        &self,
        invocation: &FlacInvocation<'_>,
        cancel: CancelCheck<'_>,
    ) -> Result<RunnerOutput, RunnerError> {
        if cancel() {
            return Err(RunnerError::Cancelled);
        }
        let mut command = Command::new(&invocation.program);
        command
            .args(&invocation.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // P2-7：统一走 job_guard 的零竞态 spawn（Windows `CREATE_NO_WINDOW |
        // CREATE_SUSPENDED` → assign Job → `NtResumeProcess`；Linux 独立进程组 +
        // PDEATHSIG）。无活动 Job 时安全降级，行为与普通 spawn 一致。
        let mut child =
            crate::cd::job_guard::spawn_in_current_job(&mut command).map_err(|error| {
                RunnerError::SpawnFailed {
                    kind: error.kind(),
                    message: format!(
                        "启动 flac 失败（{}）：{error}",
                        invocation.program.display()
                    ),
                }
            })?;

        // stderr 必须独立线程排空：否则 flac 的错误输出填满管道会与 stdin 写
        // 形成死锁（错误早退场景）。
        let stderr_pipe = child.stderr.take();
        let stderr_reader = stderr_pipe.map(spawn_stderr_reader);

        let mut stdin_pipe = child.stdin.take();
        if let Some(pipe) = stdin_pipe.as_mut() {
            match write_pcm(pipe, invocation.stdin, cancel) {
                Ok(()) => {}
                Err(WritePcmError::Cancelled) => {
                    kill_and_reap(&mut child);
                    let _ = stderr_reader.map(|reader| reader.join());
                    return Err(RunnerError::Cancelled);
                }
                Err(WritePcmError::BrokenPipe) => {
                    // 子进程提前退出（例如 CUE 非法）：停止写，交给 wait 取退出码。
                }
                Err(WritePcmError::Io(message)) => {
                    kill_and_reap(&mut child);
                    let _ = stderr_reader.map(|reader| reader.join());
                    return Err(RunnerError::Io {
                        operation: "写入 flac stdin",
                        message,
                    });
                }
            }
        }
        drop(stdin_pipe);

        // 编码/`--verify` 阶段不再写 stdin：轮询退出状态并继续响应取消
        // （80 分钟整轨的 verify 可能持续数十秒，不能让取消等到进程自然结束）。
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if cancel() {
                        kill_and_reap(&mut child);
                        let _ = stderr_reader.map(|reader| reader.join());
                        return Err(RunnerError::Cancelled);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => {
                    kill_and_reap(&mut child);
                    let _ = stderr_reader.map(|reader| reader.join());
                    return Err(RunnerError::Io {
                        operation: "等待 flac 退出",
                        message: error.to_string(),
                    });
                }
            }
        };
        let stderr = stderr_reader
            .map(|reader| reader.join().unwrap_or_default())
            .unwrap_or_default();
        Ok(RunnerOutput {
            success: status.success(),
            exit_code: status.code(),
            stderr,
        })
    }
}

/// 读 stderr 的线程：有界读取并转成 UTF-8（lossy），避免管道死锁。
fn spawn_stderr_reader(mut stderr: std::process::ChildStderr) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut collected: VecDeque<u8> = VecDeque::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => append_stderr_tail(&mut collected, &chunk[..read]),
                Err(_) => break,
            }
        }
        let bytes: Vec<u8> = collected.into_iter().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// 有界尾部缓冲：追加 `chunk`；超过 [`STDERR_TAIL_LIMIT`] 时丢弃**头部**。
///
/// 必须保留尾部而非头部：`silent: false` 或大量告警时，真正的 `ERROR:` 行在最后。
fn append_stderr_tail(collected: &mut VecDeque<u8>, chunk: &[u8]) {
    collected.extend(chunk.iter().copied());
    let overflow = collected.len().saturating_sub(STDERR_TAIL_LIMIT);
    if overflow > 0 {
        collected.drain(..overflow);
    }
}

/// 强杀并回收子进程（幂等：已退出的进程忽略错误）。
fn kill_and_reap(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WritePcmError {
    Cancelled,
    BrokenPipe,
    Io(String),
}

/// 分块写 PCM 到子进程 stdin：每块前检查取消（[`PCM_WRITE_CHUNK_BYTES`]）。
fn write_pcm(
    pipe: &mut impl Write,
    pcm: &[u8],
    cancel: CancelCheck<'_>,
) -> Result<(), WritePcmError> {
    for chunk in pcm.chunks(PCM_WRITE_CHUNK_BYTES) {
        if cancel() {
            return Err(WritePcmError::Cancelled);
        }
        match pipe.write_all(chunk) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::BrokenPipe => {
                return Err(WritePcmError::BrokenPipe);
            }
            Err(error) => return Err(WritePcmError::Io(error.to_string())),
        }
    }
    if cancel() {
        return Err(WritePcmError::Cancelled);
    }
    match pipe.flush() {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Err(WritePcmError::BrokenPipe),
        Err(error) => Err(WritePcmError::Io(error.to_string())),
    }
}

// ─── 临时文件 ───────────────────────────────────────────────────────────────

/// 本次编码创建的临时文件集合（内部 CUE / CUESHEET 标签 / 非 ASCII 标签文件）。
///
/// `Drop` 无条件删除：成功/失败/取消/panic 都不会在 staging 里留下临时 CUE。
#[derive(Debug, Default)]
struct TempFileSet {
    paths: Vec<PathBuf>,
}

impl TempFileSet {
    fn new() -> Self {
        Self::default()
    }

    /// 在 `output_path` 同目录写一个临时文件，返回其路径。
    ///
    /// 文件名带 pid + 单调序号，避免并发任务/重试互相覆盖；UTF-8 原样写入
    /// （无 BOM），保证 `--no-utf8-convert` 下中文正确。
    fn write_sibling(
        &mut self,
        output_path: &Path,
        tag: &str,
        contents: &[u8],
    ) -> Result<PathBuf, EncodeError> {
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        // 输出路径可能只是裸文件名（无父目录）：此时落到当前目录，而不是报
        // 「输出目录不存在」（`Path::new("a.flac").parent()` 是空路径）。
        let directory = output_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !directory.exists() {
            return Err(EncodeError::new(
                EncodeErrorKind::Io,
                format!("输出目录不存在：{}", directory.display()),
            ));
        }
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let path = directory.join(format!(
            ".blushift-{tag}-{}-{stamp}-{sequence}.tmp",
            std::process::id()
        ));
        fs::write(&path, contents).map_err(|error| {
            EncodeError::new(
                EncodeErrorKind::Io,
                format!("写入临时文件失败（{}）：{error}", path.display()),
            )
        })?;
        self.paths.push(path.clone());
        Ok(path)
    }
}

impl Drop for TempFileSet {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = fs::remove_file(path);
        }
    }
}

// ─── 编码器 ─────────────────────────────────────────────────────────────────

/// Xiph 官方 `flac.exe` 编码器（外部进程，可注入运行器做离线单测）。
///
/// 泛型参数 `R` 带默认值 [`StdProcessRunner`]：生产代码直接
/// `XiphFlacEncoder::new(config)`；单测 `XiphFlacEncoder::with_runner(config, fake)`。
pub struct XiphFlacEncoder<R: FlacCommandRunner = StdProcessRunner> {
    config: FlacEncoderConfig,
    runner: R,
}

impl XiphFlacEncoder<StdProcessRunner> {
    /// 生产编码器（真实 `flac.exe` 进程）。
    pub fn new(config: FlacEncoderConfig) -> Self {
        Self {
            config,
            runner: StdProcessRunner,
        }
    }
}

impl<R: FlacCommandRunner> XiphFlacEncoder<R> {
    /// 注入自定义运行器（单测/未来替换实现）。
    pub fn with_runner(config: FlacEncoderConfig, runner: R) -> Self {
        Self { config, runner }
    }

    /// 只读配置。
    pub fn config(&self) -> &FlacEncoderConfig {
        &self.config
    }

    /// 整轨编码实现（[`FlacEncoder::encode_whole_image`] 的泛型版本）。
    fn run_whole_image(
        &self,
        request: &WholeImageEncodeRequest<'_>,
        progress: &mut dyn FnMut(EncodeProgress),
    ) -> Result<EncodeOutcome, EncodeError> {
        self.config.validate()?;
        validate_tags(&request.tags)?;
        cancel_error_if(request.cancel)?;
        // 完整 CUE 是 `CUESHEET` Vorbis 标签的唯一来源；空文本说明编排层漏传，
        // 直接拒绝而不是写一个空标签（flac 会警告且元数据丢失）。
        if request.external_cue.trim().is_empty() {
            return Err(EncodeError::new(
                EncodeErrorKind::InvalidCuesheet,
                "整轨编码缺少完整外部 CUE 文本（CUESHEET 标签不能为空）",
            ));
        }

        // 1) 生成并校验净化内部 CUE（同时完成 TOC/HTOA/音频区合法性校验）。
        let file_name = request
            .output_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| {
                EncodeError::new(
                    EncodeErrorKind::InvalidConfig,
                    format!("整轨输出路径没有文件名：{}", request.output_path.display()),
                )
            })?;
        let cluesheet_options = cue::FlacCuesheetOptions::new(file_name.clone())
            .with_htoa(request.htoa)
            .with_metadata(request.cuesheet_metadata.clone());
        let internal_cue = cue::render_flac_cuesheet(request.toc, &cluesheet_options)?;
        let expected_frames = cue::flac_image_total_frames(request.toc, request.htoa)
            .ok_or_else(|| EncodeError::from(cue::CueError::InvalidAudioRegion))?;
        cue::validate_flac_cuesheet(&internal_cue, expected_frames)?;

        // 2) PCM 与镜像帧数必须严格一致（HTOA 前缀/音频区异常在这里快速失败）。
        validate_pcm_bytes(request.pcm, "整轨")?;
        let actual_frames = u32::try_from(request.pcm.len() / BYTES_PER_SECTOR as usize)
            .map_err(|_| {
                EncodeError::new(
                    EncodeErrorKind::InvalidPcm,
                    format!(
                        "整轨 PCM 帧数超出 u32 表示范围（{} 字节）",
                        request.pcm.len()
                    ),
                )
            })?;
        if actual_frames != expected_frames {
            return Err(EncodeError::new(
                EncodeErrorKind::PcmMismatch,
                format!(
                    "整轨 PCM 帧数 {actual_frames} 与 TOC 音频镜像帧数 {expected_frames} 不一致\
                     （HTOA 前缀缺失或音频区计算有误）"
                ),
            ));
        }

        // 3) 临时文件 + 参数构造（内部 CUE / 完整 CUE 标签 / 非 ASCII 标签）。
        let label = file_name;
        let mut temps = TempFileSet::new();
        let args = self.build_whole_image_args(request, &internal_cue, &mut temps)?;

        // 4) 运行（取消先检查一次，避免白起进程）。
        cancel_error_if(request.cancel)?;
        let started = Instant::now();
        let invocation = FlacInvocation {
            program: self.config.executable.clone(),
            args,
            stdin: request.pcm,
            target_path: request.output_path.clone(),
            label: label.clone(),
        };
        let output = match self.runner.run(&invocation, request.cancel) {
            Ok(output) => output,
            Err(error) => {
                // 取消/写 stdin 失败时 flac 可能已创建并写入部分产物：必须删除，
                // 否则 staging 里会残留损坏的 `.flac` 并被当成成功产物提交。
                remove_if_exists(&request.output_path);
                return Err(map_runner_error(error, &label));
            }
        };
        if !output.success {
            remove_if_exists(&request.output_path);
            return Err(classify_process_failure(&label, &output));
        }
        // 4.1) 产物存在性校验（真实 flac 成功必然产出文件；fake runner 也会创建）。
        if !request.output_path.is_file() {
            return Err(EncodeError::new(
                EncodeErrorKind::ProcessFailed,
                format!(
                    "flac 退出码 0 但产物不存在：{}",
                    request.output_path.display()
                ),
            )
            .with_label(&label)
            .with_process(output.exit_code, tail_option(&output.stderr)));
        }

        // 5) 可选产物复检（flac -t）。失败删除产物，避免把坏文件当成功。
        if self.config.verify_output {
            if let Err(error) = self.verify_product(&request.output_path, &label, request.cancel) {
                remove_if_exists(&request.output_path);
                return Err(error);
            }
        }

        let file = EncodedFile {
            label: label.clone(),
            output_path: request.output_path.clone(),
            input_bytes: request.pcm.len(),
            is_htoa: request.htoa.is_real(),
            track_number: None,
        };
        progress(EncodeProgress {
            label,
            completed: 1,
            total: 1,
            input_bytes: request.pcm.len(),
        });
        Ok(EncodeOutcome {
            files: vec![file],
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// 分轨编码实现（并发 worker + 取消 + 失败清理）。
    fn run_tracks(
        &self,
        request: &SplitTracksEncodeRequest<'_>,
        progress: &mut dyn FnMut(EncodeProgress),
    ) -> Result<EncodeOutcome, EncodeError> {
        self.config.validate()?;
        if request.tracks.is_empty() {
            return Err(EncodeError::new(
                EncodeErrorKind::InvalidConfig,
                "分轨编码请求为空（至少 1 轨）",
            ));
        }
        // 预校验：PCM/标签、轨道号唯一、HTOA 最多 1 个、输出路径唯一。
        // 输出路径重复会让两个 worker 并发写同一文件（互相覆盖/第二个 move 失败）。
        let mut seen_numbers = Vec::new();
        let mut htoa_count = 0usize;
        let mut seen_paths: Vec<&Path> = Vec::new();
        for track in &request.tracks {
            validate_pcm_bytes(track.pcm, &track.label)?;
            validate_tags(&track.tags)?;
            if track.number.is_none() {
                htoa_count += 1;
                if htoa_count > 1 {
                    return Err(EncodeError::new(
                        EncodeErrorKind::InvalidConfig,
                        "分轨请求最多只能有 1 个 HTOA 独立文件（`00 - HTOA.flac`）",
                    ));
                }
            }
            if let Some(number) = track.number {
                if number == 0 || number > 99 {
                    return Err(EncodeError::new(
                        EncodeErrorKind::InvalidConfig,
                        format!("{} 的轨道号 {number} 非法（必须是 1..=99）", track.label),
                    ));
                }
                if seen_numbers.contains(&number) {
                    return Err(EncodeError::new(
                        EncodeErrorKind::InvalidConfig,
                        format!("分轨请求中轨道号 {number} 重复"),
                    ));
                }
                seen_numbers.push(number);
            }
            if seen_paths
                .iter()
                .any(|path| paths_conflict(path, track.output_path.as_path()))
            {
                return Err(EncodeError::new(
                    EncodeErrorKind::InvalidConfig,
                    format!("分轨请求中输出路径重复：{}", track.output_path.display()),
                ));
            }
            seen_paths.push(track.output_path.as_path());
        }
        cancel_error_if(request.cancel)?;

        let total = request.tracks.len();
        let worker_count = self.config.effective_parallel_jobs().min(total).max(1);
        let started = Instant::now();

        // 结果通道：每个 worker 的结果/错误只投递一次；协调线程派生完 worker 后
        // 立即 drop 原始 sender，`mpsc` 保证「所有已发送消息都读出后才返回
        // Disconnected」。因此不存在「计数已达标但结果仍缓冲在通道里」的丢消息
        // 竞态；worker panic 时其 sender 副本随栈展开自动 drop，协调线程也不会
        // 永久等待（R59 的 `finished` 计数 + `recv_timeout` 组合两者都会踩到）。
        let (sender, receiver) = mpsc::channel::<(usize, Result<RunnerOutput, EncodeError>)>();
        let next_index = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let mut results: Vec<Option<Result<RunnerOutput, EncodeError>>> =
            (0..total).map(|_| None).collect();
        let self_ref = self;
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                let sender = sender.clone();
                let next_index = &next_index;
                let stop = &stop;
                let cancel = request.cancel;
                scope.spawn(move || {
                    loop {
                        if stop.load(Ordering::Acquire) || cancel() {
                            break;
                        }
                        let index = next_index.fetch_add(1, Ordering::Relaxed);
                        if index >= total {
                            break;
                        }
                        let track = &request.tracks[index];
                        // 组合取消：用户取消 或 任一轨失败（`stop`）→ 在途 flac 立即
                        // 终止，不再空耗磁盘/CPU。
                        let worker_cancel = || stop.load(Ordering::Acquire) || cancel();
                        // worker panic 必须被捕获并经统一结果通道上报：run_one_track
                        // 是唯一会调用外部 Runner 的路径，也是最可能 panic 的地方
                        // （自定义 Runner/第 3 方代码）。捕获后按当前轨失败上报，
                        // 而不是让 scope join 时把 panic 抛给协调线程。
                        let result = match std::panic::catch_unwind(AssertUnwindSafe(|| {
                            self_ref.run_one_track(track, request.picture.as_ref(), &worker_cancel)
                        })) {
                            Ok(result) => result,
                            Err(payload) => {
                                stop.store(true, Ordering::Release);
                                Err(worker_panic_error(payload, &track.label))
                            }
                        };
                        let failed = result.is_err();
                        if sender.send((index, result)).is_err() {
                            break;
                        }
                        if failed {
                            stop.store(true, Ordering::Release);
                        }
                    }
                });
            }
            // 派生完所有 worker 后立刻释放协调线程持有的 sender：此后 receiver 只在
            // 「全部 worker 已退出且消息全部读完」后返回 Disconnected（panic 亦然）。
            drop(sender);

            let mut completed = 0usize;
            while let Ok((index, result)) = receiver.recv() {
                // 只有成功产物才计入进度：失败轨不得虚报 `completed`。
                let succeeded = result.is_ok();
                results[index] = Some(result);
                if succeeded {
                    completed += 1;
                    progress(EncodeProgress {
                        label: request.tracks[index].label.clone(),
                        completed,
                        total,
                        input_bytes: request.tracks[index].pcm.len(),
                    });
                }
            }
        });

        // 取消优先：用户取消即使其它轨已失败也返回 Cancelled（错误码稳定）。
        if (request.cancel)() {
            cleanup_track_outputs(request);
            return Err(cancelled_error(None));
        }
        // 汇总：优先首个真实错误（跳过因内部 stop 而中止的在途轨的 Cancelled），
        // 再退回内部取消，最后才是「未跑到的轨」。
        let mut real_error: Option<EncodeError> = None;
        let mut aborted: Option<EncodeError> = None;
        let mut skipped: Option<EncodeError> = None;
        for (index, result) in results.into_iter().enumerate() {
            match result {
                Some(Ok(_)) => {}
                Some(Err(error)) if error.is_cancelled() => {
                    aborted.get_or_insert(error);
                }
                Some(Err(error)) => {
                    real_error = Some(error);
                    break;
                }
                None => {
                    skipped.get_or_insert_with(|| {
                        EncodeError::new(EncodeErrorKind::ProcessFailed, "编码被中止（前序轨失败）")
                            .with_label(request.tracks[index].label.clone())
                    });
                }
            }
        }
        if let Some(error) = real_error.or(aborted).or(skipped) {
            cleanup_track_outputs(request);
            return Err(error);
        }

        let files = request
            .tracks
            .iter()
            .map(|track| EncodedFile {
                label: track.label.clone(),
                output_path: track.output_path.clone(),
                input_bytes: track.pcm.len(),
                is_htoa: track.is_htoa(),
                track_number: track.number,
            })
            .collect();
        Ok(EncodeOutcome {
            files,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// 编码单轨：构造临时文件/参数 → 运行 → 退出码分类 → 产物存在性校验。
    fn run_one_track(
        &self,
        track: &TrackEncodeSource<'_>,
        picture: Option<&PictureSpec>,
        cancel: CancelCheck<'_>,
    ) -> Result<RunnerOutput, EncodeError> {
        let mut temps = TempFileSet::new();
        let args = self.build_track_args(track, picture, &mut temps)?;
        cancel_error_if(cancel)?;
        let invocation = FlacInvocation {
            program: self.config.executable.clone(),
            args,
            stdin: track.pcm,
            target_path: track.output_path.clone(),
            label: track.label.clone(),
        };
        let output = match self.runner.run(&invocation, cancel) {
            Ok(output) => output,
            Err(error) => {
                // 同整轨：取消/管道失败时 flac 可能已写出部分文件。
                remove_if_exists(&track.output_path);
                return Err(map_runner_error(error, &track.label));
            }
        };
        if !output.success {
            remove_if_exists(&track.output_path);
            return Err(classify_process_failure(&track.label, &output));
        }
        if !track.output_path.is_file() {
            return Err(EncodeError::new(
                EncodeErrorKind::ProcessFailed,
                format!(
                    "flac 退出码 0 但产物不存在：{}",
                    track.output_path.display()
                ),
            )
            .with_label(&track.label)
            .with_process(output.exit_code, tail_option(&output.stderr)));
        }
        if self.config.verify_output {
            self.verify_product(&track.output_path, &track.label, cancel)?;
        }
        Ok(output)
    }

    /// `flac -t --totally-silent -- <file>` 产物复检（失败 = [`EncodeErrorKind::VerifyFailed`]）。
    ///
    /// `--` 结束选项解析：文件名以 `-` 开头时仍按输入路径处理。退出码是唯一
    /// 成功判据——**退出码 0 时即使 stderr 里出现文件名含 `"error"` 的普通
    /// 告警也不失败**（避免 `Trial and Error.flac` 这类路径造成误报）。
    fn verify_product(
        &self,
        path: &Path,
        label: &str,
        cancel: CancelCheck<'_>,
    ) -> Result<(), EncodeError> {
        cancel_error_if(cancel)?;
        let invocation = FlacInvocation {
            program: self.config.executable.clone(),
            args: vec![
                "-t".to_string(),
                "--totally-silent".to_string(),
                "--".to_string(),
                path.display().to_string(),
            ],
            stdin: &[],
            target_path: path.to_path_buf(),
            label: label.to_string(),
        };
        match self.runner.run(&invocation, cancel) {
            Ok(output) if output.success => Ok(()),
            Ok(output) => Err(EncodeError::new(
                EncodeErrorKind::VerifyFailed,
                format!("产物复检失败：{}", path.display()),
            )
            .with_label(label)
            .with_process(output.exit_code, tail_option(&output.stderr))),
            Err(error) => Err(map_runner_error(error, label)),
        }
    }

    /// 构造整轨参数（纯逻辑 + 写临时 CUE/标签文件）。
    fn build_whole_image_args(
        &self,
        request: &WholeImageEncodeRequest<'_>,
        internal_cue: &str,
        temps: &mut TempFileSet,
    ) -> Result<Vec<String>, EncodeError> {
        let internal_cue_path =
            temps.write_sibling(&request.output_path, "cuesheet", internal_cue.as_bytes())?;
        let external_cue_path = temps.write_sibling(
            &request.output_path,
            "cuesheet-tag",
            request.external_cue.as_bytes(),
        )?;

        // CUESHEET 由 `external_cue` 统一写入；调用方再传一个 CUESHEET 标签会
        // 与 `--tag-from-file=CUESHEET=` 冲突（flac 行为未定义），直接拒绝。
        if request
            .tags
            .iter()
            .any(|tag| tag.name.eq_ignore_ascii_case("CUESHEET"))
        {
            return Err(EncodeError::new(
                EncodeErrorKind::InvalidTags,
                "整轨标签不能包含 CUESHEET（该标签由 external_cue 生成）",
            ));
        }
        let mut args = raw_format_args(self.config(), request.pcm.len());
        args.push(format!("--cuesheet={}", internal_cue_path.display()));
        if let Some(picture) = &request.picture {
            args.push(format!("--picture={}", picture.picture_argument()));
        }
        args.push("--no-utf8-convert".to_string());
        args.push(format!(
            "--tag-from-file=CUESHEET={}",
            external_cue_path.display()
        ));
        args.extend(tag_arguments(&request.tags, &request.output_path, temps)?);
        args.push("-o".to_string());
        args.push(request.output_path.display().to_string());
        args.push("-".to_string());
        Ok(args)
    }

    /// 构造单轨参数（纯逻辑 + 写非 ASCII 标签临时文件）。
    fn build_track_args(
        &self,
        track: &TrackEncodeSource<'_>,
        picture: Option<&PictureSpec>,
        temps: &mut TempFileSet,
    ) -> Result<Vec<String>, EncodeError> {
        let mut args = raw_format_args(self.config(), track.pcm.len());
        if let Some(picture) = picture {
            args.push(format!("--picture={}", picture.picture_argument()));
        }
        args.push("--no-utf8-convert".to_string());
        args.extend(tag_arguments(&track.tags, &track.output_path, temps)?);
        args.push("-o".to_string());
        args.push(track.output_path.display().to_string());
        args.push("-".to_string());
        Ok(args)
    }
}

impl<R: FlacCommandRunner> FlacEncoder for XiphFlacEncoder<R> {
    fn encode_whole_image(
        &self,
        request: &WholeImageEncodeRequest<'_>,
        progress: &mut dyn FnMut(EncodeProgress),
    ) -> Result<EncodeOutcome, EncodeError> {
        self.run_whole_image(request, progress)
    }

    fn encode_tracks(
        &self,
        request: &SplitTracksEncodeRequest<'_>,
        progress: &mut dyn FnMut(EncodeProgress),
    ) -> Result<EncodeOutcome, EncodeError> {
        self.run_tracks(request, progress)
    }
}

/// FLAC 编码器抽象（对象安全；生产 = [`XiphFlacEncoder`]，测试可用 fake）。
pub trait FlacEncoder: Send + Sync {
    /// 整轨 FLAC 编码（stdin raw PCM）。
    fn encode_whole_image(
        &self,
        request: &WholeImageEncodeRequest<'_>,
        progress: &mut dyn FnMut(EncodeProgress),
    ) -> Result<EncodeOutcome, EncodeError>;

    /// 分轨 FLAC 编码（2–4 并发）。
    fn encode_tracks(
        &self,
        request: &SplitTracksEncodeRequest<'_>,
        progress: &mut dyn FnMut(EncodeProgress),
    ) -> Result<EncodeOutcome, EncodeError>;
}

// ─── 参数拼装 / 错误分类（纯函数）────────────────────────────────────────────

/// `-<level> [--verify] [--silent]` + raw PCM 输入参数（顺序稳定）。
fn raw_format_args(config: &FlacEncoderConfig, pcm_bytes: usize) -> Vec<String> {
    let mut args = vec![format!("-{}", config.compression_level)];
    if config.verify {
        args.push("--verify".to_string());
    }
    if config.silent {
        args.push("--silent".to_string());
    }
    args.push("--force-raw-format".to_string());
    args.push("--endian=little".to_string());
    args.push("--sign=signed".to_string());
    args.push(format!("--channels={PCM_CHANNELS}"));
    args.push(format!("--bps={PCM_BITS_PER_SAMPLE}"));
    args.push(format!("--sample-rate={PCM_SAMPLE_RATE}"));
    args.push(format!("--input-size={pcm_bytes}"));
    args
}

/// 标签 → `--tag=NAME=VALUE` / `--tag-from-file=NAME=<tmp>` 参数。
///
/// 非 ASCII 值写 UTF-8 临时文件（Windows ANSI argv 会破坏命令行中的 UTF-8，
/// 见模块文档）；含 `\n`/`\r` 的 ASCII 值同样走文件，避免命令行参数里的控制
/// 字符被 CRT/参数解析层改写或截断；其余纯 ASCII 值直接作为命令行参数。
fn tag_arguments(
    tags: &[Tag],
    output_path: &Path,
    temps: &mut TempFileSet,
) -> Result<Vec<String>, EncodeError> {
    let mut args = Vec::new();
    for tag in tags {
        if tag.is_blank() {
            continue;
        }
        if tag.value.is_ascii() && !tag.value.contains('\n') && !tag.value.contains('\r') {
            args.push(format!("--tag={}", tag.as_pair()));
        } else {
            let path = temps.write_sibling(
                output_path,
                &format!("tag-{}", tag.name.to_ascii_lowercase()),
                tag.value.trim().as_bytes(),
            )?;
            args.push(format!("--tag-from-file={}={}", tag.name, path.display()));
        }
    }
    Ok(args)
}

/// PCM 合法性：非空、长度是整 CD 帧（2352 字节；= 588 stereo sample-pair）。
fn validate_pcm_bytes(pcm: &[u8], label: &str) -> Result<(), EncodeError> {
    if pcm.is_empty() {
        return Err(
            EncodeError::new(EncodeErrorKind::InvalidPcm, format!("{label} PCM 为空"))
                .with_label(label),
        );
    }
    if pcm.len() % BYTES_PER_SECTOR as usize != 0 {
        return Err(EncodeError::new(
            EncodeErrorKind::InvalidPcm,
            format!(
                "{label} PCM 长度 {} 不是 CD 帧（{BYTES_PER_SECTOR} 字节）的整数倍",
                pcm.len()
            ),
        )
        .with_label(label));
    }
    Ok(())
}

/// 运行器错误 → [`EncodeError`]（区分 exe 缺失/启动失败/取消/IO）。
fn map_runner_error(error: RunnerError, label: &str) -> EncodeError {
    match error {
        RunnerError::SpawnFailed { kind, message } => {
            let error_kind = if kind == ErrorKind::NotFound {
                EncodeErrorKind::MissingExecutable
            } else {
                EncodeErrorKind::SpawnFailed
            };
            EncodeError::new(error_kind, message).with_label(label)
        }
        RunnerError::Cancelled => cancelled_error(Some(label.to_string())),
        RunnerError::Io { operation, message } => {
            EncodeError::new(EncodeErrorKind::Io, format!("{operation} 失败：{message}"))
                .with_label(label)
        }
    }
}

/// flac 诊断行（只认真正的错误行，避免把路径里的 `"error"` 当失败原因）。
///
/// flac 1.5 的失败诊断以 `ERROR:` / `ERROR,` / `ERROR ` / `FAILED:` 开头；
/// 可执行文件名前缀（`flac: ` / `flac.exe: `）先剥离。`FLAC__*_ERROR` 常量
/// 也单独接受（部分平台把它作为独立行输出）。
fn is_flac_error_line(line: &str) -> bool {
    let line = line.trim_start();
    let line = line
        .strip_prefix("flac.exe: ")
        .or_else(|| line.strip_prefix("flac: "))
        .unwrap_or(line);
    line.starts_with("ERROR:")
        || line.starts_with("ERROR,")
        || line.starts_with("ERROR ")
        || line.starts_with("FAILED:")
        || line.starts_with("FLAC__")
}

/// 「进程正常退出但退出码非 0」→ 稳定分类。
///
/// 只匹配 flac 的**诊断行**（`ERROR:`/`FAILED:` 等），不再对整段 stderr（含
/// 用户文件路径）做宽松子串匹配——`Trial and Error.flac` 之类路径不会把普通
/// 编码失败误分类成校验失败。未知文案归为 [`EncodeErrorKind::ProcessFailed`]，
/// 并保留 stderr 尾部便于排障。
fn classify_process_failure(label: &str, output: &RunnerOutput) -> EncodeError {
    let diagnostics = output
        .stderr
        .lines()
        .map(str::trim)
        .filter(|line| is_flac_error_line(line))
        .collect::<Vec<_>>()
        .join("\n");
    let stderr = diagnostics.to_ascii_lowercase();
    let kind = if stderr.contains("failed verification")
        || stderr.contains("md5 signature mismatch")
        || stderr.contains("md5 mismatch")
        || stderr.contains("verify mismatch")
        || stderr.contains("verifying")
    {
        EncodeErrorKind::VerifyFailed
    } else if stderr.contains("cuesheet") || stderr.contains("cue sheet") {
        EncodeErrorKind::InvalidCuesheet
    } else if stderr.contains("no space left")
        || stderr.contains("disk full")
        || stderr.contains("not enough space")
        || stderr.contains("disk quota")
        || stderr.contains("write error")
    {
        EncodeErrorKind::DiskFull
    } else {
        EncodeErrorKind::ProcessFailed
    };
    let message = match kind {
        EncodeErrorKind::VerifyFailed => {
            "flac --verify 复验失败（编码与原始 PCM 不一致）".to_string()
        }
        EncodeErrorKind::InvalidCuesheet => {
            "flac 拒绝内部 CUE（净化 CUE 不应含 PREGAP/非音频轨）".to_string()
        }
        EncodeErrorKind::DiskFull => "写出 FLAC 时磁盘空间不足".to_string(),
        _ => "flac 编码失败".to_string(),
    };
    EncodeError::new(kind, message)
        .with_label(label)
        .with_process(output.exit_code, tail_option(&output.stderr))
}

/// stderr 尾部（最后 [`STDERR_TAIL_LINES`] 条非空行，单行截断）。
fn tail_option(stderr: &str) -> Option<String> {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(STDERR_TAIL_LINES);
    let tail = lines[start..]
        .iter()
        .map(|line| truncate_line(line))
        .collect::<Vec<_>>()
        .join("\n");
    Some(tail)
}

fn truncate_line(line: &str) -> String {
    if line.chars().count() <= MESSAGE_LINE_LIMIT {
        line.to_string()
    } else {
        let mut truncated: String = line.chars().take(MESSAGE_LINE_LIMIT).collect();
        truncated.push('…');
        truncated
    }
}

/// 若取消标志已置位，返回 [`EncodeErrorKind::Cancelled`]。
fn cancel_error_if(cancel: CancelCheck<'_>) -> Result<(), EncodeError> {
    if cancel() {
        Err(cancelled_error(None))
    } else {
        Ok(())
    }
}

fn cancelled_error(label: Option<String>) -> EncodeError {
    let mut error = EncodeError::new(EncodeErrorKind::Cancelled, "编码已取消（子进程已终止）");
    error.label = label;
    error
}

/// 删除单个产物（不存在/失败静默：清理是尽力而为，staging 最终由编排层删除）。
fn remove_if_exists(path: &Path) {
    let _ = fs::remove_file(path);
}

/// 失败/取消时清理**本任务全部输出**（含已成功完成的轨），保证 staging 里不会
/// 留下半套分轨；完整 staging 目录由编排层负责最终删除。
fn cleanup_track_outputs(request: &SplitTracksEncodeRequest<'_>) {
    for track in &request.tracks {
        remove_if_exists(&track.output_path);
    }
}

/// worker 线程 panic → 统一 [`EncodeError`]（经结果通道上报，等价「该轨失败」）。
///
/// 不这样做的话，`thread::scope` 会在 join 时把 panic 重抛给协调线程：既不进
/// 错误汇总/产物清理路径，也可能让上层只看到不受控的 panic 而不是可展示的错误。
fn worker_panic_error(payload: Box<dyn std::any::Any + Send>, label: &str) -> EncodeError {
    let detail = payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "未知 panic".to_string());
    EncodeError::new(
        EncodeErrorKind::ProcessFailed,
        format!("编码 worker panic（{label}）：{detail}"),
    )
    .with_label(label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::cue::{CueLayout, CueMetadata, CueOptions, HtoaStatus, render_cue};
    use crate::cd::toc::{Toc, TrackKind};
    use std::sync::{Condvar, Mutex};

    // ─── 测试基础设施 ───────────────────────────────────────────────────

    /// 每次编码调用被 fake runner 记录的完整快照。
    #[derive(Debug, Clone)]
    struct Recorded {
        program: PathBuf,
        args: Vec<String>,
        stdin: Vec<u8>,
        target_path: PathBuf,
        label: String,
        /// 运行时刻临时 CUE/标签文件内容（路径 → 内容），用于断言双写与 UTF-8。
        temp_files: Vec<(PathBuf, String)>,
    }

    impl Recorded {
        fn arg_value(&self, name: &str) -> Option<String> {
            let prefix = format!("--{name}=");
            self.args
                .iter()
                .find_map(|arg| arg.strip_prefix(&prefix).map(str::to_string))
        }

        fn has_arg(&self, expected: &str) -> bool {
            self.args.iter().any(|arg| arg == expected)
        }

        fn tag_argument(&self, name: &str) -> Option<String> {
            let prefix = format!("--tag={name}=");
            self.args
                .iter()
                .find_map(|arg| arg.strip_prefix(&prefix).map(str::to_string))
        }
    }

    /// fake flac 运行器：记录调用、按 label 返回脚本化结果、可模拟并发/取消/清理。
    #[derive(Default)]
    struct FakeRunner {
        inner: Mutex<FakeState>,
        required_overlap: usize,
        overlap_cv: Condvar,
    }

    #[derive(Default)]
    struct FakeState {
        invocations: Vec<Recorded>,
        /// label → 脚本化结果（输出是否成功、是否创建产物、stderr 文案）。
        script: std::collections::HashMap<String, FakeResponse>,
        /// 未命中 script 时的默认响应。
        default_response: Option<FakeResponse>,
        /// 启动即失败的注入。
        spawn_error: Option<RunnerError>,
        /// `flac -t` 产物复检响应（`args[0] == "-t"` 时使用）。
        verify_response: Option<FakeResponse>,
        /// 当前并发数 / 历史最大并发（断言 2–4 并发用）。
        active: usize,
        max_active: usize,
        overlap_timed_out: bool,
        /// 每种调用停留时长（模拟编码耗时，制造并发重叠）。
        delay: Duration,
        /// 命中该 label 时在 fake runner 内 panic（模拟第三方运行器崩溃）。
        panic_label: Option<String>,
    }

    #[derive(Clone)]
    struct FakeResponse {
        success: bool,
        exit_code: Option<i32>,
        stderr: String,
        create_output: bool,
        error: Option<RunnerError>,
    }

    impl FakeResponse {
        fn success() -> Self {
            Self {
                success: true,
                exit_code: Some(0),
                stderr: String::new(),
                create_output: true,
                error: None,
            }
        }

        fn failure(stderr: &str) -> Self {
            Self {
                success: false,
                exit_code: Some(1),
                stderr: stderr.to_string(),
                create_output: true,
                error: None,
            }
        }
    }

    impl FakeRunner {
        fn new() -> Self {
            Self::default()
        }

        fn with_default(self, response: FakeResponse) -> Self {
            self.inner.lock().unwrap().default_response = Some(response);
            self
        }

        fn with_script(self, label: &str, response: FakeResponse) -> Self {
            self.inner
                .lock()
                .unwrap()
                .script
                .insert(label.to_string(), response);
            self
        }

        fn with_spawn_error(self, error: RunnerError) -> Self {
            self.inner.lock().unwrap().spawn_error = Some(error);
            self
        }

        fn with_delay(self, delay: Duration) -> Self {
            self.inner.lock().unwrap().delay = delay;
            self
        }

        fn with_overlap_gate(mut self, parties: usize) -> Self {
            self.required_overlap = parties;
            self
        }

        fn with_verify_response(self, response: FakeResponse) -> Self {
            self.inner.lock().unwrap().verify_response = Some(response);
            self
        }

        /// 命中该 label 时在 [`FlacCommandRunner::run`] 内 panic。
        fn with_panic(self, label: &str) -> Self {
            self.inner.lock().unwrap().panic_label = Some(label.to_string());
            self
        }

        fn invocations(&self) -> Vec<Recorded> {
            self.inner.lock().unwrap().invocations.clone()
        }

        fn max_active(&self) -> usize {
            self.inner.lock().unwrap().max_active
        }
    }

    impl FlacCommandRunner for FakeRunner {
        fn run(
            &self,
            invocation: &FlacInvocation<'_>,
            cancel: CancelCheck<'_>,
        ) -> Result<RunnerOutput, RunnerError> {
            if cancel() {
                return Err(RunnerError::Cancelled);
            }
            // 注入的启动失败：在记录调用之前返回（模拟 exe 不存在/权限不足）。
            if let Some(error) = self.inner.lock().unwrap().spawn_error.clone() {
                return Err(error);
            }
            // 记录调用与运行时刻的临时文件内容。
            let mut temp_files = Vec::new();
            for arg in &invocation.args {
                let path_text = arg
                    .strip_prefix("--cuesheet=")
                    .or_else(|| arg.strip_prefix("--tag-from-file=CUESHEET="))
                    .or_else(|| {
                        arg.strip_prefix("--tag-from-file=")
                            .and_then(|value| value.split_once('='))
                            .map(|(_, path)| path)
                    });
                if let Some(path_text) = path_text {
                    let path = PathBuf::from(path_text);
                    if let Ok(contents) = fs::read_to_string(&path) {
                        temp_files.push((path, contents));
                    }
                }
            }
            let recorded = Recorded {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                stdin: invocation.stdin.to_vec(),
                target_path: invocation.target_path.clone(),
                label: invocation.label.clone(),
                temp_files,
            };

            let (response, delay, panic_label) = {
                let mut state = self.inner.lock().unwrap();
                state.invocations.push(recorded);
                state.active += 1;
                state.max_active = state.max_active.max(state.active);
                if self.required_overlap > 0 {
                    let (next, timeout) = self
                        .overlap_cv
                        .wait_timeout_while(state, Duration::from_secs(10), |current| {
                            current.max_active < self.required_overlap && !current.overlap_timed_out
                        })
                        .unwrap();
                    state = next;
                    state.overlap_timed_out |= timeout.timed_out();
                    self.overlap_cv.notify_all();
                }
                let is_product_test = invocation.args.first().map(String::as_str) == Some("-t");
                let response = if is_product_test {
                    state.verify_response.clone()
                } else {
                    None
                }
                .or_else(|| state.script.get(&invocation.label).cloned())
                .or_else(|| state.default_response.clone())
                .unwrap_or_else(FakeResponse::success);
                let delay = state.delay;
                let panic_label = state.panic_label.clone();
                (response, delay, panic_label)
            };

            if !delay.is_zero() {
                std::thread::sleep(delay);
            }

            if response.create_output {
                if let Some(parent) = invocation.target_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(&invocation.target_path, b"fake-flac");
            }
            self.inner.lock().unwrap().active -= 1;

            if panic_label.as_deref() == Some(invocation.label.as_str()) {
                // 锁已释放后再 panic：避免 Mutex 中毒。
                panic!("fake runner panic（模拟第三方运行器崩溃）");
            }
            if let Some(error) = response.error {
                return Err(error);
            }
            Ok(RunnerOutput {
                success: response.success,
                exit_code: response.exit_code,
                stderr: response.stderr,
            })
        }
    }

    /// 独立临时目录（每个测试一个；退出时尽力删除）。
    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "blushift-r53-encoder-{tag}-{}-{sequence}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// 静态「不取消」回调：返回 `'static` 引用，避免测试里 `&no_cancel()` 产生
    /// 作用域结束即释放的临时闭包。
    fn no_cancel() -> CancelCheck<'static> {
        static NO_CANCEL: fn() -> bool = || false;
        &NO_CANCEL
    }

    fn plain_toc() -> Toc {
        Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, Some(14_900)),
                (30_000, TrackKind::Audio, None),
            ],
            45_000,
        )
        .unwrap()
    }

    fn htoa_toc() -> Toc {
        Toc::from_layout(
            &[
                (200, TrackKind::Audio, Some(0)),
                (20_000, TrackKind::Audio, None),
            ],
            40_000,
        )
        .unwrap()
    }

    fn full_cue(toc: &Toc, file_name: &str, htoa: HtoaStatus) -> String {
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: file_name.to_string(),
        })
        .with_htoa(htoa)
        .with_metadata(CueMetadata {
            album_title: Some("久保田利伸 - 期間生産限定盤".to_string()),
            album_performer: Some("久保田利伸".to_string()),
            ..CueMetadata::default()
        });
        render_cue(toc, &options).unwrap()
    }

    fn pcm_for_frames(frames: u32) -> Vec<u8> {
        // 非零字节，便于断言 PCM 切片确实被送进对应进程。
        vec![0x5Au8; frames as usize * BYTES_PER_SECTOR as usize]
    }

    fn sample_config(dir: &TestDir) -> FlacEncoderConfig {
        FlacEncoderConfig::new(dir.join("flac.exe"))
    }

    fn whole_request<'a>(
        toc: &'a Toc,
        pcm: &'a [u8],
        external_cue: &'a str,
        output: PathBuf,
        tags: Vec<Tag>,
        cancel: CancelCheck<'a>,
    ) -> WholeImageEncodeRequest<'a> {
        WholeImageEncodeRequest::new(
            pcm,
            toc,
            HtoaStatus::NotCandidate,
            external_cue,
            output,
            tags,
            cancel,
        )
    }

    // ─── 命名 / 封面 / 标签纯函数 ───────────────────────────────────────

    #[test]
    fn track_file_name_sanitizes_and_preserves_utf8() {
        assert_eq!(
            track_file_name(1, "Like Eating Glass"),
            "01 - Like Eating Glass.flac"
        );
        assert_eq!(track_file_name(12, "久保田利伸"), "12 - 久保田利伸.flac");
        // Windows 非法字符 → `_`；首尾空白/句点去掉；连续空白折叠。
        assert_eq!(
            track_file_name(3, "a/b\\c:d*e?f\"g<h>i|j"),
            "03 - a_b_c_d_e_f_g_h_i_j.flac"
        );
        assert_eq!(
            track_file_name(4, "  ..Track. Name..  "),
            "04 - Track. Name.flac"
        );
        assert_eq!(track_file_name(5, "a\tb\nc"), "05 - a b c.flac");
        // 空标题 / 纯非法空格 → 退回 NN.flac。
        assert_eq!(track_file_name(6, "   "), "06.flac");
        assert_eq!(track_file_name(7, "..."), "07.flac");
        // 超长标题按字符截断（不破坏 UTF-8）。
        let long = "中".repeat(200);
        let name = track_file_name(8, &long);
        assert!(name.ends_with(".flac"));
        let stem = name.trim_start_matches("08 - ").trim_end_matches(".flac");
        assert_eq!(stem.chars().count(), MAX_TITLE_STEM_CHARS);
        assert_eq!(htoa_file_name(), "00 - HTOA.flac");
    }

    #[test]
    fn image_mime_is_detected_by_magic_not_extension() {
        assert_eq!(
            detect_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_image_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00]),
            Some("image/png")
        );
        assert_eq!(detect_image_mime(b"GIF89a"), None);
        assert_eq!(detect_image_mime(&[]), None);
        assert_eq!(detect_image_mime(&[0xFF, 0xD8]), None, "JPEG 需 3 字节魔数");
    }

    #[test]
    fn picture_spec_reads_magic_and_builds_argument() {
        let dir = TestDir::new("picture");
        let png = dir.join("cover.dat"); // 扩展名不是 png：必须靠魔数判定
        fs::write(
            &png,
            [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0],
        )
        .unwrap();
        let spec = PictureSpec::from_file(&png).unwrap();
        assert_eq!(spec.mime, "image/png");
        assert_eq!(
            spec.picture_argument(),
            format!("3|image/png|||{}", png.display())
        );
        // 非图片内容 → InvalidPicture（不按扩展名猜）。
        let bad = dir.join("cover.jpg");
        fs::write(&bad, b"not an image").unwrap();
        let error = PictureSpec::from_file(&bad).unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::InvalidPicture);
        assert!(error.to_string().contains("CD_ENCODE_INVALID_PICTURE"));
        // 文件不存在 → InvalidPicture。
        assert_eq!(
            PictureSpec::from_file(dir.join("missing.jpg"))
                .unwrap_err()
                .kind,
            EncodeErrorKind::InvalidPicture
        );
    }

    #[test]
    fn album_and_track_tags_have_stable_order_and_skip_blanks() {
        let album = AlbumTags {
            album: Some("  Silent Alarm  ".to_string()),
            album_artist: Some("Bloc Party".to_string()),
            date: Some("2005".to_string()),
            genre: Some("  Indie Rock  ".to_string()),
            cddb_id: Some("B90C650D".to_string()),
            musicbrainz_disc_id: None,
            musicbrainz_album_id: Some("   ".to_string()),
        };
        let tags = album.to_tags();
        let pairs: Vec<String> = tags.iter().map(Tag::as_pair).collect();
        assert_eq!(
            pairs,
            vec![
                "ALBUM=Silent Alarm",
                "ALBUMARTIST=Bloc Party",
                "DATE=2005",
                "GENRE=Indie Rock",
                "DISCID=B90C650D",
            ]
        );
        let track = TrackTags {
            album: album.clone(),
            title: Some("Like Eating Glass".to_string()),
            artist: None,
            number: Some(1),
            total: Some(3),
            isrc: Some("USUM70839873".to_string()),
            musicbrainz_track_id: Some("abc-123".to_string()),
        };
        let pairs: Vec<String> = track.to_tags().iter().map(Tag::as_pair).collect();
        assert_eq!(
            pairs,
            vec![
                "TITLE=Like Eating Glass",
                "ALBUM=Silent Alarm",
                "ALBUMARTIST=Bloc Party",
                "DATE=2005",
                "GENRE=Indie Rock",
                "DISCID=B90C650D",
                "TRACKNUMBER=01",
                "TRACKTOTAL=03",
                "ISRC=USUM70839873",
                "MUSICBRAINZ_TRACKID=abc-123",
            ]
        );
        // HTOA：TRACKNUMBER=00、固定 TITLE、无 MB track id / ISRC。
        let htoa = htoa_tags(&album);
        assert_eq!(htoa[0], Tag::new("TITLE", HTOA_TITLE));
        assert_eq!(htoa[1], Tag::new("TRACKNUMBER", "00"));
        assert!(htoa.iter().all(|tag| tag.name != "MUSICBRAINZ_TRACKID"));
        assert!(htoa.iter().all(|tag| tag.name != "ISRC"));
    }

    #[test]
    fn tag_validation_rejects_bad_names() {
        assert!(validate_tags(&[Tag::new("ALBUM", "x")]).is_ok());
        assert!(validate_tags(&[Tag::new("MUSICBRAINZ_TRACKID", "x")]).is_ok());
        for bad in ["album", "AL BUM", "AL=BUM", "", "ALBUM-1"] {
            let error = validate_tags(&[Tag::new(bad, "x")]).unwrap_err();
            assert_eq!(error.kind, EncodeErrorKind::InvalidTags, "{bad:?}");
        }
        // 空值不算错误（可选字段），但想写入时被跳过。
        assert!(validate_tags(&[Tag::new("ALBUM", "   ")]).is_ok());
        assert!(validate_tags(&[Tag::new("ALBUM", "a\0b")]).is_err());
    }

    // ─── 整轨编码 ───────────────────────────────────────────────────────

    #[test]
    fn whole_image_builds_expected_flac_arguments_and_cleans_temps() {
        let dir = TestDir::new("whole");
        let toc = plain_toc();
        let pcm = pcm_for_frames(45_000);
        let external_cue = full_cue(&toc, "Silent Alarm.flac", HtoaStatus::NotCandidate);
        let cover = dir.join("cover.png");
        fs::write(&cover, [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]).unwrap();
        let picture = PictureSpec::from_file(&cover).unwrap();
        let output = dir.join("Silent Alarm.flac");
        let runner = FakeRunner::new();
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), runner);
        let tags = AlbumTags {
            album: Some("Silent Alarm".to_string()),
            album_artist: Some("Bloc Party".to_string()),
            date: Some("2005".to_string()),
            ..AlbumTags::default()
        };
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            output.clone(),
            tags.to_tags(),
            no_cancel(),
        )
        .with_picture(picture.clone());
        let mut progress = Vec::new();
        let outcome = encoder
            .encode_whole_image(&request, &mut |event| progress.push(event))
            .unwrap();
        assert_eq!(outcome.files.len(), 1);
        assert_eq!(outcome.files[0].output_path, output);
        assert_eq!(outcome.files[0].input_bytes, pcm.len());
        assert!(!outcome.files[0].is_htoa);
        assert!(output.is_file());
        assert_eq!(progress.len(), 1);
        assert_eq!(progress[0].completed, 1);
        assert_eq!(progress[0].total, 1);

        let invocations = encoder.runner.invocations();
        assert_eq!(invocations.len(), 1);
        let recorded = &invocations[0];
        assert_eq!(recorded.program, dir.join("flac.exe"));
        // 参数顺序/取值（B.3 模板）。
        assert_eq!(recorded.args[0], "-5");
        assert!(recorded.has_arg("--verify"));
        assert!(recorded.has_arg("--silent"));
        assert!(recorded.has_arg("--force-raw-format"));
        assert!(recorded.has_arg("--endian=little"));
        assert!(recorded.has_arg("--sign=signed"));
        assert!(recorded.has_arg("--channels=2"));
        assert!(recorded.has_arg("--bps=16"));
        assert!(recorded.has_arg("--sample-rate=44100"));
        assert_eq!(
            recorded.arg_value("input-size").as_deref(),
            Some(pcm.len().to_string().as_str())
        );
        assert!(recorded.has_arg("--no-utf8-convert"));
        assert_eq!(recorded.args.last().map(String::as_str), Some("-"));
        assert!(recorded.args.iter().any(|arg| arg == "-o"));
        // 图片 MIME 按魔数：image/png（不是扩展名）。
        assert_eq!(
            recorded.arg_value("picture").unwrap(),
            format!("3|image/png|||{}", cover.display())
        );
        // 标签：ASCII 走 --tag。
        assert_eq!(
            recorded.tag_argument("ALBUM").as_deref(),
            Some("Silent Alarm")
        );
        assert_eq!(recorded.tag_argument("DATE").as_deref(), Some("2005"));

        // 内部 CUE（--cuesheet）与完整 CUE（CUESHEET 标签）内容断言。
        let internal = recorded
            .temp_files
            .iter()
            .find(|(path, _)| {
                recorded
                    .arg_value("cuesheet")
                    .is_some_and(|value| Path::new(&value) == path.as_path())
            })
            .map(|(_, contents)| contents.clone())
            .expect("fake runner 应读到内部 CUE 临时文件");
        assert!(internal.starts_with("FILE \"Silent Alarm.flac\" WAVE\n"));
        assert!(!internal.contains("PREGAP"));
        assert!(!internal.contains("REM"));
        assert!(internal.contains("    INDEX 00 03:18:50\n"));
        assert_eq!(
            internal,
            cue::render_flac_cuesheet(&toc, &cue::FlacCuesheetOptions::new("Silent Alarm.flac"))
                .unwrap()
        );
        let tag_cue = recorded
            .temp_files
            .iter()
            .find(|(path, _)| {
                recorded
                    .args
                    .iter()
                    .any(|arg| arg == &format!("--tag-from-file=CUESHEET={}", path.display()))
            })
            .map(|(_, contents)| contents.clone())
            .expect("fake runner 应读到 CUESHEET 标签临时文件");
        assert_eq!(tag_cue, external_cue, "CUESHEET 标签必须是完整 CUE");
        assert!(tag_cue.contains("久保田利伸"));
        assert!(tag_cue.contains("REM COMMENT") || tag_cue.contains("TITLE \""));

        // 临时文件必须在编码结束后全部删除（staging 不残留）。
        for (path, _) in &recorded.temp_files {
            assert!(!path.exists(), "临时文件未清理：{}", path.display());
        }
        assert!(recorded.stdin == pcm, "stdin 必须是完整整轨 PCM");
    }

    #[test]
    fn whole_image_real_htoa_uses_htoa_prefixed_pcm_and_cuesheet() {
        let dir = TestDir::new("whole-htoa");
        let toc = htoa_toc();
        // 镜像 = HTOA(200 帧) + Track01/Track02 音频区（leadout - htoa_start = 40000 帧）。
        let pcm = pcm_for_frames(40_000);
        let external_cue = full_cue(&toc, "album.flac", HtoaStatus::Real { frames: 200 });
        let runner = FakeRunner::new();
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), runner);
        let output = dir.join("album.flac");
        let mut request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            output.clone(),
            vec![Tag::new("ALBUM", "HTOA Album")],
            no_cancel(),
        );
        request.htoa = HtoaStatus::Real { frames: 200 };
        let outcome = encoder.encode_whole_image(&request, &mut |_| {}).unwrap();
        assert!(outcome.files[0].is_htoa);
        let recorded = &encoder.runner.invocations()[0];
        assert_eq!(
            recorded.arg_value("input-size").as_deref(),
            Some(pcm.len().to_string().as_str())
        );
        let internal = recorded
            .temp_files
            .iter()
            .find(|(path, _)| {
                recorded
                    .arg_value("cuesheet")
                    .is_some_and(|value| Path::new(&value) == path.as_path())
            })
            .map(|(_, contents)| contents.clone())
            .unwrap();
        assert!(internal.contains("    INDEX 00 00:00:00\n"));
        assert!(internal.contains("    INDEX 01 00:02:50\n"));
        assert!(!internal.contains("PREGAP"));
    }

    #[test]
    fn whole_image_non_ascii_tags_use_tag_from_file_utf8() {
        let dir = TestDir::new("whole-tags");
        let toc = plain_toc();
        let pcm = pcm_for_frames(45_000);
        let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
        let runner = FakeRunner::new();
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), runner);
        let tags = vec![
            Tag::new("ALBUM", "Silent Alarm"),
            Tag::new("ALBUMARTIST", "久保田利伸"),
            Tag::new("TITLE", "期間生産限定盤"),
        ];
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            dir.join("album.flac"),
            tags,
            no_cancel(),
        );
        encoder.encode_whole_image(&request, &mut |_| {}).unwrap();
        let recorded = &encoder.runner.invocations()[0];
        // ASCII 标签直接 --tag，非 ASCII 标签走 --tag-from-file（UTF-8 原文）。
        assert_eq!(
            recorded.tag_argument("ALBUM").as_deref(),
            Some("Silent Alarm")
        );
        assert!(recorded.tag_argument("ALBUMARTIST").is_none());
        assert!(recorded.tag_argument("TITLE").is_none());
        let mut non_ascii: Vec<(String, String)> = Vec::new();
        for arg in &recorded.args {
            let Some(value) = arg.strip_prefix("--tag-from-file=") else {
                continue;
            };
            let Some((name, path)) = value.split_once('=') else {
                continue;
            };
            if name == "CUESHEET" {
                continue;
            }
            let contents = recorded
                .temp_files
                .iter()
                .find(|(temp_path, _)| temp_path == Path::new(path))
                .map(|(_, contents)| contents.clone())
                .unwrap_or_else(|| panic!("未记录临时标签文件 {path}"));
            non_ascii.push((name.to_string(), contents));
        }
        non_ascii.sort();
        assert_eq!(
            non_ascii,
            vec![
                ("ALBUMARTIST".to_string(), "久保田利伸".to_string()),
                ("TITLE".to_string(), "期間生産限定盤".to_string()),
            ],
            "非 ASCII 标签必须走 --tag-from-file 且文件为 UTF-8 原文"
        );
        // 临时标签文件在编码结束后删除。
        for (path, _) in &recorded.temp_files {
            assert!(!path.exists(), "临时标签文件未清理：{}", path.display());
        }
    }

    #[test]
    fn whole_image_rejects_pcm_mismatch_and_bad_pcm() {
        let dir = TestDir::new("whole-bad-pcm");
        let toc = plain_toc();
        let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
        let runner = FakeRunner::new();
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), runner);
        // 帧数不足（少 1 帧）：PcmMismatch，且不启动进程。
        let short = pcm_for_frames(44_999);
        let request = whole_request(
            &toc,
            &short,
            &external_cue,
            dir.join("album.flac"),
            vec![],
            no_cancel(),
        );
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::PcmMismatch);
        assert!(encoder.runner.invocations().is_empty());
        // 非 CD 帧对齐的 PCM：InvalidPcm。
        let odd = vec![0u8; 1000];
        let request = whole_request(
            &toc,
            &odd,
            &external_cue,
            dir.join("album.flac"),
            vec![],
            no_cancel(),
        );
        assert_eq!(
            encoder
                .encode_whole_image(&request, &mut |_| {})
                .unwrap_err()
                .kind,
            EncodeErrorKind::InvalidPcm
        );
        // HTOA Real 但 PCM 没拼 HTOA 前缀：帧数不一致 → PcmMismatch。
        let htoa = htoa_toc();
        let htoa_cue = full_cue(&htoa, "album.flac", HtoaStatus::Real { frames: 200 });
        let pcm = pcm_for_frames(39_800); // = 40000 - 200，少了 HTOA 前缀
        let mut request = whole_request(
            &htoa,
            &pcm,
            &htoa_cue,
            dir.join("album.flac"),
            vec![],
            no_cancel(),
        );
        request.htoa = HtoaStatus::Real { frames: 200 };
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::PcmMismatch);
    }

    #[test]
    fn whole_image_failure_classification_and_cleanup() {
        let cases = [
            (
                "ERROR: verifying, MD5 mismatch",
                EncodeErrorKind::VerifyFailed,
            ),
            (
                "ERROR: invalid cuesheet file",
                EncodeErrorKind::InvalidCuesheet,
            ),
            (
                "ERROR: writing flac file: No space left on device",
                EncodeErrorKind::DiskFull,
            ),
            (
                "ERROR: some unknown encoder problem",
                EncodeErrorKind::ProcessFailed,
            ),
        ];
        for (stderr, expected) in cases {
            let dir = TestDir::new("whole-fail");
            let toc = plain_toc();
            let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
            let output = dir.join("album.flac");
            let runner = FakeRunner::new().with_default(FakeResponse::failure(stderr));
            let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), runner);
            let pcm = pcm_for_frames(45_000);
            let request = whole_request(
                &toc,
                &pcm,
                &external_cue,
                output.clone(),
                vec![],
                no_cancel(),
            );
            let error = encoder
                .encode_whole_image(&request, &mut |_| {})
                .unwrap_err();
            assert_eq!(error.kind, expected, "stderr={stderr:?}");
            assert_eq!(error.exit_code, Some(1));
            assert!(error.stderr_tail.as_deref().unwrap_or("").contains("ERROR"));
            // 退出码只能由 Display 输出一次（message 内不再重复追加）。
            assert_eq!(error.to_string().matches("退出码 1").count(), 1);
            assert!(!output.exists(), "失败后不得保留半成品");
            // 临时文件同样被清理。
            for recorded in encoder.runner.invocations() {
                for (path, _) in recorded.temp_files {
                    assert!(!path.exists(), "失败路径临时文件未清理：{}", path.display());
                }
            }
        }
    }

    #[test]
    fn runner_errors_map_to_stable_kinds() {
        let dir = TestDir::new("runner-errors");
        let toc = plain_toc();
        let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
        let build = |runner: FakeRunner| -> XiphFlacEncoder<FakeRunner> {
            XiphFlacEncoder::with_runner(sample_config(&dir), runner)
        };
        let pcm = pcm_for_frames(45_000);
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            dir.join("album.flac"),
            vec![],
            no_cancel(),
        );
        // exe 不存在 → MissingExecutable / CD_ENCODER_MISSING。
        let encoder = build(
            FakeRunner::new().with_spawn_error(RunnerError::SpawnFailed {
                message: "not found".to_string(),
                kind: ErrorKind::NotFound,
            }),
        );
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::MissingExecutable);
        assert_eq!(error.code(), "CD_ENCODER_MISSING");
        // 其它 spawn 失败 → CD_ENCODER_SPAWN_FAILED。
        let encoder = build(
            FakeRunner::new().with_spawn_error(RunnerError::SpawnFailed {
                message: "denied".to_string(),
                kind: ErrorKind::PermissionDenied,
            }),
        );
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::SpawnFailed);
        // IO 错误 → CD_ENCODE_IO_ERROR。
        let encoder = build(FakeRunner::new().with_spawn_error(RunnerError::Io {
            operation: "写入 flac stdin",
            message: "broken".to_string(),
        }));
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::Io);
        assert!(error.to_string().contains("CD_ENCODE_IO_ERROR"));
        // 运行器取消 → Cancelled。
        let encoder = build(FakeRunner::new().with_spawn_error(RunnerError::Cancelled));
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert!(error.is_cancelled());
        assert_eq!(error.code(), "CD_ENCODE_CANCELLED");
    }

    #[test]
    fn whole_image_rejects_empty_external_cue_before_spawning() {
        let dir = TestDir::new("whole-empty-cue");
        let toc = plain_toc();
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), FakeRunner::new());
        let pcm = pcm_for_frames(45_000);
        let request = whole_request(
            &toc,
            &pcm,
            "   \n",
            dir.join("album.flac"),
            vec![],
            no_cancel(),
        );
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::InvalidCuesheet);
        assert!(error.message.contains("完整外部 CUE"));
        assert!(encoder.runner.invocations().is_empty());
        // 内部 CUE（--cuesheet）由 TOC 生成、完整 CUE 是 CUESHEET 标签；两者缺一不可。
        assert!(!dir.join("album.flac").exists());
    }

    #[test]
    fn whole_image_exit_zero_without_output_is_rejected() {
        let dir = TestDir::new("whole-no-output");
        let toc = plain_toc();
        let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
        let runner = FakeRunner::new().with_default(FakeResponse {
            success: true,
            exit_code: Some(0),
            stderr: String::new(),
            create_output: false,
            error: None,
        });
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), runner);
        let pcm = pcm_for_frames(45_000);
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            dir.join("album.flac"),
            vec![],
            no_cancel(),
        );
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::ProcessFailed);
        assert!(error.message.contains("产物不存在"));
    }

    #[test]
    fn whole_image_cancel_before_start_does_not_spawn() {
        let dir = TestDir::new("whole-cancel");
        let toc = plain_toc();
        let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), FakeRunner::new());
        let cancel = || true;
        let pcm = pcm_for_frames(45_000);
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            dir.join("album.flac"),
            vec![],
            &cancel,
        );
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert!(error.is_cancelled());
        assert!(encoder.runner.invocations().is_empty());
        assert!(!dir.join("album.flac").exists());
    }

    #[test]
    fn whole_image_verify_output_runs_flac_test_and_cleans_on_failure() {
        // 成功：编码 + flac -t 两次调用，产物保留。
        let dir = TestDir::new("whole-verify");
        let toc = plain_toc();
        let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
        let encoder = XiphFlacEncoder::with_runner(
            sample_config(&dir).with_verify_output(true),
            FakeRunner::new(),
        );
        let pcm = pcm_for_frames(45_000);
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            dir.join("album.flac"),
            vec![],
            no_cancel(),
        );
        encoder.encode_whole_image(&request, &mut |_| {}).unwrap();
        let invocations = encoder.runner.invocations();
        assert_eq!(invocations.len(), 2, "编码 + flac -t 复检两次调用");
        assert_eq!(invocations[1].args[0], "-t");
        assert_eq!(invocations[1].args[1], "--totally-silent");
        assert_eq!(
            invocations[1].args[2], "--",
            "复检必须在输入路径前传 --（防止 - 开头文件名被当成选项）"
        );
        assert_eq!(
            invocations[1].args[3],
            dir.join("album.flac").display().to_string()
        );
        assert!(invocations[1].stdin.is_empty());
        assert!(dir.join("album.flac").is_file());

        // 复检失败：VerifyFailed，且删除产物。
        let dir = TestDir::new("whole-verify-fail");
        let encoder = XiphFlacEncoder::with_runner(
            sample_config(&dir).with_verify_output(true),
            FakeRunner::new()
                .with_verify_response(FakeResponse::failure("FAILED: verify mismatch")),
        );
        let output = dir.join("album.flac");
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            output.clone(),
            vec![],
            no_cancel(),
        );
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::VerifyFailed);
        assert!(!output.exists(), "复检失败的产物必须删除");
    }

    #[test]
    fn verify_product_does_not_misread_error_in_file_name_as_flac_failure() {
        let dir = TestDir::new("whole-verify-error-name");
        let toc = plain_toc();
        let file_name = "Trial and Error.flac";
        let external_cue = full_cue(&toc, file_name, HtoaStatus::NotCandidate);
        let output = dir.join(file_name);
        // stderr 里只是文件名含 "Error"（普通告警），退出码 0 → 不得判失败。
        let runner = FakeRunner::new().with_verify_response(FakeResponse {
            success: true,
            exit_code: Some(0),
            stderr: format!("{file_name}: WARNING: album title contains Error"),
            create_output: true,
            error: None,
        });
        let encoder = XiphFlacEncoder::with_runner(
            sample_config(&dir).with_verify_output(true),
            runner,
        );
        let pcm = pcm_for_frames(45_000);
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            output.clone(),
            vec![],
            no_cancel(),
        );
        encoder
            .encode_whole_image(&request, &mut |_| {})
            .expect("退出码 0 且只有文件名含 error 时不得误报复检失败");
        assert!(output.is_file());

        // 非 0 退出时也只按 flac 诊断行分类：路径里的 "Trial and Error" 不能让
        // 普通失败被误分类为校验失败。
        let output = RunnerOutput {
            success: false,
            exit_code: Some(1),
            stderr: "ERROR: cannot open Trial and Error.flac\n".to_string(),
        };
        assert_eq!(
            classify_process_failure("Trial and Error.flac", &output).kind,
            EncodeErrorKind::ProcessFailed
        );
        let output = RunnerOutput {
            success: false,
            exit_code: Some(1),
            stderr: "ERROR: Trial and Error.flac: failed verification\n".to_string(),
        };
        assert_eq!(
            classify_process_failure("Trial and Error.flac", &output).kind,
            EncodeErrorKind::VerifyFailed
        );
    }

    #[test]
    fn genre_is_emitted_as_vorbis_comment() {
        let dir = TestDir::new("whole-genre");
        let toc = plain_toc();
        let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), FakeRunner::new());
        let tags = AlbumTags {
            album: Some("Silent Alarm".to_string()),
            genre: Some("  Indie Rock  ".to_string()),
            ..AlbumTags::default()
        };
        let pcm = pcm_for_frames(45_000);
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            dir.join("album.flac"),
            tags.to_tags(),
            no_cancel(),
        );
        encoder.encode_whole_image(&request, &mut |_| {}).unwrap();
        let recorded = &encoder.runner.invocations()[0];
        assert_eq!(recorded.tag_argument("GENRE").as_deref(), Some("Indie Rock"));
    }

    // ─── 分轨编码 ───────────────────────────────────────────────────────

    fn split_tracks<'a>(dir: &Path, pcm: &'a [u8]) -> Vec<TrackEncodeSource<'a>> {
        vec![
            TrackEncodeSource::audio(
                dir,
                1,
                "Like Eating Glass",
                &pcm[..15_000 * BYTES_PER_SECTOR as usize],
                vec![
                    Tag::new("TITLE", "Like Eating Glass"),
                    Tag::new("TRACKNUMBER", "01"),
                    Tag::new("ALBUM", "Silent Alarm"),
                ],
            ),
            TrackEncodeSource::audio(
                dir,
                2,
                "Helicopter",
                &pcm[15_000 * BYTES_PER_SECTOR as usize..30_000 * BYTES_PER_SECTOR as usize],
                vec![
                    Tag::new("TITLE", "Helicopter"),
                    Tag::new("TRACKNUMBER", "02"),
                    Tag::new("ARTIST", "久保田利伸"),
                ],
            ),
            TrackEncodeSource::audio(
                dir,
                3,
                "Positive Tension",
                &pcm[30_000 * BYTES_PER_SECTOR as usize..],
                vec![
                    Tag::new("TITLE", "Positive Tension"),
                    Tag::new("TRACKNUMBER", "03"),
                ],
            ),
        ]
    }

    #[test]
    fn split_tracks_encode_with_parallel_workers_and_pcm_slices() {
        let dir = TestDir::new("split");
        let pcm = pcm_for_frames(45_000);
        let tracks = split_tracks(dir.path(), &pcm);
        let runner = FakeRunner::new().with_overlap_gate(2);
        let config = sample_config(&dir).with_parallel_jobs(2);
        let encoder = XiphFlacEncoder::with_runner(config, runner);
        let request = SplitTracksEncodeRequest::new(tracks, no_cancel());
        let mut progress = Vec::new();
        let outcome = encoder
            .encode_tracks(&request, &mut |event| progress.push(event))
            .unwrap();
        assert_eq!(outcome.files.len(), 3);
        assert_eq!(progress.len(), 3);
        assert_eq!(progress.last().unwrap().completed, 3);
        assert_eq!(progress.last().unwrap().total, 3);
        // 输出文件存在且文件名正确。
        for (number, title) in [
            (1u8, "Like Eating Glass"),
            (2, "Helicopter"),
            (3, "Positive Tension"),
        ] {
            assert!(dir.join(&track_file_name(number, title)).is_file());
        }
        // 每个进程收到的 stdin 必须是对应轨的 PCM 切片。
        let invocations = encoder.runner.invocations();
        assert_eq!(invocations.len(), 3);
        let mut by_label: std::collections::HashMap<String, &Recorded> =
            std::collections::HashMap::new();
        for invocation in &invocations {
            by_label.insert(invocation.label.clone(), invocation);
        }
        assert_eq!(
            by_label[&track_file_name(1, "Like Eating Glass")].stdin,
            pcm[..15_000 * BYTES_PER_SECTOR as usize]
        );
        assert_eq!(
            by_label[&track_file_name(2, "Helicopter")].stdin,
            pcm[15_000 * BYTES_PER_SECTOR as usize..30_000 * BYTES_PER_SECTOR as usize]
        );
        assert_eq!(
            by_label[&track_file_name(3, "Positive Tension")].stdin,
            pcm[30_000 * BYTES_PER_SECTOR as usize..]
        );
        // 每轨参数：--input-size = 该轨 PCM 字节数；--verify/--silent/raw 参数齐全。
        let first = by_label[&track_file_name(1, "Like Eating Glass")];
        assert_eq!(
            first.arg_value("input-size").as_deref(),
            Some((15_000 * BYTES_PER_SECTOR as usize).to_string().as_str())
        );
        assert!(first.has_arg("--verify"));
        assert!(first.has_arg("--no-utf8-convert"));
        assert!(!first.args.iter().any(|arg| arg.starts_with("--cuesheet=")));
        assert!(
            !encoder.runner.inner.lock().unwrap().overlap_timed_out,
            "并发汇合超时：2 个 worker 未能同时进入 runner"
        );
        assert_eq!(encoder.runner.max_active(), 2);
    }

    #[test]
    fn split_tracks_htoa_job_uses_tracknumber_00_and_file_name() {
        let dir = TestDir::new("split-htoa");
        let album = AlbumTags {
            album: Some("HTOA Album".to_string()),
            album_artist: Some("久保田利伸".to_string()),
            ..AlbumTags::default()
        };
        let htoa_pcm = pcm_for_frames(200);
        let audio_pcm = pcm_for_frames(19_800);
        let tracks = vec![
            TrackEncodeSource::htoa(dir.path(), &htoa_pcm, htoa_tags(&album)),
            TrackEncodeSource::audio(
                dir.path(),
                1,
                "Track One",
                &audio_pcm,
                TrackTags {
                    album: album.clone(),
                    title: Some("Track One".to_string()),
                    number: Some(1),
                    total: Some(2),
                    ..TrackTags::default()
                }
                .to_tags(),
            ),
        ];
        let runner = FakeRunner::new();
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), runner);
        let request = SplitTracksEncodeRequest::new(tracks, no_cancel());
        let outcome = encoder.encode_tracks(&request, &mut |_| {}).unwrap();
        assert_eq!(outcome.files.len(), 2);
        assert!(outcome.files[0].is_htoa);
        assert_eq!(outcome.files[0].track_number, None);
        assert_eq!(outcome.files[0].output_path, dir.join("00 - HTOA.flac"));
        assert!(outcome.files[1].output_path.is_file());
        assert!(dir.join("00 - HTOA.flac").is_file());
        let invocations = encoder.runner.invocations();
        let htoa = invocations
            .iter()
            .find(|invocation| invocation.label == "00 - HTOA.flac")
            .unwrap();
        assert_eq!(htoa.tag_argument("TRACKNUMBER").as_deref(), Some("00"));
        assert_eq!(htoa.tag_argument("TITLE").as_deref(), Some(HTOA_TITLE));
        assert!(htoa.tag_argument("MUSICBRAINZ_TRACKID").is_none());
        assert_eq!(
            htoa.arg_value("input-size").as_deref(),
            Some(htoa_pcm.len().to_string().as_str())
        );
        // 中文 ARTIST 走 --tag-from-file（UTF-8 原文）。
        let artist_temp = htoa
            .temp_files
            .iter()
            .find(|(_, contents)| contents == "久保田利伸")
            .expect("HTOA 标签临时文件应含 UTF-8 中文");
        assert!(!artist_temp.0.exists(), "临时标签文件应已清理");
    }

    #[test]
    fn split_tracks_failure_cleans_all_outputs_and_reports_kind() {
        let dir = TestDir::new("split-fail");
        let pcm = pcm_for_frames(45_000);
        let tracks = split_tracks(dir.path(), &pcm);
        let failing_label = track_file_name(2, "Helicopter");
        let runner = FakeRunner::new().with_script(
            &failing_label,
            FakeResponse::failure("ERROR: invalid cuesheet"),
        );
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), runner);
        let request = SplitTracksEncodeRequest::new(tracks, no_cancel());
        let error = encoder.encode_tracks(&request, &mut |_| {}).unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::InvalidCuesheet);
        assert_eq!(error.label.as_deref(), Some(failing_label.as_str()));
        // 失败时整个分轨任务不保留任何产物（含已完成的轨）。
        for name in [
            track_file_name(1, "Like Eating Glass"),
            track_file_name(2, "Helicopter"),
            track_file_name(3, "Positive Tension"),
        ] {
            assert!(!dir.join(&name).exists(), "{name} 应被清理");
        }
    }

    #[test]
    fn split_tracks_cancel_midway_kills_and_cleans() {
        let dir = TestDir::new("split-cancel");
        let pcm = pcm_for_frames(45_000);
        let tracks = split_tracks(dir.path(), &pcm);
        let cancel_flag = AtomicBool::new(false);
        // fake runner 在第二次调用时返回「取消」，模拟运行中被 kill。
        let runner = FakeRunner::new().with_script(
            &track_file_name(3, "Positive Tension"),
            FakeResponse {
                success: false,
                exit_code: Some(1),
                stderr: String::new(),
                create_output: true,
                error: Some(RunnerError::Cancelled),
            },
        );
        let config = sample_config(&dir).with_parallel_jobs(2);
        let encoder = XiphFlacEncoder::with_runner(config, runner);
        let cancel = || cancel_flag.load(Ordering::Relaxed);
        let request = SplitTracksEncodeRequest::new(tracks, &cancel);
        let error = encoder.encode_tracks(&request, &mut |_| {
            cancel_flag.store(true, Ordering::Relaxed);
        });
        // 进度回调在协程线程把取消置位；无论命中哪一轨都必须是 Cancelled 或
        // 「前序失败」二选一？——取消优先：runner 返回 Cancelled → 错误为 Cancelled。
        let error = error.unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::Cancelled);
        for name in [
            track_file_name(1, "Like Eating Glass"),
            track_file_name(2, "Helicopter"),
            track_file_name(3, "Positive Tension"),
        ] {
            assert!(!dir.join(&name).exists(), "{name} 应被清理");
        }
    }

    #[test]
    fn split_tracks_fast_workers_do_not_lose_results() {
        // 8 轨全部瞬时完成（无 sleep）：旧实现用 `finished` 计数判定「worker 都退出了」
        // 就 break，会丢掉仍缓冲在通道里的结果 —— 即使全部成功也会被误判失败并
        // 删光产物。新实现必须读到 channel 断开才结束，结果一个都不能少。
        let dir = TestDir::new("split-fast");
        let track_frames: u32 = 400;
        let pcm = pcm_for_frames(track_frames * 8);
        let mut tracks = Vec::new();
        for number in 1u8..=8 {
            let slice = (number as usize - 1) * track_frames as usize * BYTES_PER_SECTOR as usize;
            let end = number as usize * track_frames as usize * BYTES_PER_SECTOR as usize;
            tracks.push(TrackEncodeSource::audio(
                dir.path(),
                number,
                &format!("Track {number}"),
                &pcm[slice..end],
                vec![Tag::new("TRACKNUMBER", format!("{number:02}"))],
            ));
        }
        let config = sample_config(&dir).with_parallel_jobs(4);
        let encoder = XiphFlacEncoder::with_runner(config, FakeRunner::new());
        let request = SplitTracksEncodeRequest::new(tracks, no_cancel());
        let mut progress = Vec::new();
        let outcome = encoder
            .encode_tracks(&request, &mut |event| progress.push(event))
            .expect("全部成功不得因丢消息被误判失败");
        assert_eq!(
            outcome.files.len(),
            8,
            "每个 worker 结果都必须投递且只投递一次"
        );
        assert_eq!(progress.len(), 8);
        assert_eq!(progress.last().unwrap().completed, 8);
        for file in &outcome.files {
            assert!(
                file.output_path.is_file(),
                "成功产物不得被误删：{}",
                file.output_path.display()
            );
        }
        assert_eq!(encoder.runner.invocations().len(), 8);
    }

    #[test]
    fn split_tracks_worker_panic_is_reported_without_deadlock() {
        use std::sync::mpsc as std_mpsc;

        // 旧实现：worker panic 后 `finished` 永不递增 + 协调线程持有 sender，主线程
        // 在 `recv_timeout` 循环里永久自旋死锁。用看门狗线程断言 20s 内返回，且 panic
        // 被捕获为统一错误、全部产物被清理。
        let (sender, receiver) = std_mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            let dir = TestDir::new("split-panic");
            let pcm = pcm_for_frames(30_000);
            let tracks = vec![
                TrackEncodeSource::audio(
                    dir.path(),
                    1,
                    "One",
                    &pcm[..10_000 * BYTES_PER_SECTOR as usize],
                    vec![Tag::new("TRACKNUMBER", "01")],
                ),
                TrackEncodeSource::audio(
                    dir.path(),
                    2,
                    "Two",
                    &pcm[10_000 * BYTES_PER_SECTOR as usize..20_000 * BYTES_PER_SECTOR as usize],
                    vec![Tag::new("TRACKNUMBER", "02")],
                ),
                TrackEncodeSource::audio(
                    dir.path(),
                    3,
                    "Three",
                    &pcm[20_000 * BYTES_PER_SECTOR as usize..],
                    vec![Tag::new("TRACKNUMBER", "03")],
                ),
            ];
            let panic_label = track_file_name(2, "Two");
            let config = sample_config(&dir).with_parallel_jobs(2);
            let encoder = XiphFlacEncoder::with_runner(
                config,
                FakeRunner::new()
                    .with_delay(Duration::from_millis(5))
                    .with_panic(&panic_label),
            );
            let request = SplitTracksEncodeRequest::new(tracks, no_cancel());
            let error = match encoder.encode_tracks(&request, &mut |_| {}) {
                Ok(_) => {
                    let _ = sender.send(Err("worker panic 后应返回错误".to_string()));
                    return;
                }
                Err(error) => error,
            };
            let mut problems = Vec::new();
            if error.kind != EncodeErrorKind::ProcessFailed {
                problems.push(format!(
                    "panic 应上报为 ProcessFailed，实际 {:?}",
                    error.kind
                ));
            }
            if error.label.as_deref() != Some(panic_label.as_str()) {
                problems.push(format!("错误应带 panic 轨 label，实际 {:?}", error.label));
            }
            if !error.message.contains("panic") {
                problems.push(format!("错误文案应说明 panic：{}", error.message));
            }
            for (number, title) in [(1u8, "One"), (2, "Two"), (3, "Three")] {
                let path = dir.join(&track_file_name(number, title));
                if path.exists() {
                    problems.push(format!("失败后产物必须清理：{}", path.display()));
                }
            }
            let _ = sender.send(if problems.is_empty() {
                Ok(())
            } else {
                Err(problems.join("；"))
            });
        });
        match receiver.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(())) => {}
            Ok(Err(problem)) => panic!("{problem}"),
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                panic!("worker 线程异常退出（panic 未被捕获/上报）")
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                panic!("encode_tracks 在 worker panic 后死锁（20s 未返回）")
            }
        }
        let _ = watchdog.join();
    }

    #[cfg(windows)]
    #[test]
    fn split_tracks_rejects_case_insensitive_duplicate_output_paths() {
        // NTFS 大小写不敏感：仅大小写不同的两个输出路径是同一个文件，两个 worker
        // 并发写会互相覆盖，必须在预校验阶段拒绝。
        let dir = TestDir::new("split-case");
        let pcm = pcm_for_frames(10);
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), FakeRunner::new());
        let mut first = TrackEncodeSource::audio(dir.path(), 1, "Case", &pcm, vec![]);
        let mut second = TrackEncodeSource::audio(dir.path(), 2, "CASE", &pcm, vec![]);
        first.output_path = dir.join("01 - Case.flac");
        second.output_path = dir.join("01 - CASE.flac");
        let request = SplitTracksEncodeRequest::new(vec![first, second], no_cancel());
        let error = encoder.encode_tracks(&request, &mut |_| {}).unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::InvalidConfig);
        assert!(error.message.contains("路径重复"), "{}", error.message);
        assert!(encoder.runner.invocations().is_empty());
    }

    #[test]
    fn split_tracks_empty_or_duplicate_requests_are_rejected() {
        let dir = TestDir::new("split-invalid");
        let pcm = pcm_for_frames(10);
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), FakeRunner::new());
        let request = SplitTracksEncodeRequest::new(vec![], no_cancel());
        assert_eq!(
            encoder
                .encode_tracks(&request, &mut |_| {})
                .unwrap_err()
                .kind,
            EncodeErrorKind::InvalidConfig
        );
        let tracks = vec![
            TrackEncodeSource::audio(dir.path(), 1, "A", &pcm, vec![]),
            TrackEncodeSource::audio(dir.path(), 1, "B", &pcm, vec![]),
        ];
        let request = SplitTracksEncodeRequest::new(tracks, no_cancel());
        assert_eq!(
            encoder
                .encode_tracks(&request, &mut |_| {})
                .unwrap_err()
                .kind,
            EncodeErrorKind::InvalidConfig
        );
        // 非法标签：启动进程前失败。
        let tracks = vec![TrackEncodeSource::audio(
            dir.path(),
            1,
            "A",
            &pcm,
            vec![Tag::new("bad name", "x")],
        )];
        let request = SplitTracksEncodeRequest::new(tracks, no_cancel());
        assert_eq!(
            encoder
                .encode_tracks(&request, &mut |_| {})
                .unwrap_err()
                .kind,
            EncodeErrorKind::InvalidTags
        );
        assert!(encoder.runner.invocations().is_empty());
    }

    #[test]
    fn config_validation_and_job_clamping() {
        assert_eq!(
            FlacEncoderConfig::new("flac.exe")
                .with_compression_level(9)
                .validate()
                .unwrap_err()
                .kind,
            EncodeErrorKind::InvalidConfig
        );
        let config = FlacEncoderConfig::new("flac.exe").with_parallel_jobs(1);
        assert_eq!(config.effective_parallel_jobs(), MIN_PARALLEL_JOBS);
        let config = FlacEncoderConfig::new("flac.exe").with_parallel_jobs(9);
        assert_eq!(config.effective_parallel_jobs(), MAX_PARALLEL_JOBS);
        let config = FlacEncoderConfig::new("flac.exe").with_parallel_jobs(3);
        assert_eq!(config.effective_parallel_jobs(), 3);
        assert_eq!(DEFAULT_COMPRESSION_LEVEL, 5);
        assert_eq!(MAX_COMPRESSION_LEVEL, 8);
    }

    // ─── 运行器底层纯函数 ───────────────────────────────────────────────

    /// 测试用写管道：记录写入内容，可注入取消/BrokenPipe。
    struct FakePipe {
        written: Vec<u8>,
        fail_after: Option<usize>,
    }

    impl Write for FakePipe {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Some(limit) = self.fail_after {
                if self.written.len() >= limit {
                    return Err(std::io::Error::new(ErrorKind::BrokenPipe, "closed"));
                }
            }
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_pcm_chunks_and_checks_cancel() {
        let pcm = vec![0x11u8; PCM_WRITE_CHUNK_BYTES + 10];
        let mut pipe = FakePipe {
            written: Vec::new(),
            fail_after: None,
        };
        write_pcm(&mut pipe, &pcm, no_cancel()).unwrap();
        assert_eq!(pipe.written, pcm);
        // 取消检查次数 = 2 块 + 收尾 1 次。
        let checks = AtomicUsize::new(0);
        let mut pipe = FakePipe {
            written: Vec::new(),
            fail_after: None,
        };
        write_pcm(&mut pipe, &pcm, &|| {
            checks.fetch_add(1, Ordering::Relaxed);
            false
        })
        .unwrap();
        assert_eq!(checks.load(Ordering::Relaxed), 3);
        // 写前已取消：一块都不写。
        let mut pipe = FakePipe {
            written: Vec::new(),
            fail_after: None,
        };
        assert_eq!(
            write_pcm(&mut pipe, &pcm, &|| true),
            Err(WritePcmError::Cancelled)
        );
        assert!(pipe.written.is_empty());
        // BrokenPipe 识别（子进程提前退出）。
        let mut pipe = FakePipe {
            written: Vec::new(),
            fail_after: Some(0),
        };
        assert_eq!(
            write_pcm(&mut pipe, &pcm, no_cancel()),
            Err(WritePcmError::BrokenPipe)
        );
    }

    #[test]
    fn stderr_tail_is_bounded_and_truncated() {
        assert_eq!(tail_option(""), None);
        assert_eq!(tail_option("  \n\n "), None);
        // 超过 4 行：只保留最后 4 行；最后一行超长 → 截断 + 省略号。
        let long = "x".repeat(MESSAGE_LINE_LIMIT + 50);
        let tail = tail_option(&format!("a\nb\nc\nd\ne\n{long}")).unwrap();
        let lines: Vec<&str> = tail.lines().collect();
        assert_eq!(lines.len(), STDERR_TAIL_LINES);
        assert!(tail.ends_with('…'), "{tail}");
        let short = tail_option("ERROR: one\nERROR: two\n").unwrap();
        assert_eq!(short, "ERROR: one\nERROR: two");
    }

    #[test]
    fn error_display_contains_stable_code_and_label() {
        let error = EncodeError::new(EncodeErrorKind::DiskFull, "磁盘满了")
            .with_label("01 - x.flac")
            .with_process(Some(1), Some("No space left".to_string()));
        let text = error.to_string();
        assert!(text.contains("CD_ENCODE_DISK_FULL"), "{text}");
        assert!(text.contains("01 - x.flac"), "{text}");
        assert!(text.contains("flac 退出码 1"), "{text}");
        assert!(text.contains("No space left"), "{text}");
        assert_eq!(EncodeErrorKind::Cancelled.code(), "CD_ENCODE_CANCELLED");
        assert_eq!(
            EncodeErrorKind::MissingExecutable.code(),
            "CD_ENCODER_MISSING"
        );
        let _: &dyn std::error::Error = &error;
    }

    #[test]
    fn encoder_is_object_safe_and_registered_in_trait_objects() {
        let dir = TestDir::new("trait-object");
        let encoder: Box<dyn FlacEncoder> = Box::new(XiphFlacEncoder::with_runner(
            sample_config(&dir),
            FakeRunner::new(),
        ));
        // 用真实 trait 方法跑一次整轨，确认对象安全调用路径可用。
        let toc = plain_toc();
        let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
        let pcm = pcm_for_frames(45_000);
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            dir.join("album.flac"),
            vec![],
            no_cancel(),
        );
        assert_eq!(
            encoder
                .encode_whole_image(&request, &mut |_| {})
                .unwrap()
                .len(),
            1
        );
    }
    #[test]
    fn whole_image_runner_error_cleans_partial_output() {
        for runner_error in [
            RunnerError::Cancelled,
            RunnerError::Io {
                operation: "写入 flac stdin",
                message: "broken pipe".to_string(),
            },
        ] {
            let dir = TestDir::new("whole-runner-cleanup");
            let toc = plain_toc();
            let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
            let output = dir.join("album.flac");
            // FakeRunner 先创建产物文件、再返回运行器错误：模拟「flac 已写半成品后被 kill」。
            let runner = FakeRunner::new().with_default(FakeResponse {
                success: false,
                exit_code: None,
                stderr: String::new(),
                create_output: true,
                error: Some(runner_error),
            });
            let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), runner);
            let pcm = pcm_for_frames(45_000);
            let request = whole_request(
                &toc,
                &pcm,
                &external_cue,
                output.clone(),
                vec![],
                no_cancel(),
            );
            let error = encoder
                .encode_whole_image(&request, &mut |_| {})
                .unwrap_err();
            assert!(
                error.is_cancelled() || error.kind == EncodeErrorKind::Io,
                "{:?}",
                error.kind
            );
            assert!(
                !output.exists(),
                "运行器错误后不得保留半成品：{}",
                output.display()
            );
        }
    }

    #[test]
    fn split_tracks_rejects_duplicate_htoa_and_output_paths() {
        let dir = TestDir::new("split-preflight");
        let pcm = pcm_for_frames(10);
        let htoa_pcm = pcm_for_frames(3);
        let album = AlbumTags::default();
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), FakeRunner::new());
        // 两个 HTOA 源（都会写 `00 - HTOA.flac`）。
        let tracks = vec![
            TrackEncodeSource::htoa(dir.path(), &htoa_pcm, htoa_tags(&album)),
            TrackEncodeSource::htoa(dir.path(), &htoa_pcm, htoa_tags(&album)),
        ];
        let request = SplitTracksEncodeRequest::new(tracks, no_cancel());
        let error = encoder.encode_tracks(&request, &mut |_| {}).unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::InvalidConfig);
        assert!(error.message.contains("HTOA"), "{}", error.message);
        assert!(encoder.runner.invocations().is_empty());
        // 不同轨号但输出路径被调用方拼成同一个 → 拒绝（并发写同一文件会互相覆盖）。
        let mut first = TrackEncodeSource::audio(dir.path(), 1, "Same", &pcm, vec![]);
        let second = TrackEncodeSource::audio(dir.path(), 2, "Other", &pcm, vec![]);
        first.output_path = second.output_path.clone();
        let request = SplitTracksEncodeRequest::new(vec![first, second], no_cancel());
        let error = encoder.encode_tracks(&request, &mut |_| {}).unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::InvalidConfig);
        assert!(error.message.contains("路径重复"), "{}", error.message);
        assert!(encoder.runner.invocations().is_empty());
    }

    #[test]
    fn append_stderr_tail_keeps_the_tail_not_the_head() {
        let mut collected = VecDeque::new();
        for _ in 0..(STDERR_TAIL_LIMIT / 1024 + 1) {
            append_stderr_tail(&mut collected, &[b'a'; 1024]);
        }
        append_stderr_tail(&mut collected, b"ERROR: real failure line");
        assert!(collected.len() <= STDERR_TAIL_LIMIT);
        let tail =
            String::from_utf8_lossy(&collected.iter().copied().collect::<Vec<u8>>()).into_owned();
        assert!(tail.ends_with("ERROR: real failure line"), "{tail}");
        // 头部应已被丢弃：末尾 64 KiB 内不可能还全是最早的 'a'。
        assert!(tail.starts_with('a'));
        assert!(collected.len() >= STDERR_TAIL_LIMIT - 32);
    }

    #[test]
    fn sanitize_file_stem_handles_windows_reserved_device_names() {
        for (title, expected) in [
            ("CON", "_CON"),
            ("con", "_con"),
            ("PRN", "_PRN"),
            ("AUX", "_AUX"),
            ("NUL", "_NUL"),
            ("COM1", "_COM1"),
            ("lpt9", "_lpt9"),
            ("CONIN$", "_CONIN$"),
            // Win32 只看首个 '.' 之前的主干：带点号/扩展名的保留名同样危险。
            ("CON.foo", "_CON.foo"),
            ("NUL.txt", "_NUL.txt"),
            ("aux.tar.gz", "_aux.tar.gz"),
            ("COM1.txt", "_COM1.txt"),
            ("lpt9.bak", "_lpt9.bak"),
            ("CONIN$.txt", "_CONIN$.txt"),
        ] {
            assert_eq!(sanitize_file_stem(title), expected, "title={title}");
        }
        // 非保留名、组合名（CONSOLE / COM10 / NULA / CON. 前缀不完整的别名）保持原样。
        for title in [
            "CONSOLE",
            "COM10",
            "NULA",
            "Composer",
            "CONSOLE.txt",
            "COM1x.txt",
            "PRN2",
        ] {
            assert_eq!(sanitize_file_stem(title), title, "title={title}");
        }
    }

    #[test]
    fn lyrics_tags_are_optional_and_validated() {
        // R107：默认只写 LYRICS；兼容标签/同步标签按开关追加，空值忽略。
        let default = lyrics_tags(
            Some("line one\nline two"),
            false,
            Some("[00:01.00]x"),
            false,
        );
        assert_eq!(default.len(), 1);
        assert_eq!(default[0].name, LYRICS_TAG);
        assert_eq!(default[0].value, "line one\nline two");
        validate_tags(&default).expect("LYRICS 标签合法");

        let with_compat = lyrics_tags(Some("plain"), true, None, false);
        assert_eq!(with_compat.len(), 2);
        assert_eq!(with_compat[1].name, UNSYNCED_LYRICS_TAG);

        let with_synced = lyrics_tags(Some("plain"), false, Some("[00:01.00]line"), true);
        assert_eq!(with_synced.len(), 2);
        assert_eq!(with_synced[1].name, SYNCED_LYRICS_TAG);
        assert!(with_synced[1].value.contains("[00:01.00]"));

        assert!(lyrics_tags(Some("   "), true, Some(""), true).is_empty());
        assert!(lyrics_tags(None, false, None, false).is_empty());
    }

    #[test]
    fn tag_arguments_route_newlines_and_non_ascii_to_files() {
        let dir = TestDir::new("tag-args");
        let mut temps = TempFileSet::new();
        let tags = vec![
            Tag::new("ALBUM", "Plain ASCII"),
            Tag::new("TITLE", "line1\nline2"),
            Tag::new("ARTIST", "久保田利伸"),
        ];
        let args = tag_arguments(&tags, &dir.join("album.flac"), &mut temps).unwrap();
        assert!(args.iter().any(|arg| arg == "--tag=ALBUM=Plain ASCII"));
        let from_file: Vec<&String> = args
            .iter()
            .filter(|arg| arg.starts_with("--tag-from-file="))
            .collect();
        assert_eq!(from_file.len(), 2, "{args:?}");
        assert!(
            from_file
                .iter()
                .any(|arg| arg.starts_with("--tag-from-file=TITLE="))
        );
        assert!(
            from_file
                .iter()
                .any(|arg| arg.starts_with("--tag-from-file=ARTIST="))
        );
        // 临时文件内容为 UTF-8 原文（换行保留）。
        let title_path = from_file
            .iter()
            .find(|arg| arg.starts_with("--tag-from-file=TITLE="))
            .and_then(|arg| arg.rsplit_once('=').map(|(_, path)| PathBuf::from(path)))
            .expect("TITLE 临时文件路径");
        assert_eq!(fs::read_to_string(title_path).unwrap(), "line1\nline2");
    }

    #[test]
    fn whole_image_rejects_cuesheet_tag_duplicate() {
        let dir = TestDir::new("whole-cuesheet-tag");
        let toc = plain_toc();
        let external_cue = full_cue(&toc, "album.flac", HtoaStatus::NotCandidate);
        let encoder = XiphFlacEncoder::with_runner(sample_config(&dir), FakeRunner::new());
        let pcm = pcm_for_frames(45_000);
        let request = whole_request(
            &toc,
            &pcm,
            &external_cue,
            dir.join("album.flac"),
            vec![Tag::new("CUESHEET", "should conflict")],
            no_cancel(),
        );
        let error = encoder
            .encode_whole_image(&request, &mut |_| {})
            .unwrap_err();
        assert_eq!(error.kind, EncodeErrorKind::InvalidTags);
        assert!(encoder.runner.invocations().is_empty());
    }
}
