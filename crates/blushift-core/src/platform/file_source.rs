//! Offline file source: `iso:` / `file:` parsing, structural probe and MakeMKV export plan.
//!
//! Hard boundaries:
//! - **No physical drive access** (`dev:` / `disc:` are explicitly rejected);
//! - **No decryption**: only the presence of `AACS`/`BDSVM` is reported; ISO encryption
//!   state cannot be determined offline and is reported as a warning;
//! - **No network, no external tool execution** during the probe; export only builds a plan
//!   ([`plan_export`]), execution is an explicit CLI action;
//! - **Pure `std`**: can be compiled for Linux targets without any GUI dependency.
//!
//! Compatibility notes (same as the Windows headless path):
//! - `probe` only accepts `iso:` / `file:`;
//! - `--mode backup` returns "unsupported" (exit code 7) for `iso:`/`file:` sources because
//!   MakeMKV `backup` only accepts `disc:` sources;
//! - MakeMKV switch order: `-r --messages=-stdout --progress=-same --noscan --cache=...
//!   --minlength=... mkv <source> <title> <outdir>` (switches must precede the verb).

use std::borrow::Cow;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use super::tools::ToolLocation;

/// ISO logical sector size (2048 bytes for both ISO9660 and UDF).
pub const ISO_SECTOR_BYTES: u64 = 2048;
/// Directory scan limit (protects the CLI against pathological directories).
const MAX_SCAN_ENTRIES: usize = 5000;
/// Maximum playlist names listed in the probe JSON.
const MAX_LISTED_PLAYLISTS: usize = 50;
/// ISO directory read limit (bytes); enough for normal root directory entries.
pub const MAX_ISO_DIR_BYTES: u64 = 64 * 1024;
/// MakeMKV default minimum title length (seconds); matches the Windows headless default.
///
/// `--minlength=0` must be passed explicitly: MakeMKV itself defaults to 120 seconds and
/// would silently skip short/extras titles (`MSG:3025`), making both platforms diverge.
pub const DEFAULT_MINLENGTH_SECONDS: u32 = 0;
/// `--cache` allowed range (aligned with the MakeMKV CLI layer).
pub const CACHE_MB_MIN: u32 = 1;
pub const CACHE_MB_MAX: u32 = 4096;

/// Display placeholder for a preview without MakeMKV.
pub const UNRESOLVED_MAKEMKV_PROGRAM: &str = "<makemkvcon>";

// ---------------------------------------------------------------------------
// Source parsing
// ---------------------------------------------------------------------------

/// Source kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// `iso:<absolute path>` (single image file).
    Iso,
    /// `file:<absolute path>` (dumped BDMV / VIDEO_TS / PS3 directory tree).
    Directory,
}

impl SourceKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::Iso => "iso",
            Self::Directory => "file",
        }
    }
}

/// Parsed source description (syntax level; existence/type checked by [`probe_source`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpec {
    pub kind: SourceKind,
    /// Normalised absolute path (keeps the user's spelling, no `canonicalize`, so symlinks
    /// are not resolved).
    pub path: PathBuf,
    /// Source string handed to MakeMKV (`iso:<abs>` / `file:<abs>`).
    pub makemkv_source: String,
}

/// Source parse/validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    /// Empty source.
    Empty,
    /// Unknown prefix (only `iso:` / `file:` are supported).
    UnknownPrefix(String),
    /// The path after `iso:` / `file:` is not absolute.
    NotAbsolute(String),
    /// `dev:` / `disc:`: physical drives are not supported by the offline layer.
    DevUnsupported,
    /// Path does not exist.
    NotFound(PathBuf),
    /// Wrong path type (`iso:` given a directory / `file:` given a file).
    WrongType {
        path: PathBuf,
        expected: &'static str,
    },
    /// Metadata/image read failed.
    Io { path: PathBuf, message: String },
}

impl SourceError {
    /// Stable error code (CLI JSON / test assertions).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Empty => "SOURCE_EMPTY",
            Self::UnknownPrefix(_) => "SOURCE_UNKNOWN_PREFIX",
            Self::NotAbsolute(_) => "SOURCE_NOT_ABSOLUTE",
            Self::DevUnsupported => "SOURCE_DEV_UNSUPPORTED",
            Self::NotFound(_) => "SOURCE_NOT_FOUND",
            Self::WrongType { .. } => "SOURCE_WRONG_TYPE",
            Self::Io { .. } => "SOURCE_IO",
        }
    }

    /// Process exit code (consistent with the headless CLI contract).
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Empty | Self::UnknownPrefix(_) | Self::NotAbsolute(_) => 2,
            Self::DevUnsupported | Self::NotFound(_) | Self::WrongType { .. } | Self::Io { .. } => {
                3
            }
        }
    }
}

impl fmt::Display for SourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(
                formatter,
                "来源为空：请使用 iso:<绝对路径> 或 file:<绝对路径>"
            ),
            Self::UnknownPrefix(raw) => write!(
                formatter,
                "无法识别的来源 `{raw}`：只支持 iso:<绝对路径> / file:<绝对路径>"
            ),
            Self::NotAbsolute(path) => write!(
                formatter,
                "路径必须是绝对路径（当前：`{path}`）；Linux 上形如 /media/user/disc.iso"
            ),
            Self::DevUnsupported => write!(
                formatter,
                "离线文件源不支持物理光驱来源（dev:/disc:）：请先 dump 为 ISO/目录，\
                 或使用 GUI 版本的物理光驱流程"
            ),
            Self::NotFound(path) => write!(formatter, "来源不存在：{}", path.display()),
            Self::WrongType { path, expected } => {
                write!(
                    formatter,
                    "来源类型不符（期望 {expected}）：{}",
                    path.display()
                )
            }
            Self::Io { path, message } => {
                write!(formatter, "读取来源失败：{}：{message}", path.display())
            }
        }
    }
}

/// Parse an `iso:` / `file:` source string (syntax validation only, no filesystem access).
pub fn parse_source(raw: &str) -> Result<SourceSpec, SourceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SourceError::Empty);
    }
    let Some((prefix, rest)) = trimmed.split_once(':') else {
        return Err(SourceError::UnknownPrefix(trimmed.to_string()));
    };
    let prefix = prefix.trim().to_ascii_lowercase();
    let path_text = rest.trim();
    let kind = match prefix.as_str() {
        "iso" => SourceKind::Iso,
        "file" => SourceKind::Directory,
        "dev" | "disc" => return Err(SourceError::DevUnsupported),
        _ => return Err(SourceError::UnknownPrefix(trimmed.to_string())),
    };
    if path_text.is_empty() {
        return Err(SourceError::NotAbsolute(String::new()));
    }
    if path_text.contains('\0') {
        return Err(SourceError::NotAbsolute(path_text.to_string()));
    }
    let path = PathBuf::from(path_text);
    // Absolute-path checks use the **target OS** semantics (Windows host tests select the
    // matching path spelling).
    if !super::paths::is_absolute_for(super::paths::OsFamily::current(), &path) {
        return Err(SourceError::NotAbsolute(path_text.to_string()));
    }
    let makemkv_source = match kind {
        SourceKind::Iso => format!("iso:{}", path.display()),
        SourceKind::Directory => format!("file:{}", path.display()),
    };
    Ok(SourceSpec {
        kind,
        path,
        makemkv_source,
    })
}

// ---------------------------------------------------------------------------
// Probe
// ---------------------------------------------------------------------------

/// Optical disc structure classification (file names / ISO volume structure only, no
/// playlist content parsing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscStructure {
    /// BDMV directory tree (Blu-ray).
    Bdmv,
    /// VIDEO_TS directory tree (DVD).
    DvdVideoTs,
    /// PS3_GAME directory tree.
    Ps3Game,
    /// ISO9660 root contains `BDMV` (Blu-ray ISO).
    IsoBdmv,
    /// ISO9660 root contains `VIDEO_TS` (DVD ISO).
    IsoDvd,
    /// UDF volume only (no readable ISO9660 root): "likely Blu-ray", not promised.
    IsoUdfLikelyBluRay,
    /// Both ISO9660 and UDF exist, but no BDMV/VIDEO_TS in the root.
    IsoMixed,
    /// ISO9660 exists but no BDMV/VIDEO_TS in the root.
    IsoIso9660Unknown,
    /// Unrecognised ISO/image.
    IsoUnknown,
    /// Plain directory (no BDMV/VIDEO_TS/PS3_GAME).
    PlainDirectory,
}

impl DiscStructure {
    pub fn id(self) -> &'static str {
        match self {
            Self::Bdmv => "bdmv",
            Self::DvdVideoTs => "dvd_video_ts",
            Self::Ps3Game => "ps3_game",
            Self::IsoBdmv => "iso_bdmv",
            Self::IsoDvd => "iso_dvd",
            Self::IsoUdfLikelyBluRay => "iso_udf_likely_bluray",
            Self::IsoMixed => "iso_mixed",
            Self::IsoIso9660Unknown => "iso_iso9660_unknown",
            Self::IsoUnknown => "iso_unknown",
            Self::PlainDirectory => "plain_directory",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Bdmv => "Blu-ray BDMV 目录",
            Self::DvdVideoTs => "DVD VIDEO_TS 目录",
            Self::Ps3Game => "PS3_GAME 目录",
            Self::IsoBdmv => "Blu-ray ISO（ISO9660 根含 BDMV）",
            Self::IsoDvd => "DVD ISO（ISO9660 根含 VIDEO_TS）",
            Self::IsoUdfLikelyBluRay => "疑似 Blu-ray ISO（纯 UDF，未验证）",
            Self::IsoMixed => "ISO9660+UDF 混合镜像（未识别 BDMV/VIDEO_TS）",
            Self::IsoIso9660Unknown => "ISO9660 镜像（未识别 BDMV/VIDEO_TS）",
            Self::IsoUnknown => "未知 ISO/镜像",
            Self::PlainDirectory => "普通目录（未识别光盘结构）",
        }
    }

    /// Whether this is a Blu-ray structure (BDMV or likely-Blu-ray ISO).
    pub fn is_bluray(self) -> bool {
        matches!(self, Self::Bdmv | Self::IsoBdmv | Self::IsoUdfLikelyBluRay)
    }

    /// Whether this is a DVD structure.
    pub fn is_dvd(self) -> bool {
        matches!(self, Self::DvdVideoTs | Self::IsoDvd)
    }
}

/// ISO9660/UDF volume probe result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoVolume {
    /// Sector size (currently fixed at 2048; kept for future non-standard images).
    pub sector_bytes: u64,
    /// Whether an ISO9660 Primary Volume Descriptor exists.
    pub has_iso9660: bool,
    /// Detected UDF volume recognition sequence (`BEA01`/`NSR02`/`NSR03`...).
    pub udf_descriptors: Vec<String>,
    /// ISO9660 volume id (PVD volume identifier, trimmed).
    pub volume_id: Option<String>,
    /// Root directory entries (uppercase, capped).
    pub root_entries: Vec<String>,
}

/// BDMV directory summary (shallow stats; no playlist parsing, no m2ts data reads).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BdmvSummary {
    pub disc_root: PathBuf,
    pub playlist_count: usize,
    pub playlists: Vec<String>,
    pub stream_count: usize,
    pub stream_bytes: u64,
    pub has_index: bool,
    pub has_movie_object: bool,
    pub has_bdjo_dir: bool,
    pub bdjo_count: usize,
    pub has_jar_dir: bool,
    pub jar_files: Vec<String>,
    pub has_backup: bool,
    /// Directory entries exceeded [`MAX_SCAN_ENTRIES`]; statistics are truncated.
    pub truncated: bool,
}

/// DVD VIDEO_TS directory summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DvdSummary {
    pub disc_root: PathBuf,
    pub ifo_count: usize,
    pub vob_count: usize,
    pub vob_bytes: u64,
    pub title_set_count: usize,
    pub truncated: bool,
}

/// PS3_GAME directory summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ps3Summary {
    pub game_root: PathBuf,
    pub has_param_sfo: bool,
    pub has_eboot: bool,
    pub has_usrdir: bool,
}

/// Encryption-related hints (presence only; no decryption).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncryptionHints {
    /// `AACS/` directory exists (Blu-ray AACS).
    pub has_aacs_dir: bool,
    /// `BDSVM/` directory exists (Blu-ray BD+).
    pub has_bdplus_dir: bool,
    pub notes: Vec<String>,
}

/// File source probe result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceProbe {
    pub schema_version: u32,
    pub spec: SourceSpec,
    pub structure: DiscStructure,
    /// Source size: ISO file size; 0 for directories (directory size is meaningless).
    pub size_bytes: u64,
    pub iso: Option<IsoVolume>,
    pub bdmv: Option<BdmvSummary>,
    pub dvd: Option<DvdSummary>,
    pub ps3: Option<Ps3Summary>,
    pub encryption: EncryptionHints,
    pub warnings: Vec<String>,
}

/// Probe (read-only; no drive access, no tool execution, no network).
pub fn probe_source(spec: &SourceSpec) -> Result<SourceProbe, SourceError> {
    match spec.kind {
        SourceKind::Iso => probe_iso(spec),
        SourceKind::Directory => probe_directory(spec),
    }
}

fn io_error(path: &Path, error: io::Error) -> SourceError {
    SourceError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}

fn probe_iso(spec: &SourceSpec) -> Result<SourceProbe, SourceError> {
    if !spec.path.exists() {
        return Err(SourceError::NotFound(spec.path.clone()));
    }
    if !spec.path.is_file() {
        return Err(SourceError::WrongType {
            path: spec.path.clone(),
            expected: "ISO 文件",
        });
    }
    let metadata = std::fs::metadata(&spec.path).map_err(|error| io_error(&spec.path, error))?;
    let iso = inspect_iso(&spec.path)?;
    let structure = classify_iso_volume(&iso);
    let mut warnings = Vec::new();
    if iso.has_iso9660 && !iso.udf_descriptors.is_empty() {
        warnings.push(
            "镜像同时含 ISO9660 与 UDF：DVD 常见 UDF bridge；蓝光为 UDF 2.50，\
             本探针不解析 UDF 目录，请以 makemkvcon info 结果为准"
                .to_string(),
        );
    }
    if !iso.has_iso9660 && !iso.udf_descriptors.is_empty() {
        warnings.push(
            "纯 UDF 镜像：未实现 UDF 目录解析，BDMV/VIDEO_TS 结构未识别（疑似蓝光，未验证）"
                .to_string(),
        );
        warnings.push(
            "ISO 上的 AACS/BD+ 加密状态无法离线判定；若 makemkvcon 报解码错误，\
             请检查 KEYDB/libaacs 或先解密"
                .to_string(),
        );
    }
    if iso.has_iso9660 && iso.root_entries.is_empty() {
        warnings.push("未能读取 ISO9660 根目录条目（镜像过小/非标准布局）".to_string());
    }
    Ok(SourceProbe {
        schema_version: super::PLATFORM_SCHEMA_VERSION,
        spec: spec.clone(),
        structure,
        size_bytes: metadata.len(),
        iso: Some(iso),
        bdmv: None,
        dvd: None,
        ps3: None,
        encryption: EncryptionHints {
            has_aacs_dir: false,
            has_bdplus_dir: false,
            notes: vec!["ISO 加密状态未检测（离线探针不解密）".to_string()],
        },
        warnings,
    })
}

fn probe_directory(spec: &SourceSpec) -> Result<SourceProbe, SourceError> {
    if !spec.path.exists() {
        return Err(SourceError::NotFound(spec.path.clone()));
    }
    if !spec.path.is_dir() {
        return Err(SourceError::WrongType {
            path: spec.path.clone(),
            expected: "BDMV / VIDEO_TS 目录",
        });
    }

    let mut warnings = Vec::new();
    if let Some(disc_root) = bdmv_disc_root(&spec.path) {
        let bdmv = summarize_bdmv(&disc_root, &mut warnings);
        let encryption = encryption_hints(&disc_root);
        return Ok(SourceProbe {
            schema_version: super::PLATFORM_SCHEMA_VERSION,
            spec: spec.clone(),
            structure: DiscStructure::Bdmv,
            size_bytes: 0,
            iso: None,
            bdmv: Some(bdmv),
            dvd: None,
            ps3: None,
            encryption,
            warnings,
        });
    }
    if let Some(disc_root) = dvd_disc_root(&spec.path) {
        let dvd = summarize_dvd(&disc_root, &mut warnings);
        return Ok(SourceProbe {
            schema_version: super::PLATFORM_SCHEMA_VERSION,
            spec: spec.clone(),
            structure: DiscStructure::DvdVideoTs,
            size_bytes: 0,
            iso: None,
            bdmv: None,
            dvd: Some(dvd),
            ps3: None,
            encryption: EncryptionHints::default(),
            warnings,
        });
    }
    if let Some(game_root) = ps3_game_root(&spec.path) {
        let ps3 = summarize_ps3(&game_root);
        return Ok(SourceProbe {
            schema_version: super::PLATFORM_SCHEMA_VERSION,
            spec: spec.clone(),
            structure: DiscStructure::Ps3Game,
            size_bytes: 0,
            iso: None,
            bdmv: None,
            dvd: None,
            ps3: Some(ps3),
            encryption: EncryptionHints::default(),
            warnings,
        });
    }
    warnings.push(
        "未在目录中发现 BDMV/、VIDEO_TS/ 或 PS3_GAME/：普通目录源可能无法被 MakeMKV 识别"
            .to_string(),
    );
    Ok(SourceProbe {
        schema_version: super::PLATFORM_SCHEMA_VERSION,
        spec: spec.clone(),
        structure: DiscStructure::PlainDirectory,
        size_bytes: 0,
        iso: None,
        bdmv: None,
        dvd: None,
        ps3: None,
        encryption: EncryptionHints::default(),
        warnings,
    })
}

/// Find the BDMV disc root: the argument may be the disc root (contains `BDMV/`) or the
/// `BDMV/` directory itself.
fn bdmv_disc_root(dir: &Path) -> Option<PathBuf> {
    if dir.join("BDMV").is_dir() {
        return Some(dir.to_path_buf());
    }
    let is_bdmv_dir = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("BDMV"))
        && (dir.join("index.bdmv").is_file() || dir.join("PLAYLIST").is_dir());
    if is_bdmv_dir {
        return Some(
            dir.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| dir.to_path_buf()),
        );
    }
    None
}

/// Find the DVD disc root (argument may be the disc root or `VIDEO_TS/` itself).
fn dvd_disc_root(dir: &Path) -> Option<PathBuf> {
    if dir.join("VIDEO_TS").is_dir() || dir.join("VIDEO_TS.IFO").is_file() {
        return Some(dir.to_path_buf());
    }
    let is_video_ts = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("VIDEO_TS"))
        && dir.join("VIDEO_TS.IFO").is_file();
    if is_video_ts {
        return Some(
            dir.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| dir.to_path_buf()),
        );
    }
    None
}

fn ps3_game_root(dir: &Path) -> Option<PathBuf> {
    if dir.join("PS3_GAME").is_dir() {
        return Some(dir.join("PS3_GAME"));
    }
    let is_game_dir = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("PS3_GAME"))
        && dir.join("PARAM.SFO").is_file();
    is_game_dir.then(|| dir.to_path_buf())
}

fn summarize_bdmv(disc_root: &Path, warnings: &mut Vec<String>) -> BdmvSummary {
    let bdmv_dir = disc_root.join("BDMV");
    let (playlist_count, playlists, playlists_truncated) =
        scan_named_files(&bdmv_dir.join("PLAYLIST"), "mpls", MAX_LISTED_PLAYLISTS);
    let (stream_count, stream_bytes, streams_truncated) =
        scan_size_files(&bdmv_dir.join("STREAM"), &["m2ts", "mts"]);
    let (bdjo_count, _, bdjo_truncated) =
        scan_named_files(&bdmv_dir.join("BDJO"), "bdjo", MAX_LISTED_PLAYLISTS);
    let (jar_count, jar_files, jar_truncated) =
        scan_named_files(disc_root.join("JAR").as_path(), "jar", MAX_LISTED_PLAYLISTS);
    let has_jar_dir = disc_root.join("JAR").is_dir() || bdmv_dir.join("JAR").is_dir();
    let truncated = playlists_truncated || streams_truncated || bdjo_truncated || jar_truncated;

    if playlist_count == 0 {
        warnings.push("BDMV/PLAYLIST 中未找到 .mpls 文件：可能不是完整 BDMV 结构".to_string());
    }
    if stream_count == 0 {
        warnings.push("BDMV/STREAM 中未找到 .m2ts/.mts 文件（与 playlist 可能不匹配）".to_string());
    }
    BdmvSummary {
        disc_root: disc_root.to_path_buf(),
        playlist_count,
        playlists,
        stream_count,
        stream_bytes,
        has_index: bdmv_dir.join("index.bdmv").is_file(),
        has_movie_object: bdmv_dir.join("MovieObject.bdmv").is_file(),
        has_bdjo_dir: bdmv_dir.join("BDJO").is_dir(),
        bdjo_count,
        has_jar_dir: has_jar_dir || jar_count > 0,
        jar_files,
        has_backup: bdmv_dir.join("BACKUP").is_dir(),
        truncated,
    }
}

fn summarize_dvd(disc_root: &Path, warnings: &mut Vec<String>) -> DvdSummary {
    let video_ts = disc_root.join("VIDEO_TS");
    let (ifo_count, ifos, ifo_truncated) = scan_named_files(&video_ts, "ifo", MAX_LISTED_PLAYLISTS);
    let (vob_count, vob_bytes, vob_truncated) = scan_size_files(&video_ts, &["vob"]);
    let title_set_count = ifos
        .iter()
        .filter(|name| {
            let upper = name.to_ascii_uppercase();
            upper.starts_with("VTS_") && upper.ends_with(".IFO")
        })
        .count();
    if !video_ts.join("VIDEO_TS.IFO").is_file() {
        warnings.push("VIDEO_TS/VIDEO_TS.IFO 缺失：可能不是完整 DVD-Video 目录".to_string());
    }
    if vob_count == 0 {
        warnings.push("VIDEO_TS 中未找到 .VOB 文件".to_string());
    }
    let truncated = ifo_truncated || vob_truncated;
    if truncated {
        warnings.push(format!(
            "目录项超过 {MAX_SCAN_ENTRIES}：统计被截断（仅影响展示，不影响导出）"
        ));
    }
    DvdSummary {
        disc_root: disc_root.to_path_buf(),
        ifo_count,
        vob_count,
        vob_bytes,
        title_set_count,
        truncated,
    }
}

fn summarize_ps3(game_root: &Path) -> Ps3Summary {
    Ps3Summary {
        game_root: game_root.to_path_buf(),
        has_param_sfo: game_root.join("PARAM.SFO").is_file(),
        has_eboot: game_root.join("USRDIR").join("EBOOT.BIN").is_file(),
        has_usrdir: game_root.join("USRDIR").is_dir(),
    }
}

fn encryption_hints(disc_root: &Path) -> EncryptionHints {
    let has_aacs_dir = disc_root.join("AACS").is_dir();
    let has_bdplus_dir = disc_root.join("BDSVM").is_dir();
    let mut notes = Vec::new();
    if has_aacs_dir {
        notes.push(
            "检测到 AACS/ 目录：AACS 加密蓝光需要 libaacs + KEYDB（或先解密）；\
             本探针不解密"
                .to_string(),
        );
    }
    if has_bdplus_dir {
        notes.push("检测到 BDSVM/ 目录：BD+ 加密需要 libbdplus；本探针不解密".to_string());
    }
    EncryptionHints {
        has_aacs_dir,
        has_bdplus_dir,
        notes,
    }
}

/// Scan a directory for a given extension: `(count, up to limit names, truncated)`.
fn scan_named_files(dir: &Path, extension: &str, limit: usize) -> (usize, Vec<String>, bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, Vec::new(), false);
    };
    let mut names = Vec::new();
    let mut count = 0usize;
    let mut truncated = false;
    for entry in entries.flatten() {
        if count >= MAX_SCAN_ENTRIES {
            truncated = true;
            break;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case(extension))
        {
            count += 1;
            if names.len() < limit {
                names.push(name);
            }
        }
    }
    names.sort();
    (count, names, truncated)
}

/// Scan a directory for given extensions and sum their sizes.
fn scan_size_files(dir: &Path, extensions: &[&str]) -> (usize, u64, bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0, false);
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    let mut truncated = false;
    for entry in entries.flatten() {
        if count >= MAX_SCAN_ENTRIES {
            truncated = true;
            break;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let matched = entry
            .file_name()
            .to_string_lossy()
            .rsplit_once('.')
            .is_some_and(|(_, ext)| {
                extensions
                    .iter()
                    .any(|expected| ext.eq_ignore_ascii_case(expected))
            });
        if !matched {
            continue;
        }
        count += 1;
        if let Ok(metadata) = entry.metadata() {
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    (count, bytes, truncated)
}

// ---------------------------------------------------------------------------
// ISO9660 / UDF probe (reader abstraction, no UDF dependency)
// ---------------------------------------------------------------------------

fn read_at<R: Read + Seek>(reader: &mut R, offset: u64, length: usize) -> io::Result<Vec<u8>> {
    reader.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0u8; length];
    let mut filled = 0usize;
    while filled < buffer.len() {
        let read = reader.read(&mut buffer[filled..])?;
        if read == 0 {
            buffer.truncate(filled);
            break;
        }
        filled += read;
    }
    Ok(buffer)
}

fn inspect_iso(path: &Path) -> Result<IsoVolume, SourceError> {
    let file = File::open(path).map_err(|error| io_error(path, error))?;
    Ok(inspect_iso_volume_from_file(&file))
}

/// Read the ISO9660/UDF volume structure from an **already opened** file/block device
/// (read-only, seek+read only).
///
/// The Linux headless daemon uses this for raw sector probing of `/dev/sr*` (block devices
/// are not regular files and cannot use the `iso:`/`file:` source syntax), avoiding a second
/// copy of the ISO9660 parser.
///
/// Read failures (short reads / device errors) do not return an error; like [`inspect_iso`],
/// whatever can be read is used and [`classify_iso_volume`] draws a conservative conclusion.
pub fn inspect_iso_volume_from_file(file: &File) -> IsoVolume {
    probe_iso_reader(&mut &*file)
}

/// Probe an ISO image from a generic `Read + Seek` reader (tests, stdin pipes, ...).
pub fn probe_iso_reader<R: Read + Seek>(reader: &mut R) -> IsoVolume {
    inspect_with(|offset, length| read_at(reader, offset, length))
}

/// Raw sector source used by [`probe_raw_reader`].
///
/// Implemented for files, file references and `read_at(offset, length)` callbacks, so hosts
/// can probe regular images, raw block devices or in-memory fixtures without a UDF crate.
pub trait RawSectorSource {
    fn read_at(&mut self, offset: u64, length: usize) -> io::Result<Vec<u8>>;
}

impl RawSectorSource for File {
    fn read_at(&mut self, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        read_at(self, offset, length)
    }
}

impl RawSectorSource for &File {
    fn read_at(&mut self, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        let mut file = *self;
        read_at(&mut file, offset, length)
    }
}

impl RawSectorSource for &mut File {
    fn read_at(&mut self, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        read_at(*self, offset, length)
    }
}

impl<F> RawSectorSource for F
where
    F: FnMut(u64, usize) -> io::Result<Vec<u8>>,
{
    fn read_at(&mut self, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        self(offset, length)
    }
}

/// Probe a raw sector source (file handle/block device or a `read_at` callback).
pub fn probe_raw_reader<S: RawSectorSource>(mut source: S) -> IsoVolume {
    inspect_with(|offset, length| source.read_at(offset, length))
}

fn inspect_with<F>(mut read_at_fn: F) -> IsoVolume
where
    F: FnMut(u64, usize) -> io::Result<Vec<u8>>,
{
    let mut udf_descriptors = Vec::new();
    let mut has_iso9660 = false;
    let mut volume_id = None;
    let mut root_entries = Vec::new();
    let mut root_extent: Option<(u64, u64)> = None;

    // Volume descriptors start at sector 16; the UDF VRS and the ISO9660 PVD both live in
    // this area, so scan the bounded range 16..=32.
    for sector in 16..=32u64 {
        let Ok(data) = read_at_fn(sector * ISO_SECTOR_BYTES, ISO_SECTOR_BYTES as usize) else {
            break;
        };
        if data.len() < 8 {
            break;
        }
        if &data[1..6] == b"BEA01" || &data[1..6] == b"NSR02" || &data[1..6] == b"NSR03" {
            let tag = String::from_utf8_lossy(&data[1..6]).into_owned();
            if !udf_descriptors.contains(&tag) {
                udf_descriptors.push(tag);
            }
        }
        if data[0] == 1 && &data[1..6] == b"CD001" && data.len() >= 190 {
            has_iso9660 = true;
            let raw_id = &data[40..72];
            let id = String::from_utf8_lossy(raw_id)
                .trim()
                .trim_end_matches('\0')
                .trim()
                .to_string();
            if !id.is_empty() {
                volume_id = Some(id);
            }
            // The PVD root directory record is always at offset 156 (length 34).
            let record = &data[156..190];
            let extent = read_le_u32(&record[2..6]) as u64;
            let size = read_le_u32(&record[10..14]) as u64;
            if extent > 0 && size > 0 {
                root_extent = Some((extent, size));
            }
            break;
        }
    }

    if let Some((extent, size)) = root_extent {
        // Truncate to the PVD-declared root directory size; reading a fixed 64 KiB would
        // parse file contents after the directory area as directory records and produce
        // garbage root entries on real images.
        let length = size.min(MAX_ISO_DIR_BYTES) as usize;
        if length > 0 {
            if let Ok(data) = read_at_fn(extent * ISO_SECTOR_BYTES, length) {
                root_entries = parse_iso9660_directory(&data);
            }
        }
    }

    IsoVolume {
        sector_bytes: ISO_SECTOR_BYTES,
        has_iso9660,
        udf_descriptors,
        volume_id,
        root_entries,
    }
}

/// Parse ISO9660 directory data (one level only; skips `.`/`..`).
fn parse_iso9660_directory(data: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        let length = data[offset] as usize;
        if length == 0 {
            // Records do not cross sectors: a zero length means "jump to the next sector".
            offset = ((offset / ISO_SECTOR_BYTES as usize) + 1) * ISO_SECTOR_BYTES as usize;
            continue;
        }
        if offset + length > data.len() {
            break;
        }
        // ISO9660 directory records are at least 34 bytes (flags at offset 25, name_len at
        // offset 32). Anything shorter can only be garbage/file contents outside the root
        // directory size; such a record has no valid fields, so skipping it is mandatory.
        if length < 34 {
            offset += length;
            continue;
        }
        let record = &data[offset..offset + length];
        let flags = record[25];
        let name_len = record[32] as usize;
        if flags & 0x02 != 0 && name_len > 1 && 33 + name_len <= record.len() {
            let raw = &record[33..33 + name_len];
            let name = String::from_utf8_lossy(raw)
                .trim_end_matches(";1")
                .trim()
                .to_ascii_uppercase();
            if !name.is_empty() && name != "." && name != ".." && names.len() < 256 {
                names.push(name);
            }
        }
        offset += length;
    }
    names
}

fn read_le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Classify an image by ISO9660/UDF volume structure (pure function; also reused by the
/// raw block-device probe).
pub fn classify_iso_volume(iso: &IsoVolume) -> DiscStructure {
    let has = |name: &str| iso.root_entries.iter().any(|entry| entry == name);
    if has("BDMV") {
        return DiscStructure::IsoBdmv;
    }
    if has("VIDEO_TS") {
        return DiscStructure::IsoDvd;
    }
    if iso.has_iso9660 {
        return DiscStructure::IsoIso9660Unknown;
    }
    if !iso.udf_descriptors.is_empty() {
        return DiscStructure::IsoUdfLikelyBluRay;
    }
    DiscStructure::IsoUnknown
}

// ---------------------------------------------------------------------------
// Export plan
// ---------------------------------------------------------------------------

/// Export mode (matches the headless `--mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    /// `mkv`: per-title remux (`makemkvcon mkv`).
    Mkv,
    /// `backup`: whole-disc backup (`makemkvcon backup`, only `disc:` sources).
    Backup,
}

impl ExportMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mkv" => Some(Self::Mkv),
            "backup" => Some(Self::Backup),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Mkv => "mkv",
            Self::Backup => "backup",
        }
    }
}

/// Export plan error (with process exit code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportPlanError {
    /// `backup` + `iso:`/`file:` source (same restriction as the Windows headless path).
    BackupUnsupported,
    /// Output path exists but is not a directory.
    OutputNotDirectory(PathBuf),
    /// MakeMKV was not found.
    ToolMissing,
    /// Invalid title argument.
    InvalidTitle(String),
    /// Cache argument out of range.
    InvalidCache(u32),
    /// Source structure does not support mkv export (e.g. plain directory).
    UnsupportedSource(String),
    /// Could not create the output directory.
    OutputCreateFailed { path: PathBuf, message: String },
    /// Could not spawn `makemkvcon` (non-"not found", e.g. permission denied).
    SpawnFailed { program: PathBuf, message: String },
}

impl ExportPlanError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::BackupUnsupported => "MAKEMKV_BACKUP_SOURCE_UNSUPPORTED",
            Self::OutputNotDirectory(_) => "EXPORT_OUTPUT_NOT_DIRECTORY",
            Self::ToolMissing => "MAKEMKV_MISSING",
            Self::InvalidTitle(_) => "EXPORT_INVALID_TITLE",
            Self::InvalidCache(_) => "EXPORT_INVALID_CACHE",
            Self::UnsupportedSource(_) => "EXPORT_SOURCE_UNSUPPORTED",
            Self::OutputCreateFailed { .. } => "EXPORT_OUTPUT_CREATE_FAILED",
            Self::SpawnFailed { .. } => "EXPORT_SPAWN_FAILED",
        }
    }

    /// Process exit code (0 ok / 2 usage / 3 source / 4 MakeMKV missing / 6 rip failed /
    /// 7 backup unsupported).
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::BackupUnsupported => 7,
            Self::OutputNotDirectory(_)
            | Self::InvalidTitle(_)
            | Self::InvalidCache(_)
            | Self::OutputCreateFailed { .. } => 2,
            Self::ToolMissing => 4,
            Self::UnsupportedSource(_) => 3,
            Self::SpawnFailed { .. } => 6,
        }
    }
}

impl fmt::Display for ExportPlanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackupUnsupported => write!(
                formatter,
                "`--mode backup` 不支持 iso:/file: 源：MakeMKV backup 只接受 disc: 源\
                 （与 Windows headless 一致；请改用 --mode mkv）"
            ),
            Self::OutputNotDirectory(path) => {
                write!(formatter, "输出路径不是目录：{}", path.display())
            }
            Self::ToolMissing => {
                #[cfg(windows)]
                let install_hint = "默认路径为 C:\\Program Files (x86)\\MakeMKV\\makemkvcon64.exe \
                                    或 C:\\Program Files\\MakeMKV\\makemkvcon64.exe";
                #[cfg(not(windows))]
                let install_hint = "Linux 版由官方论坛提供";
                write!(
                    formatter,
                    "[{}] 未找到 makemkvcon。请安装 MakeMKV（{install_hint}），或用 --makemkv / \
                     BLUSHIFT_MAKEMKV_PATH 指定可执行文件。",
                    self.code()
                )
            }
            Self::InvalidTitle(raw) => {
                write!(
                    formatter,
                    "标题参数非法：`{raw}`（只接受 all 或非负整数 title id）"
                )
            }
            Self::InvalidCache(value) => write!(
                formatter,
                "--cache-mb 越界：{value}（合法范围 {CACHE_MB_MIN}..={CACHE_MB_MAX}）"
            ),
            Self::UnsupportedSource(reason) => {
                write!(formatter, "当前来源不支持 mkv 导出：{reason}")
            }
            Self::OutputCreateFailed { path, message } => {
                write!(formatter, "无法创建输出目录 {}：{message}", path.display())
            }
            Self::SpawnFailed { program, message } => {
                write!(
                    formatter,
                    "启动 makemkvcon 失败（{}）：{message}",
                    program.display()
                )
            }
        }
    }
}

/// MakeMKV export plan. Offline previews have no resolved tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPlan {
    pub mode: ExportMode,
    tool: Option<ToolLocation>,
    pub args: Vec<String>,
    pub source: String,
    pub title: String,
    pub output_dir: PathBuf,
    pub cache_mb: u32,
    pub minlength_seconds: u32,
    pub notes: Vec<String>,
}

impl ExportPlan {
    fn require_tool(&self) -> Result<&ToolLocation, ExportPlanError> {
        self.tool.as_ref().ok_or(ExportPlanError::ToolMissing)
    }

    fn display_program(&self) -> Cow<'_, str> {
        match &self.tool {
            Some(tool) => tool.path.to_string_lossy(),
            None => Cow::Borrowed(UNRESOLVED_MAKEMKV_PROGRAM),
        }
    }

    pub(crate) fn warnings(&self) -> &'static [&'static str] {
        if self.tool.is_some() {
            &[]
        } else {
            &[
                "[MAKEMKV_UNRESOLVED] 未找到 makemkvcon。请安装 MakeMKV，或用 --makemkv / \
                 BLUSHIFT_MAKEMKV_PATH 指定可执行文件后再执行。",
            ]
        }
    }

    /// Command line for logs / `--dry-run` (display only, no shell quoting semantics).
    pub fn commandline(&self) -> String {
        let mut parts = vec![self.display_program().into_owned()];
        parts.extend(self.args.iter().cloned());
        parts.join(" ")
    }
}

/// Build an export plan for execution. The caller supplies a resolved MakeMKV location.
#[allow(clippy::too_many_arguments)]
pub fn plan_export(
    probe: &SourceProbe,
    mode: ExportMode,
    output_dir: &Path,
    title: &str,
    cache_mb: Option<u32>,
    minlength_seconds: Option<u32>,
    tool: Option<&ToolLocation>,
) -> Result<ExportPlan, ExportPlanError> {
    let plan = plan_export_preview(
        probe,
        mode,
        output_dir,
        title,
        cache_mb,
        minlength_seconds,
        tool,
    )?;
    plan.require_tool()?;
    Ok(plan)
}

/// Validate the export inputs and build a preview. A missing tool prevents execution.
#[allow(clippy::too_many_arguments)]
pub fn plan_export_preview(
    probe: &SourceProbe,
    mode: ExportMode,
    output_dir: &Path,
    title: &str,
    cache_mb: Option<u32>,
    minlength_seconds: Option<u32>,
    tool: Option<&ToolLocation>,
) -> Result<ExportPlan, ExportPlanError> {
    if mode == ExportMode::Backup {
        return Err(ExportPlanError::BackupUnsupported);
    }
    if probe.structure == DiscStructure::PlainDirectory {
        return Err(ExportPlanError::UnsupportedSource(
            "目录中未发现 BDMV/VIDEO_TS/PS3_GAME".to_string(),
        ));
    }
    let title = title.trim();
    let title_valid = title.eq_ignore_ascii_case("all")
        || (title.bytes().all(|byte| byte.is_ascii_digit()) && title.parse::<u32>().is_ok());
    if !title_valid {
        return Err(ExportPlanError::InvalidTitle(title.to_string()));
    }
    if output_dir.exists() && !output_dir.is_dir() {
        return Err(ExportPlanError::OutputNotDirectory(
            output_dir.to_path_buf(),
        ));
    }
    let cache_mb = cache_mb.unwrap_or_else(|| default_cache_mb(probe.structure));
    if !(CACHE_MB_MIN..=CACHE_MB_MAX).contains(&cache_mb) {
        return Err(ExportPlanError::InvalidCache(cache_mb));
    }
    let minlength_seconds = minlength_seconds.unwrap_or(DEFAULT_MINLENGTH_SECONDS);
    let args = vec![
        "-r".to_string(),
        "--messages=-stdout".to_string(),
        "--progress=-same".to_string(),
        "--noscan".to_string(),
        format!("--cache={cache_mb}"),
        format!("--minlength={minlength_seconds}"),
        "mkv".to_string(),
        probe.spec.makemkv_source.clone(),
        if title.eq_ignore_ascii_case("all") {
            "all".to_string()
        } else {
            title.to_string()
        },
        output_dir.display().to_string(),
    ];
    // Fixed argument order: switches before the verb; nothing is appended afterwards.
    let mut notes = Vec::new();
    if probe.structure.is_bluray() {
        notes.push("蓝光源：mkv 导出按标题生成 title_tNN.mkv；BD-J 菜单不参与导出".to_string());
    }
    if probe.encryption.has_aacs_dir || probe.encryption.has_bdplus_dir {
        notes.push(
            "来源含加密目录：makemkvcon 需要可用的解密能力（KEYDB/libaacs 或已解密 dump）；\
             本计划不包含解密步骤"
                .to_string(),
        );
    }
    Ok(ExportPlan {
        mode,
        tool: tool.cloned(),
        args,
        source: probe.spec.makemkv_source.clone(),
        title: title.to_string(),
        output_dir: output_dir.to_path_buf(),
        cache_mb,
        minlength_seconds,
        notes,
    })
}

fn default_cache_mb(structure: DiscStructure) -> u32 {
    if structure.is_bluray() {
        1024
    } else {
        512
    }
}

/// Outcome of one captured export run (CLI `--json`; stdout stays pure JSON).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportRunOutcome {
    /// Real `makemkvcon` exit code; terminated by a signal → 6.
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// Whether this call created the output directory (false if it already existed).
    pub output_created: bool,
}

fn prepare_export_command(plan: &ExportPlan) -> Result<(Command, bool), ExportPlanError> {
    let tool = plan.require_tool()?;
    let existed = plan.output_dir.is_dir();
    super::paths::ensure_dir(&plan.output_dir).map_err(|error| {
        ExportPlanError::OutputCreateFailed {
            path: plan.output_dir.clone(),
            message: error.to_string(),
        }
    })?;
    let mut command = Command::new(&tool.path);
    command.args(&plan.args);
    Ok((command, !existed && plan.output_dir.is_dir()))
}

fn export_spawn_error(command: &Command, error: io::Error) -> ExportPlanError {
    if error.kind() == io::ErrorKind::NotFound {
        ExportPlanError::ToolMissing
    } else {
        ExportPlanError::SpawnFailed {
            program: PathBuf::from(command.get_program()),
            message: error.to_string(),
        }
    }
}

/// Execute the export and return the real `makemkvcon` exit code (stdout/stderr inherited,
/// suitable for human-readable mode).
pub fn run_export_status(plan: &ExportPlan) -> Result<i32, ExportPlanError> {
    let (mut command, _) = prepare_export_command(plan)?;
    let status = command
        .status()
        .map_err(|error| export_spawn_error(&command, error))?;
    Ok(status.code().unwrap_or(6))
}

/// Execute the export plan: create the output directory and run `makemkvcon` (stdout/stderr
/// inherited). Success returns 0, failure returns 6.
pub fn run_export(plan: &ExportPlan) -> Result<i32, ExportPlanError> {
    let code = run_export_status(plan)?;
    Ok(if code == 0 { 0 } else { 6 })
}

/// Execute the export and capture stdout/stderr (CLI `--json`; stdout stays pure JSON).
pub fn run_export_captured(plan: &ExportPlan) -> Result<ExportRunOutcome, ExportPlanError> {
    let (mut command, output_created) = prepare_export_command(plan)?;
    let output = command
        .output()
        .map_err(|error| export_spawn_error(&command, error))?;
    Ok(ExportRunOutcome {
        exit_code: output.status.code().unwrap_or(6),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        output_created,
    })
}

/// Alias kept for host adapters that call the execution layer "execute export".
///
/// Mirrors [`run_export`] (success → 0, failure → 6); use [`run_export_status`] when the real
/// `makemkvcon` exit code is needed.
pub fn execute_export(plan: &ExportPlan) -> Result<i32, ExportPlanError> {
    run_export(plan)
}

/// Alias kept for host adapters that call the captured execution layer "execute export".
pub fn execute_export_captured(plan: &ExportPlan) -> Result<ExportRunOutcome, ExportPlanError> {
    run_export_captured(plan)
}

// ---------------------------------------------------------------------------
// JSON (stable machine-readable output)
// ---------------------------------------------------------------------------

fn json_escape(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                escaped.push_str(&format!("\\u{:04x}", control as u32));
            }
            other => escaped.push(other),
        }
    }
    escaped
}

fn json_string(raw: &str) -> String {
    format!("\"{}\"", json_escape(raw))
}

fn json_opt_string(value: Option<&str>) -> String {
    value.map(json_string).unwrap_or_else(|| "null".to_string())
}

fn json_string_array(values: &[String]) -> String {
    let items: Vec<String> = values.iter().map(|value| json_string(value)).collect();
    format!("[{}]", items.join(","))
}

/// Probe result JSON (snake_case fields; bump `schema_version` on changes).
///
/// Enriched with `bd_source_kind` / `makemkv_readable` from [`crate::bd_source`] while
/// keeping every existing field intact.
pub fn probe_json(probe: &SourceProbe) -> String {
    let assessment = crate::bd_source::inspect_bd_source(&probe.spec.path);
    let mut fields = Vec::new();
    fields.push(format!("\"schema_version\":{}", probe.schema_version));
    fields.push(format!(
        "\"source_kind\":{}",
        json_string(probe.spec.kind.id())
    ));
    fields.push(format!(
        "\"source_path\":{}",
        json_string(&probe.spec.path.display().to_string())
    ));
    fields.push(format!(
        "\"makemkv_source\":{}",
        json_string(&probe.spec.makemkv_source)
    ));
    fields.push(format!(
        "\"structure\":{}",
        json_string(probe.structure.id())
    ));
    fields.push(format!(
        "\"structure_label\":{}",
        json_string(probe.structure.label())
    ));
    fields.push(format!("\"size_bytes\":{}", probe.size_bytes));
    fields.push(format!(
        "\"bd_source_kind\":{}",
        json_string(assessment.kind.as_str())
    ));
    fields.push(format!(
        "\"makemkv_readable\":{}",
        assessment.makemkv_readable
    ));
    fields.push(format!(
        "\"encryption\":{{\"has_aacs_dir\":{},\"has_bdplus_dir\":{}}}",
        probe.encryption.has_aacs_dir, probe.encryption.has_bdplus_dir
    ));
    fields.push(format!(
        "\"warnings\":{}",
        json_string_array(&probe.warnings)
    ));
    if let Some(iso) = probe.iso.as_ref() {
        let mut iso_fields = Vec::new();
        iso_fields.push(format!("\"has_iso9660\":{}", iso.has_iso9660));
        iso_fields.push(format!(
            "\"udf_descriptors\":{}",
            json_string_array(&iso.udf_descriptors)
        ));
        iso_fields.push(format!(
            "\"volume_id\":{}",
            json_opt_string(iso.volume_id.as_deref())
        ));
        iso_fields.push(format!(
            "\"root_entries\":{}",
            json_string_array(&iso.root_entries)
        ));
        fields.push(format!("\"iso\":{{{}}}", iso_fields.join(",")));
    }
    if let Some(bdmv) = probe.bdmv.as_ref() {
        let mut bdmv_fields = Vec::new();
        bdmv_fields.push(format!(
            "\"disc_root\":{}",
            json_string(&bdmv.disc_root.display().to_string())
        ));
        bdmv_fields.push(format!("\"playlist_count\":{}", bdmv.playlist_count));
        bdmv_fields.push(format!(
            "\"playlists\":{}",
            json_string_array(&bdmv.playlists)
        ));
        bdmv_fields.push(format!("\"stream_count\":{}", bdmv.stream_count));
        bdmv_fields.push(format!("\"stream_bytes\":{}", bdmv.stream_bytes));
        bdmv_fields.push(format!("\"has_index\":{}", bdmv.has_index));
        bdmv_fields.push(format!("\"has_movie_object\":{}", bdmv.has_movie_object));
        bdmv_fields.push(format!("\"has_bdjo_dir\":{}", bdmv.has_bdjo_dir));
        bdmv_fields.push(format!("\"bdjo_count\":{}", bdmv.bdjo_count));
        bdmv_fields.push(format!("\"has_jar_dir\":{}", bdmv.has_jar_dir));
        bdmv_fields.push(format!(
            "\"jar_files\":{}",
            json_string_array(&bdmv.jar_files)
        ));
        bdmv_fields.push(format!("\"has_backup\":{}", bdmv.has_backup));
        bdmv_fields.push(format!("\"truncated\":{}", bdmv.truncated));
        fields.push(format!("\"bdmv\":{{{}}}", bdmv_fields.join(",")));
    }
    if let Some(dvd) = probe.dvd.as_ref() {
        let mut dvd_fields = Vec::new();
        dvd_fields.push(format!(
            "\"disc_root\":{}",
            json_string(&dvd.disc_root.display().to_string())
        ));
        dvd_fields.push(format!("\"ifo_count\":{}", dvd.ifo_count));
        dvd_fields.push(format!("\"vob_count\":{}", dvd.vob_count));
        dvd_fields.push(format!("\"vob_bytes\":{}", dvd.vob_bytes));
        dvd_fields.push(format!("\"title_set_count\":{}", dvd.title_set_count));
        dvd_fields.push(format!("\"truncated\":{}", dvd.truncated));
        fields.push(format!("\"dvd\":{{{}}}", dvd_fields.join(",")));
    }
    if let Some(ps3) = probe.ps3.as_ref() {
        let mut ps3_fields = Vec::new();
        ps3_fields.push(format!(
            "\"game_root\":{}",
            json_string(&ps3.game_root.display().to_string())
        ));
        ps3_fields.push(format!("\"has_param_sfo\":{}", ps3.has_param_sfo));
        ps3_fields.push(format!("\"has_eboot\":{}", ps3.has_eboot));
        ps3_fields.push(format!("\"has_usrdir\":{}", ps3.has_usrdir));
        fields.push(format!("\"ps3\":{{{}}}", ps3_fields.join(",")));
    }
    format!("{{{}}}", fields.join(","))
}

/// Export plan JSON.
pub fn plan_json(plan: &ExportPlan) -> String {
    plan_value(plan).to_string()
}

pub(crate) fn plan_value(plan: &ExportPlan) -> Value {
    json!({
        "schema_version": super::PLATFORM_SCHEMA_VERSION,
        "mode": plan.mode.id(),
        "program": plan.display_program(),
        "tool_resolved": plan.tool.is_some(),
        "tool_source": plan.tool.as_ref().map(|tool| tool.source.as_str()),
        "args": plan.args,
        "source": plan.source,
        "title": plan.title,
        "output_dir": plan.output_dir.to_string_lossy(),
        "cache_mb": plan.cache_mb,
        "minlength_seconds": plan.minlength_seconds,
        "commandline": plan.commandline(),
        "notes": plan.notes,
        "warnings": plan.warnings(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::temp_root;
    use super::super::tools::Tool;
    use super::*;
    use std::fs;

    fn touch(path: &Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, vec![0u8; bytes]).expect("write stub");
    }

    fn write_le_u32(target: &mut [u8], value: u32) {
        target[..4].copy_from_slice(&value.to_le_bytes());
    }

    /// Build a minimal ISO9660 image (PVD + root directory sector), optionally with UDF VRS.
    fn write_fake_iso(path: &Path, root_entries: &[&str], with_udf: bool) {
        const SECTOR: usize = ISO_SECTOR_BYTES as usize;
        let total_sectors = 40;
        let mut data = vec![0u8; SECTOR * total_sectors];
        if with_udf {
            data[SECTOR * 16 + 1..SECTOR * 16 + 6].copy_from_slice(b"BEA01");
            data[SECTOR * 17 + 1..SECTOR * 17 + 6].copy_from_slice(b"NSR02");
        }
        // ISO9660 PVD at sector 16 (coexists with UDF VRS, as on UDF-bridge discs).
        let pvd = SECTOR * 16;
        data[pvd] = 1;
        data[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
        data[pvd + 6] = 1;
        let volume_id = b"BLUSHIFT_TEST";
        data[pvd + 40..pvd + 40 + volume_id.len()].copy_from_slice(volume_id);
        let root_record = pvd + 156;
        data[root_record] = 34;
        write_le_u32(&mut data[root_record + 2..root_record + 6], 20);
        write_le_u32(&mut data[root_record + 10..root_record + 14], SECTOR as u32);
        data[root_record + 25] = 0x02;
        data[root_record + 32] = 1;
        // Root directory contents at sector 20.
        let mut offset = SECTOR * 20;
        for entry in root_entries {
            let name = entry.as_bytes();
            let record_len = 33 + name.len() + (name.len() % 2);
            data[offset] = record_len as u8;
            let record = offset + 1;
            write_le_u32(&mut data[record + 1..record + 5], 21);
            write_le_u32(&mut data[record + 9..record + 13], SECTOR as u32);
            data[record + 24] = 0x02;
            data[record + 31] = name.len() as u8;
            data[record + 32..record + 32 + name.len()].copy_from_slice(name);
            offset += record_len;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, data).expect("write fake iso");
    }

    #[test]
    fn parse_accepts_iso_and_file_with_absolute_paths() {
        let (iso_path, dir_path) = if cfg!(windows) {
            (r"C:\media\user\disc.iso", r"C:\media\user\BDMV")
        } else {
            ("/media/user/disc.iso", "/media/user/BDMV")
        };
        let iso = parse_source(&format!("iso:{iso_path}")).expect("iso");
        assert_eq!(iso.kind, SourceKind::Iso);
        assert_eq!(iso.path, Path::new(iso_path));
        assert_eq!(iso.makemkv_source, format!("iso:{iso_path}"));

        let dir = parse_source(&format!("FILE:{dir_path}")).expect("file");
        assert_eq!(dir.kind, SourceKind::Directory);
        assert_eq!(dir.makemkv_source, format!("file:{dir_path}"));

        assert_eq!(
            parse_source(&format!("  iso:{iso_path}  ")).expect("trimmed"),
            iso
        );
    }

    #[test]
    fn parse_rejects_empty_relative_and_physical_sources() {
        assert_eq!(parse_source("").unwrap_err(), SourceError::Empty);
        assert!(matches!(
            parse_source("dvd:/x").unwrap_err(),
            SourceError::UnknownPrefix(_)
        ));
        assert!(matches!(
            parse_source("iso:relative.iso").unwrap_err(),
            SourceError::NotAbsolute(_)
        ));
        assert_eq!(
            parse_source("dev:/dev/sr0").unwrap_err(),
            SourceError::DevUnsupported
        );
        assert_eq!(
            parse_source("disc:0").unwrap_err(),
            SourceError::DevUnsupported
        );
        assert_eq!(
            parse_source("iso:").unwrap_err(),
            SourceError::NotAbsolute(String::new())
        );
    }

    #[test]
    fn error_codes_and_exit_codes_are_stable() {
        assert_eq!(SourceError::Empty.code(), "SOURCE_EMPTY");
        assert_eq!(SourceError::Empty.exit_code(), 2);
        assert_eq!(SourceError::DevUnsupported.exit_code(), 3);
        assert_eq!(ExportPlanError::BackupUnsupported.exit_code(), 7);
        assert_eq!(ExportPlanError::ToolMissing.exit_code(), 4);
    }

    #[test]
    fn tool_missing_message_matches_the_host_platform() {
        let message = ExportPlanError::ToolMissing.to_string();
        assert!(message.contains("未找到 makemkvcon"), "{message}");
        assert!(message.contains("BLUSHIFT_MAKEMKV_PATH"), "{message}");
        assert!(message.contains("--makemkv"), "{message}");

        #[cfg(windows)]
        {
            assert!(!message.contains("Linux 版"), "{message}");
            assert!(
                message.contains(r"C:\Program Files (x86)\MakeMKV\makemkvcon64.exe"),
                "{message}"
            );
            assert!(
                message.contains(r"C:\Program Files\MakeMKV\makemkvcon64.exe"),
                "{message}"
            );
        }
        #[cfg(not(windows))]
        {
            assert!(message.contains("Linux 版"), "{message}");
            assert!(!message.contains("Program Files"), "{message}");
        }
    }

    #[test]
    fn probe_iso_detects_iso9660_bdmv_and_dvd_roots() {
        let root = temp_root("probe-iso");
        let bd_iso = root.join("disc.iso");
        write_fake_iso(&bd_iso, &["BDMV"], false);
        let bd = probe_source(&SourceSpec {
            kind: SourceKind::Iso,
            path: bd_iso.clone(),
            makemkv_source: format!("iso:{}", bd_iso.display()),
        })
        .expect("bd probe");
        assert_eq!(bd.structure, DiscStructure::IsoBdmv);
        let iso = bd.iso.expect("iso volume");
        assert!(iso.has_iso9660);
        assert_eq!(iso.volume_id.as_deref(), Some("BLUSHIFT_TEST"));
        assert_eq!(iso.root_entries, vec!["BDMV".to_string()]);
        assert!(bd.structure.is_bluray());

        let dvd_iso = root.join("dvd.iso");
        write_fake_iso(&dvd_iso, &["VIDEO_TS"], false);
        let dvd = probe_source(&SourceSpec {
            kind: SourceKind::Iso,
            path: dvd_iso.clone(),
            makemkv_source: format!("iso:{}", dvd_iso.display()),
        })
        .expect("dvd probe");
        assert_eq!(dvd.structure, DiscStructure::IsoDvd);
        assert!(dvd.structure.is_dvd());

        // UDF-only image: remove the ISO9660 PVD written by the fixture.
        let udf_iso = root.join("udf.iso");
        write_fake_iso(&udf_iso, &[], true);
        let mut bytes = fs::read(&udf_iso).expect("read udf iso");
        let pvd_start = ISO_SECTOR_BYTES as usize * 16;
        let pvd_end = ISO_SECTOR_BYTES as usize * 18;
        for byte in &mut bytes[pvd_start..pvd_end] {
            *byte = 0;
        }
        bytes[pvd_start + 1..pvd_start + 6].copy_from_slice(b"BEA01");
        bytes[pvd_start + ISO_SECTOR_BYTES as usize + 1..pvd_start + ISO_SECTOR_BYTES as usize + 6]
            .copy_from_slice(b"NSR02");
        fs::write(&udf_iso, bytes).expect("rewrite udf iso");
        let udf = probe_source(&SourceSpec {
            kind: SourceKind::Iso,
            path: udf_iso.clone(),
            makemkv_source: format!("iso:{}", udf_iso.display()),
        })
        .expect("udf probe");
        assert_eq!(udf.structure, DiscStructure::IsoUdfLikelyBluRay);
        assert!(udf
            .iso
            .expect("udf volume")
            .udf_descriptors
            .contains(&"BEA01".to_string()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_iso_reader_supports_cursor_and_does_not_overread_root() {
        let root = temp_root("probe-reader");
        let path = root.join("disc.iso");
        write_fake_iso(&path, &["BDMV"], false);
        let bytes = fs::read(&path).expect("read iso");
        let mut cursor = io::Cursor::new(bytes);
        let iso = probe_iso_reader(&mut cursor);
        assert!(iso.has_iso9660);
        assert_eq!(iso.root_entries, vec!["BDMV".to_string()]);
        // Raw callback API matches the reader result.
        let bytes = fs::read(&path).expect("read iso");
        let raw = probe_raw_reader(|offset, length| {
            let start = usize::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset too large"))?;
            let end = start
                .checked_add(length)
                .unwrap_or(bytes.len())
                .min(bytes.len());
            Ok(bytes[start..end].to_vec())
        });
        assert_eq!(raw, iso);
        // The same API accepts an opened file handle (raw block-device use case).
        let mut file = File::open(&path).expect("open iso");
        let raw_file = probe_raw_reader(&mut file);
        assert_eq!(raw_file, iso);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_iso9660_directory_accepts_minimum_34_byte_record() {
        let mut dot = vec![0u8; 34];
        dot[0] = 34;
        dot[25] = 0x02;
        dot[32] = 1;
        assert!(parse_iso9660_directory(&dot).is_empty());

        let mut named = vec![0u8; 35];
        named[0] = 35;
        named[25] = 0x02;
        named[32] = 2;
        named[33..35].copy_from_slice(b"AB");
        assert_eq!(parse_iso9660_directory(&named), vec!["AB".to_string()]);
    }

    #[test]
    fn parse_iso9660_directory_skips_short_garbage_and_zero_length() {
        let mut data = vec![0u8; ISO_SECTOR_BYTES as usize];
        // Short garbage record length 8.
        data[0] = 8;
        // Named record at offset 8.
        data[8] = 35;
        data[8 + 25] = 0x02;
        data[8 + 32] = 2;
        data[8 + 33..8 + 35].copy_from_slice(b"XY");
        assert_eq!(
            parse_iso9660_directory(&data),
            vec!["XY".to_string()],
            "short garbage must be skipped and later records parsed"
        );
    }

    #[test]
    fn directory_probe_summarizes_bdmv_encryption_and_warnings() {
        let root = temp_root("probe-bdmv");
        fs::create_dir_all(root.join("BDMV").join("PLAYLIST")).expect("playlist");
        fs::create_dir_all(root.join("BDMV").join("STREAM")).expect("stream");
        fs::create_dir_all(root.join("AACS")).expect("aacs");
        touch(&root.join("BDMV").join("index.bdmv"), 4);
        touch(&root.join("BDMV").join("PLAYLIST").join("00001.mpls"), 4);
        touch(&root.join("BDMV").join("STREAM").join("00001.m2ts"), 16);
        let spec = SourceSpec {
            kind: SourceKind::Directory,
            path: root.clone(),
            makemkv_source: format!("file:{}", root.display()),
        };
        let probe = probe_source(&spec).expect("bdmv probe");
        assert_eq!(probe.structure, DiscStructure::Bdmv);
        let bdmv = probe.bdmv.expect("bdmv summary");
        assert_eq!(bdmv.playlist_count, 1);
        assert_eq!(bdmv.stream_count, 1);
        assert!(probe.encryption.has_aacs_dir);
        assert!(probe
            .encryption
            .notes
            .iter()
            .any(|note| note.contains("AACS")));

        // Passing the BDMV directory itself must also work.
        let bdmv_dir = root.join("BDMV");
        let probe = probe_source(&SourceSpec {
            kind: SourceKind::Directory,
            path: bdmv_dir.clone(),
            makemkv_source: format!("file:{}", bdmv_dir.display()),
        })
        .expect("bdmv dir probe");
        assert_eq!(probe.structure, DiscStructure::Bdmv);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn directory_probe_plain_and_missing() {
        let root = temp_root("probe-plain");
        fs::create_dir_all(root.join("empty")).expect("empty");
        let spec = SourceSpec {
            kind: SourceKind::Directory,
            path: root.join("empty"),
            makemkv_source: "file:/x".to_string(),
        };
        let probe = probe_source(&spec).expect("plain probe");
        assert_eq!(probe.structure, DiscStructure::PlainDirectory);
        assert!(probe.warnings.iter().any(|w| w.contains("未在目录中发现")));

        let missing = SourceSpec {
            kind: SourceKind::Directory,
            path: root.join("missing"),
            makemkv_source: "file:/missing".to_string(),
        };
        assert!(matches!(
            probe_source(&missing).unwrap_err(),
            SourceError::NotFound(_)
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_export_builds_makemkv_arguments_in_protocol_order() {
        let root = temp_root("plan");
        let iso_path = root.join("disc.iso");
        write_fake_iso(&iso_path, &["BDMV"], false);
        let spec = SourceSpec {
            kind: SourceKind::Iso,
            path: iso_path.clone(),
            makemkv_source: format!("iso:{}", iso_path.display()),
        };
        let probe = probe_source(&spec).expect("probe");
        let tool = ToolLocation {
            tool: Tool::MakeMkvCon,
            path: root.join("makemkvcon"),
            source: super::super::tools::ToolSource::EnvOverride,
            version_dir: None,
        };
        let out = root.join("out");
        let plan = plan_export(
            &probe,
            ExportMode::Mkv,
            &out,
            "all",
            Some(64),
            Some(0),
            Some(&tool),
        )
        .expect("plan");
        assert_eq!(
            plan.args,
            vec![
                "-r",
                "--messages=-stdout",
                "--progress=-same",
                "--noscan",
                "--cache=64",
                "--minlength=0",
                "mkv",
                &spec.makemkv_source,
                "all",
                &out.display().to_string(),
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert!(plan.commandline().contains("makemkvcon"));
        let json = plan_json(&plan);
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid plan json");
        assert_eq!(value["mode"], "mkv");
        assert_eq!(value["cache_mb"], 64);
        assert_eq!(value["tool_resolved"], true);
        assert_eq!(value["tool_source"], "env_override");
        assert_eq!(value["warnings"], json!([]));

        assert_eq!(
            plan_export(
                &probe,
                ExportMode::Backup,
                &out,
                "all",
                None,
                None,
                Some(&tool)
            )
            .unwrap_err(),
            ExportPlanError::BackupUnsupported
        );
        assert!(matches!(
            plan_export(
                &probe,
                ExportMode::Mkv,
                &out,
                "nope",
                None,
                None,
                Some(&tool)
            )
            .unwrap_err(),
            ExportPlanError::InvalidTitle(_)
        ));
        assert!(matches!(
            plan_export(
                &probe,
                ExportMode::Mkv,
                &out,
                "all",
                Some(0),
                None,
                Some(&tool)
            )
            .unwrap_err(),
            ExportPlanError::InvalidCache(0)
        ));
        assert_eq!(
            plan_export(&probe, ExportMode::Mkv, &out, "all", None, None, None).unwrap_err(),
            ExportPlanError::ToolMissing
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn preview_plan_marks_unresolved_tool_and_cannot_execute() {
        let root = temp_root("plan-preview");
        let iso_path = root.join("disc.iso");
        write_fake_iso(&iso_path, &["BDMV"], false);
        let spec = parse_source(&format!("iso:{}", iso_path.display())).expect("source");
        let probe = probe_source(&spec).expect("probe");
        let out = root.join("out");

        let plan = plan_export_preview(&probe, ExportMode::Mkv, &out, "all", None, None, None)
            .expect("offline preview");
        let value: Value = serde_json::from_str(&plan_json(&plan)).expect("valid preview json");
        assert_eq!(value["tool_resolved"], false);
        assert_eq!(value["tool_source"], Value::Null);
        assert_eq!(value["program"], UNRESOLVED_MAKEMKV_PROGRAM);
        let warning = value["warnings"][0].as_str().expect("warning");
        assert!(warning.starts_with("[MAKEMKV_UNRESOLVED]"));

        assert_eq!(run_export_status(&plan), Err(ExportPlanError::ToolMissing));
        assert_eq!(
            run_export_captured(&plan),
            Err(ExportPlanError::ToolMissing)
        );
        assert!(!out.exists(), "an unresolved plan must not create output");

        for (title, cache, expected) in [
            ("nope", None, ExportPlanError::InvalidTitle("nope".into())),
            ("all", Some(0), ExportPlanError::InvalidCache(0)),
        ] {
            assert_eq!(
                plan_export_preview(&probe, ExportMode::Mkv, &out, title, cache, None, None),
                Err(expected)
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_json_is_strict_json_and_enriched_with_bd_source() {
        let root = temp_root("probe-json");
        let iso_path = root.join("disc.iso");
        write_fake_iso(&iso_path, &["BDMV"], false);
        let spec = SourceSpec {
            kind: SourceKind::Iso,
            path: iso_path.clone(),
            makemkv_source: format!("iso:{}", iso_path.display()),
        };
        let probe = probe_source(&spec).expect("probe");
        let json = probe_json(&probe);
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["structure"], "iso_bdmv");
        assert_eq!(value["bd_source_kind"], "iso_image");
        assert_eq!(value["makemkv_readable"], true);
        assert_eq!(value["iso"]["has_iso9660"], true);
        let _ = fs::remove_dir_all(&root);
    }
}
