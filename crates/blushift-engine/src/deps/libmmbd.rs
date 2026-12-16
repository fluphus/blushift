//! LibMMBD 探测、部署前结构校验与部署接口（只复制用户本机文件，**不下载、不重分发**）。
//!
//! 背景：`libmmbd64.dll` 是 MakeMKV 官方第三方接口（完整 libaacs+libbdplus ABI），
//! 复制到 `mpv.exe` 同目录后 libbluray 会按 `libaacs → libmmbd → libmmbd64` 回退链加载，
//! 实现 BD AACS1/BD+（以及 UHD AACS2，待 M0 实测）实时解密。
//!
//! 文件校验：
//! - **部署前只读预检**（[`inspect_source_dll`]）：源 DLL 存在、大小 >10 KiB、PE 架构 x64、
//!   且 PE 导出表含 libaacs ABI 核心符号（`aacs_open`、`aacs_decrypt_unit`；以本机 MakeMKV 2.0.0
//!   的 `libmmbd64.dll` 实测 49 个命名为准，见 [`AACS_EXPECTED_EXPORTS`] 等常量）。
//!   缺失 → 明确错误、**不部署**；通过 → [`DeployReport`] 记录源 size/sha256/架构/导出摘要；
//! - **漂移检测**：目标已部署时不再只比字节数，改为 `size + mtime` 优先、必要时比内容 SHA256
//!   （同大小升级/重新安装不再漏检，仅时间戳变化不误报）。
//!
//! 只读边界：本模块不 `LoadLibrary`（不触发目标 DLL 的 `DllMain`）、不执行 MakeMKV/mpv；
//! 部署时只把用户 MakeMKV 目录的 `libmmbd64.dll` 复制到应用管理的 mpv 目录（带 `.bak` 回滚）。
//! 实际的复制/临时文件/原子替换/回滚复用 [`crate::deps::installer::deploy_libmmbd_versioned`]，
//! 避免两份文件拷贝逻辑漂移；**R72 已把门禁接入生产链路**：`installer` 的
//! `deploy_libmmbd_versioned_report` 首步即调用 [`inspect_source_dll`]，所有生产部署入口
//! （含 `Installer::deploy_libmmbd` / 命令层 `deps_deploy_libmmbd`）都复用同一门禁，

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::deps::downloader;
use crate::deps::makemkv::MakeMkvInstall;
use crate::deps::mpv::MpvLocation;
use crate::deps::pe;
use crate::deps::{ProbeResult, ProbeState};

/// 探测结果 id。
pub const ID: &str = "libmmbd";
/// LibMMBD 主 DLL（libbluray 回退链中的 `libmmbd64`）。
pub const DLL_NAME: &str = "libmmbd64.dll";
/// 可能还需要同目录的附加文件（**M0 待实测**；目前为空，仅预留语义）。
pub const EXTRA_DLLS: &[&str] = &[];

/// Linux 系统 LibMMBD 库名（libbluray 的 `libaacs`/`libmmbd` 回退链按 soname 加载；
/// `.so.0` 是运行时 soname，`.so` 是开发包/手工安装的同义文件）。
pub const LINUX_LIBMMBD_NAMES: [&str; 2] = ["libmmbd.so.0", "libmmbd.so"];

/// Linux 标准库目录（发行版多架构目录优先；不扫描任意用户目录，避免加载不可信库）。
#[cfg_attr(windows, allow(dead_code))]
pub const LINUX_LIBMMBD_DIRS: [&str; 4] = [
    "/usr/lib",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib64",
    "/usr/local/lib",
];

/// 在给定库目录/文件名里找第一个普通文件（按目录与文件名顺序；纯文件元数据）。
#[cfg_attr(windows, allow(dead_code))]
fn find_libmmbd_in_dirs(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    for dir in dirs {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Linux：定位系统安装的 `libmmbd.so.0` / `libmmbd.so`。
///
/// **不要求**把 Windows `libmmbd64.dll` 复制到 mpv 目录：Linux 的 libbluray 通过动态链接器
/// 从系统库目录加载 `libmmbd.so.0`。只做只读元数据检查，不 `dlopen`、不执行任何库代码。
#[cfg(not(windows))]
pub fn locate_system_libmmbd() -> Option<PathBuf> {
    let dirs = LINUX_LIBMMBD_DIRS
        .iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    find_libmmbd_in_dirs(&dirs, &LINUX_LIBMMBD_NAMES)
}

/// 源 DLL 大小安全下限（字节）：真实 LibMMBD 约 45 KB；小于 10 KiB 只可能是占位/无关小文件。
pub const MIN_SOURCE_BYTES: u64 = 10 * 1024;
/// 源 DLL 大小安全上限（64 MiB）：真实约 45 KB；超过此值只可能是误选/损坏文件，
/// 预检必须在流式 SHA256 前拒绝（Minor R73：避免对超大文件做全量哈希）。
pub const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

/// **部署门禁必须命中的 libaacs ABI 核心导出**（libbluray 的 AACS 解密路径依赖）。
pub const AACS_REQUIRED_EXPORTS: &[&str] = &["aacs_open", "aacs_decrypt_unit"];

/// 本机 MakeMKV 2.0.0 `libmmbd64.dll` 实际导出的完整 libaacs ABI（25 个；只读 PE 导出表实测）。
pub const AACS_EXPECTED_EXPORTS: &[&str] = &[
    "aacs_close",
    "aacs_decrypt_bus",
    "aacs_decrypt_unit",
    "aacs_free_rl",
    "aacs_get_basic_cci",
    "aacs_get_bdj_root_cert_hash",
    "aacs_get_bus_encryption",
    "aacs_get_content_cert_id",
    "aacs_get_device_binding_id",
    "aacs_get_device_nonce",
    "aacs_get_disc_id",
    "aacs_get_drl",
    "aacs_get_hrl",
    "aacs_get_mk",
    "aacs_get_mkb_version",
    "aacs_get_pmsn",
    "aacs_get_version",
    "aacs_get_vid",
    "aacs_init",
    "aacs_open",
    "aacs_open2",
    "aacs_open_device",
    "aacs_register_file",
    "aacs_select_title",
    "aacs_set_fopen",
];

/// 本机 MakeMKV 2.0.0 `libmmbd64.dll` 实际导出的 libbdplus ABI（15 个；BD+ 解密用）。
pub const BDPLUS_EXPECTED_EXPORTS: &[&str] = &[
    "bdplus_event",
    "bdplus_fixup",
    "bdplus_free",
    "bdplus_get_code_date",
    "bdplus_get_code_gen",
    "bdplus_init",
    "bdplus_m2ts",
    "bdplus_m2ts_close",
    "bdplus_mmap",
    "bdplus_psr",
    "bdplus_seek",
    "bdplus_set_fopen",
    "bdplus_set_mk",
    "bdplus_set_title",
    "bdplus_start",
];

/// 本机 MakeMKV 2.0.0 `libmmbd64.dll` 实际导出的 `mmbd_*` 私有 API（9 个）。
pub const MMBD_EXPECTED_EXPORTS: &[&str] = &[
    "mmbd_close",
    "mmbd_create_context",
    "mmbd_decrypt_unit",
    "mmbd_destroy_context",
    "mmbd_get_busenc",
    "mmbd_get_disc_id",
    "mmbd_get_mkb_version",
    "mmbd_get_version_string",
    "mmbd_open",
];

/// 期望导出符号全集（aacs + bdplus + mmbd，共 49 个；用于导出摘要/缺失报告）。
pub fn expected_exports() -> Vec<&'static str> {
    let mut all = Vec::with_capacity(
        AACS_EXPECTED_EXPORTS.len() + BDPLUS_EXPECTED_EXPORTS.len() + MMBD_EXPECTED_EXPORTS.len(),
    );
    all.extend_from_slice(AACS_EXPECTED_EXPORTS);
    all.extend_from_slice(BDPLUS_EXPECTED_EXPORTS);
    all.extend_from_slice(MMBD_EXPECTED_EXPORTS);
    all
}

/// 部署计划（纯路径；不表示文件已存在/已拷贝）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployPlan {
    /// 源：`<MakeMKV 目录>\libmmbd64.dll`。
    pub source: PathBuf,
    /// 目标：`<mpv.exe 所在目录>\libmmbd64.dll`。
    pub target: PathBuf,
    /// 可能的附加源文件（`EXTRA_DLLS`，同名部署到 mpv 目录）。
    pub extra_sources: Vec<PathBuf>,
}

/// 一次部署的预期结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployOutcome {
    /// 本次使用的部署计划。
    pub plan: DeployPlan,
    /// 目标文件是否本来就在位（幂等跳过）。
    pub already_in_place: bool,
    /// 是否真的发生了拷贝。
    pub copied: bool,
    /// 记录部署来源的 MakeMKV 版本（升级提示用）。
    pub makemkv_version: Option<String>,
    /// 部署 DLL 字节数（源与目标一致；供清单/命令层复用，避免重复读盘）。
    pub bytes: Option<u64>,
    /// 部署 DLL SHA256（与源一致；供清单/命令层复用）。
    pub sha256: Option<String>,
}

/// 源 DLL 只读预检结果（部署门禁通过后填充；用于记录到部署报告/清单）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDllInfo {
    /// 源 DLL 路径（`<MakeMKV 目录>\libmmbd64.dll`）。
    pub path: PathBuf,
    /// 源 DLL 字节数。
    pub bytes: u64,
    /// 源 DLL SHA256（64 位小写 hex）。
    pub sha256: String,
    /// PE 架构（门禁保证为 x64）。
    pub arch: pe::PeArch,
    /// 导出表查询结果（`wanted` = [`expected_exports`]）。
    pub exports: pe::ExportLookup,
}

impl SourceDllInfo {
    /// libaacs ABI 核心导出（[`AACS_REQUIRED_EXPORTS`]，两个）是否都在
    /// （预检通过后恒为 `true`，用于防御性断言/展示）。
    pub fn has_required_exports(&self) -> bool {
        AACS_REQUIRED_EXPORTS
            .iter()
            .all(|name| self.exports.contains(name))
    }

    /// 短 SHA256（前 16 位，用于 UI/日志摘要；完整值在 `sha256` 字段）。
    pub fn short_sha256(&self) -> &str {
        self.sha256.get(..16).unwrap_or(self.sha256.as_str())
    }

    /// 源 DLL 摘要（中文，含 size/sha256/架构/导出统计与核心符号）。
    pub fn summary_zh(&self) -> String {
        format!(
            "{DLL_NAME} {} 字节 / SHA256 {}… / {} / 命名导出 {} 个（含 aacs_open、aacs_decrypt_unit）",
            self.bytes,
            self.short_sha256(),
            self.arch.label(),
            self.exports.named_exports
        )
    }
}

/// 带源预检信息的部署报告（R71：部署 outcome + 源 DLL 结构摘要）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployReport {
    /// 部署结果（复制/幂等/字节数/SHA256）。
    pub outcome: DeployOutcome,
    /// 部署前只读预检得到的源 DLL 结构信息。
    pub source: SourceDllInfo,
}

/// 部署错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeployError {
    /// 历史兼容变体：R71 起部署已实现，不再产生（`commands` 的错误映射单测仍引用）。
    NotImplemented,
    /// 源 DLL 不存在（MakeMKV 未安装/安装不完整）。
    SourceMissing(PathBuf),
    /// 源 DLL 大小异常（0 或 ≤ [`MIN_SOURCE_BYTES`]），不是有效 LibMMBD。
    SourceTooSmall {
        /// 源文件路径。
        path: PathBuf,
        /// 实际字节数。
        bytes: u64,
        /// 安全下限。
        min_bytes: u64,
    },
    /// 源 DLL 大小超过安全上限，拒绝做全量哈希/部署（R73 Minor）。
    SourceTooLarge {
        /// 源文件路径。
        path: PathBuf,
        /// 实际字节数。
        bytes: u64,
        /// 安全上限。
        max_bytes: u64,
    },
    /// 源 DLL 不是 x64 PE（32 位/损坏），部署到 64 位 mpv 必然加载失败。
    SourceNotX64 {
        /// 源文件路径。
        path: PathBuf,
        /// 检测到的架构/原因（中文）。
        arch: String,
    },
    /// 源 DLL 的 PE 导出表解析失败（畸形/越界/超限），无法确认它是 LibMMBD。
    SourcePeError {
        /// 源文件路径。
        path: PathBuf,
        /// PE 解析错误说明（中文）。
        message: String,
    },
    /// 源 DLL 缺少 libaacs ABI 核心导出（不是有效 LibMMBD / 误拷了无关 DLL）。
    MissingAacsExports {
        /// 源文件路径。
        path: PathBuf,
        /// 缺失的必需符号。
        missing: Vec<String>,
        /// 导出表命名符号总数（0 表示没有导出表）。
        named_exports: usize,
    },
    /// mpv 目录不存在或不是应用可管理的目录。
    TargetDirMissing(PathBuf),
    /// 目标同名路径存在但不是普通文件（目录/链接等），不能安全替换。
    TargetNotFile(PathBuf),
    /// IO 错误（用字符串保存以便 `Clone`/序列化）。
    Io(String),
}

impl fmt::Display for DeployError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotImplemented => write!(formatter, "libmmbd 部署尚未实现"),
            Self::SourceMissing(path) => {
                write!(formatter, "LibMMBD 源文件不存在: {}", path.display())
            }
            Self::SourceTooSmall {
                path,
                bytes,
                min_bytes,
            } => write!(
                formatter,
                "LibMMBD 源文件 {} 只有 {bytes} 字节（安全下限 >{min_bytes} 字节）：\
                 不是有效的 LibMMBD（MakeMKV 安装不完整或误拷了无关文件），拒绝部署",
                path.display()
            ),
            Self::SourceTooLarge {
                path,
                bytes,
                max_bytes,
            } => write!(
                formatter,
                "LibMMBD 源文件 {} 有 {bytes} 字节（安全上限 {max_bytes} 字节）：\
                 远超真实 LibMMBD 大小（约 45 KB），疑似误选/损坏文件，拒绝做全量哈希并部署",
                path.display()
            ),
            Self::SourceNotX64 { path, arch } => write!(
                formatter,
                "LibMMBD 源文件 {} 不是 x64 PE（检测结果：{arch}）：\
                 32 位/损坏的 DLL 复制到 64 位 mpv 目录只会在运行时加载失败，拒绝部署",
                path.display()
            ),
            Self::SourcePeError { path, message } => write!(
                formatter,
                "解析 LibMMBD 源文件 {} 的 PE 导出表失败：{message}；\
                 无法确认它是 MakeMKV 的 LibMMBD，拒绝部署",
                path.display()
            ),
            Self::MissingAacsExports {
                path,
                missing,
                named_exports,
            } => write!(
                formatter,
                "LibMMBD 源文件 {} 缺少 libaacs ABI 核心导出：{}（导出表共 {} 个命名符号）：\
                 不是有效的 LibMMBD / 可能误拷了无关 DLL，拒绝部署",
                path.display(),
                missing.join(", "),
                named_exports
            ),
            Self::TargetDirMissing(path) => {
                write!(formatter, "mpv 目标目录不可用: {}", path.display())
            }
            Self::TargetNotFile(path) => write!(
                formatter,
                "LibMMBD 目标路径 {} 已存在但不是普通文件（目录/链接），拒绝替换",
                path.display()
            ),
            Self::Io(message) => write!(formatter, "libmmbd 部署 IO 错误: {message}"),
        }
    }
}

impl std::error::Error for DeployError {}

/// 计算部署计划（纯函数：只拼接路径，不读取文件系统）。
pub fn plan_deploy(mpv_dir: &Path, makemkv_dir: &Path) -> DeployPlan {
    DeployPlan {
        source: makemkv_dir.join(DLL_NAME),
        target: mpv_dir.join(DLL_NAME),
        extra_sources: EXTRA_DLLS
            .iter()
            .map(|name| makemkv_dir.join(name))
            .collect(),
    }
}

/// 部署前只读预检源 DLL：存在、大小 >10 KiB、x64 PE、导出表含 libaacs ABI 核心符号。
///
/// 纯只读：只读文件元数据/PE 头/资源表/导出表 + 流式 SHA256（不 `LoadLibrary`、不执行 DLL）。
/// 任一检查失败返回明确 [`DeployError`]（调用方据此拒绝部署，不写任何文件）。
pub fn inspect_source_dll(path: &Path) -> Result<SourceDllInfo, DeployError> {
    let metadata = fs::metadata(path).map_err(|error| {
        // R73 Minor：只有「不存在」才是 SourceMissing；权限/IO 等错误必须如实报告，
        // 否则会让用户误以为 MakeMKV 未安装。
        if error.kind() == std::io::ErrorKind::NotFound {
            DeployError::SourceMissing(path.to_path_buf())
        } else {
            DeployError::Io(format!(
                "读取 LibMMBD 源文件 {} 元数据失败：{error}",
                path.display()
            ))
        }
    })?;
    if !metadata.is_file() {
        return Err(DeployError::SourceMissing(path.to_path_buf()));
    }
    let bytes = metadata.len();
    // 真实 LibMMBD 约 45 KB；0 字节/小文件都视为安装不完整或误拷。
    if bytes <= MIN_SOURCE_BYTES {
        return Err(DeployError::SourceTooSmall {
            path: path.to_path_buf(),
            bytes,
            min_bytes: MIN_SOURCE_BYTES,
        });
    }
    // R73 Minor：超大文件不做全量 SHA256（避免误选大文件时长时间占用/读盘）。
    if bytes > MAX_SOURCE_BYTES {
        return Err(DeployError::SourceTooLarge {
            path: path.to_path_buf(),
            bytes,
            max_bytes: MAX_SOURCE_BYTES,
        });
    }
    let arch = match pe::arch_of(path) {
        Some(arch) => arch,
        None => {
            return Err(DeployError::SourceNotX64 {
                path: path.to_path_buf(),
                arch: "无法解析（不是有效 PE 文件，可能已损坏）".to_string(),
            });
        }
    };
    if !arch.is_x64() {
        return Err(DeployError::SourceNotX64 {
            path: path.to_path_buf(),
            arch: arch.label().to_string(),
        });
    }
    let wanted = expected_exports();
    let exports = pe::export_names(path, &wanted).map_err(|error| DeployError::SourcePeError {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let missing: Vec<String> = AACS_REQUIRED_EXPORTS
        .iter()
        .filter(|name| !exports.contains(name))
        .map(|name| (*name).to_string())
        .collect();
    if !missing.is_empty() {
        return Err(DeployError::MissingAacsExports {
            path: path.to_path_buf(),
            missing,
            named_exports: exports.named_exports,
        });
    }
    let sha256 = downloader::sha256_file(path)
        .map_err(|error| DeployError::Io(format!("读取源 DLL SHA256 失败：{error}")))?;
    Ok(SourceDllInfo {
        path: path.to_path_buf(),
        bytes,
        sha256,
        arch,
        exports,
    })
}

/// 带门禁与结构报告的 LibMMBD 部署（R71 入口；R72 起与生产链路共用同一门禁实现）。
///
/// 流程：目标目录校验 → [`crate::deps::installer::deploy_libmmbd_versioned_report`]
/// （首步 [`inspect_source_dll`] 只读预检：失败即返回、不写任何文件；通过后复制/临时文件校验/
/// `.bak` 回滚）→ 返回 [`DeployReport`]（outcome 里含 size/SHA256，`source` 里含架构/导出摘要）。
pub fn deploy_libmmbd_checked(
    mpv_dir: &Path,
    makemkv_dir: &Path,
) -> Result<DeployReport, DeployError> {
    // 目标目录先给出可读错误（与 R71 行为一致）；真正的**部署门禁**在
    // `installer::deploy_libmmbd_versioned_report` 的第一步（源 DLL 只读结构预检），
    // 与生产命令链路（`Installer::deploy_libmmbd`）共用同一实现，避免门禁漂移（R72）。
    if !mpv_dir.is_dir() {
        return Err(DeployError::TargetDirMissing(mpv_dir.to_path_buf()));
    }
    crate::deps::installer::deploy_libmmbd_versioned_report(mpv_dir, makemkv_dir, None)
}

/// 把 MakeMKV 的 `libmmbd64.dll` 部署到 mpv 目录（R71 起带部署前结构门禁）。
///
/// 行为：预检失败 → 明确错误且不写盘；目标已一致（size + SHA256）→ 幂等返回；
/// 否则复制到临时文件校验后原子替换，旧文件备份为 `libmmbd64.dll.bak`（失败回滚）。
pub fn deploy_libmmbd(mpv_dir: &Path, makemkv_dir: &Path) -> Result<DeployOutcome, DeployError> {
    deploy_libmmbd_checked(mpv_dir, makemkv_dir).map(|report| report.outcome)
}

/// mpv 的可部署目录：只有应用管理的依赖目录/便携目录才允许写（PATH/开发期目录不碰）。
pub fn deployable_mpv_dir(mpv: Option<&MpvLocation>) -> Option<PathBuf> {
    let location = mpv?;
    if !location.source.is_deployable() {
        return None;
    }
    location.dir().map(Path::to_path_buf)
}

/// 探测 LibMMBD：源 DLL 预检、mpv 目录是否已部署、源/目标漂移（**只读**）。
#[cfg(windows)]
pub fn probe(makemkv: Option<&MakeMkvInstall>, mpv: Option<&MpvLocation>) -> ProbeResult {
    let Some(install) = makemkv else {
        return ProbeResult::new(
            ID,
            ProbeState::Missing,
            "未找到 MakeMKV，LibMMBD 不可用（BD/UHD 实时解密需要 MakeMKV 的 libmmbd64.dll）",
        );
    };
    let makemkv_version = install.effective_version().map(str::to_string);
    let Some(source) = install.libmmbd.as_ref() else {
        return ProbeResult::new(
            ID,
            ProbeState::Warn,
            format!(
                "MakeMKV 安装目录缺少 {DLL_NAME}（可能安装不完整或版本过旧）；无法部署 LibMMBD 实时解密"
            ),
        )
        .with_path(install.dir.clone());
    };

    // 部署门禁同源预检：源无效时直接 Warn（即使目标目录里有一份同名文件也不可信）。
    let source_info = match inspect_source_dll(source) {
        Ok(info) => info,
        Err(error) => {
            let mut result = ProbeResult::new(
                ID,
                ProbeState::Warn,
                format!(
                    "MakeMKV 的 {DLL_NAME} 未通过部署前 ABI 预检：{error}；\
                     不会部署（BD/UHD 实时解密不可用，建议重装 MakeMKV ≥ v{}）",
                    crate::deps::makemkv::MIN_VERSION
                ),
            )
            .with_path(source.clone());
            if let Some(version) = makemkv_version {
                result = result.with_version(version);
            }
            return result;
        }
    };

    let mut result = match deployable_mpv_dir(mpv) {
        None => ProbeResult::new(
            ID,
            ProbeState::Warn,
            format!(
                "已找到 {}（{}），但未安装应用管理的 mpv（或无 mpv 目录），暂无法部署",
                DLL_NAME,
                source_info.summary_zh()
            ),
        )
        .with_path(source.clone()),
        Some(mpv_dir) => probe_deployed_target(&mpv_dir, &source_info),
    };
    if let Some(version) = makemkv_version {
        result = result.with_version(version);
    }
    result
}

/// 目标状态的漂移检测：`size + mtime` 优先，必要时比内容 SHA256（同大小升级不漏检）。
#[cfg(windows)]
fn probe_deployed_target(mpv_dir: &Path, source: &SourceDllInfo) -> ProbeResult {
    let target = mpv_dir.join(DLL_NAME);
    let metadata = match fs::metadata(&target) {
        Ok(metadata) => metadata,
        Err(_) => {
            return ProbeResult::new(
                ID,
                ProbeState::Warn,
                format!(
                    "可部署：{} 已通过 ABI 预检（{}），尚未复制到 mpv 目录",
                    DLL_NAME,
                    source.summary_zh()
                ),
            )
            .with_path(source.path.clone());
        }
    };
    if !metadata.is_file() {
        return ProbeResult::new(
            ID,
            ProbeState::Warn,
            format!("mpv 目录的 {DLL_NAME} 不是普通文件（目录/链接），需清理后重新部署"),
        )
        .with_path(target);
    }
    let target_bytes = metadata.len();
    if target_bytes == 0 {
        return ProbeResult::new(
            ID,
            ProbeState::Warn,
            format!("mpv 目录的 {DLL_NAME} 为 0 字节（部署/拷贝不完整），需重新部署"),
        )
        .with_path(target);
    }
    if target_bytes != source.bytes {
        return ProbeResult::new(
            ID,
            ProbeState::Warn,
            format!(
                "已部署到 mpv 目录，但目标大小（{target_bytes} 字节）与 MakeMKV 源（{} 字节）\
                 不一致：MakeMKV 升级或拷贝不完整，需重新部署 {DLL_NAME}",
                source.bytes
            ),
        )
        .with_path(target);
    }

    // 大小一致：先比 mtime（快速路径），时间戳不同再比内容 SHA256（避免同字节数升级漏检）。
    let source_mtime = fs::metadata(&source.path)
        .and_then(|metadata| metadata.modified())
        .ok();
    let target_mtime = metadata.modified().ok();
    let mtime_matches =
        matches!((source_mtime, target_mtime), (Some(left), Some(right)) if left == right);
    if mtime_matches {
        return ProbeResult::new(
            ID,
            ProbeState::Ok,
            format!(
                "已部署到 mpv 目录（{DLL_NAME}，{target_bytes} 字节；大小与修改时间一致；\
                 源已通过 ABI 预检）"
            ),
        )
        .with_path(target);
    }
    let target_sha256 = match downloader::sha256_file(&target) {
        Ok(sha256) => sha256,
        Err(error) => {
            return ProbeResult::new(
                ID,
                ProbeState::Warn,
                format!(
                    "已部署到 mpv 目录，但无法读取目标 {DLL_NAME} 计算 SHA256（{error}）：\
                     无法确认是否与 MakeMKV 源一致，建议重新部署"
                ),
            )
            .with_path(target);
        }
    };
    if target_sha256.eq_ignore_ascii_case(&source.sha256) {
        ProbeResult::new(
            ID,
            ProbeState::Ok,
            format!(
                "已部署到 mpv 目录（{DLL_NAME}，{target_bytes} 字节；大小一致、内容 SHA256 一致\
                 （仅时间戳变化，无需重新部署））"
            ),
        )
        .with_path(target)
    } else {
        ProbeResult::new(
            ID,
            ProbeState::Warn,
            format!(
                "已部署到 mpv 目录，但目标内容 SHA256 与 MakeMKV 源不一致（大小同为 {target_bytes} 字节）：\
                 MakeMKV 可能已升级/重新安装，需重新部署 {DLL_NAME}"
            ),
        )
        .with_path(target)
    }
}

/// Linux：只探测系统库，不要求 MakeMKV 目录的 Windows DLL，也不往 mpv 目录复制任何文件。
///
/// libbluray 在 Linux 由动态链接器按 soname 加载 `libmmbd.so.0`（或 `.so`），因此探测只需
/// 只读检查标准库目录；安装/升级由发行版包管理器负责（与应用托管 DLL 的 Windows 语义不同）。
#[cfg(not(windows))]
pub fn probe(_makemkv: Option<&MakeMkvInstall>, _mpv: Option<&MpvLocation>) -> ProbeResult {
    match locate_system_libmmbd() {
        Some(path) => ProbeResult::new(
            ID,
            ProbeState::Ok,
            format!(
                "已找到系统 LibMMBD：{}（libbluray 由动态链接器从系统库目录加载 \
                 libmmbd.so.0 / libmmbd.so，无需复制到 mpv 目录）",
                path.display()
            ),
        )
        .with_path(path),
        None => ProbeResult::new(
            ID,
            ProbeState::Missing,
            format!(
                "未找到 LibMMBD 系统库（已查：{} 下的 libmmbd.so.0 / libmmbd.so）。\
                 Linux 上 libbluray 直接从系统库加载，**不需要**把 Windows libmmbd64.dll \
                 复制到 mpv 目录；BD/UHD 实时解密请安装提供 LibMMBD 的 MakeMKV/发行版组件",
                LINUX_LIBMMBD_DIRS.join("、")
            ),
        ),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::deps::makemkv::{InstallSource, inspect_dir};
    use crate::deps::mpv::MpvSource;
    use crate::deps::pe::test_fixtures::{
        PeBuilder, libmmbd_dll, libmmbd_dll_with_exports, pe_with_padded_exports,
    };
    use crate::deps::pe::{MACHINE_X64, MACHINE_X86};
    use crate::deps::test_support::TempDir;
    use std::time::{Duration, SystemTime};

    fn fake_mpv(dir: &Path, source: MpvSource) -> MpvLocation {
        MpvLocation {
            exe: dir.join("mpv.exe"),
            source,
            version_dir: Some("0.42.0".to_string()),
        }
    }

    /// 构造有效的 MakeMKV 安装夹具（makemkvcon64.exe 占位 + 合法 libmmbd64.dll）。
    fn valid_install(dir: PathBuf, dll: &[u8]) -> MakeMkvInstall {
        std::fs::create_dir_all(&dir).expect("创建 makemkv 目录");
        std::fs::write(dir.join("makemkvcon64.exe"), b"stub").expect("写 makemkvcon 占位");
        std::fs::write(dir.join(DLL_NAME), dll).expect("写 libmmbd 夹具");
        inspect_dir(dir, Some("2.0.0".to_string()), InstallSource::DefaultDir)
            .expect("应构造出 MakeMKV 安装")
    }

    /// 设置文件修改时间（漂移检测单测用；Windows NTFS 支持）。
    fn set_mtime(path: &Path, seconds_ago: u64) {
        set_mtime_to(path, SystemTime::now() - Duration::from_secs(seconds_ago));
    }

    /// 把文件修改时间设置为指定时刻（用于构造「源/目标 mtime 完全一致」场景）。
    fn set_mtime_to(path: &Path, time: SystemTime) {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("打开文件设置 mtime");
        file.set_modified(time).expect("设置 mtime");
    }

    #[test]
    fn plan_deploy_is_pure_path_math() {
        let plan = plan_deploy(
            Path::new(r"C:\Users\me\AppData\Local\Blushift\deps\mpv\0.42.0"),
            Path::new(r"C:\Program Files (x86)\MakeMKV"),
        );
        assert_eq!(
            plan.source,
            PathBuf::from(r"C:\Program Files (x86)\MakeMKV").join(DLL_NAME)
        );
        assert_eq!(
            plan.target,
            PathBuf::from(r"C:\Users\me\AppData\Local\Blushift\deps\mpv\0.42.0").join(DLL_NAME)
        );
        assert!(plan.extra_sources.is_empty());
    }

    // ─── 源 DLL 预检 ─────────────────────────────────────────────────────

    #[test]
    fn inspect_source_accepts_real_makemkv_export_set() {
        let root = TempDir::new("libmmbd-preflight-ok");
        let path = root.write(DLL_NAME, &libmmbd_dll());
        let info = inspect_source_dll(&path).expect("合法 LibMMBD 夹具应通过预检");
        assert_eq!(info.bytes, libmmbd_dll().len() as u64);
        assert!(info.bytes > MIN_SOURCE_BYTES);
        assert_eq!(info.arch, pe::PeArch::X64);
        assert_eq!(info.sha256, downloader::sha256_file(&path).unwrap());
        assert_eq!(info.exports.named_exports, expected_exports().len());
        assert!(
            info.exports.missing.is_empty(),
            "{:?}",
            info.exports.missing
        );
        assert!(info.has_required_exports());
        assert!(info.summary_zh().contains("aacs_open"));
    }

    #[test]
    fn inspect_source_rejects_missing_tiny_and_corrupt_files() {
        let root = TempDir::new("libmmbd-preflight-missing");
        let missing = root.path().join(DLL_NAME);
        assert!(matches!(
            inspect_source_dll(&missing),
            Err(DeployError::SourceMissing(_))
        ));

        let tiny = root.write("tiny.dll", b"dll");
        assert!(matches!(
            inspect_source_dll(&tiny),
            Err(DeployError::SourceTooSmall { bytes: 3, .. })
        ));

        let empty = root.write("empty.dll", b"");
        assert!(matches!(
            inspect_source_dll(&empty),
            Err(DeployError::SourceTooSmall { bytes: 0, .. })
        ));

        let exactly_min = root.write("min.dll", &vec![0u8; MIN_SOURCE_BYTES as usize]);
        assert!(matches!(
            inspect_source_dll(&exactly_min),
            Err(DeployError::SourceTooSmall { .. })
        ));

        let corrupt = root.write("corrupt.dll", &vec![0xAB; MIN_SOURCE_BYTES as usize + 1]);
        assert!(matches!(
            inspect_source_dll(&corrupt),
            Err(DeployError::SourceNotX64 { .. })
        ));
    }

    /// Minor R73：超过安全上限的「源 DLL」必须在流式 SHA256 之前被拒绝。
    #[test]
    fn inspect_source_rejects_oversized_file_before_hashing() {
        let root = TempDir::new("libmmbd-preflight-large");
        let path = root.path().join("huge.dll");
        // 稀疏文件：只设置逻辑长度，不真实写入 64 MiB 数据。
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_SOURCE_BYTES + 1).unwrap();
        drop(file);
        let error = inspect_source_dll(&path).unwrap_err();
        assert!(
            matches!(
                error,
                DeployError::SourceTooLarge {
                    bytes,
                    max_bytes,
                    ..
                } if bytes == MAX_SOURCE_BYTES + 1 && max_bytes == MAX_SOURCE_BYTES
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("上限"), "{error}");
    }

    #[test]
    fn inspect_source_rejects_non_x64_dll() {
        let root = TempDir::new("libmmbd-preflight-x86");
        let bytes = pe_with_padded_exports(MACHINE_X86, &expected_exports(), 11 * 1024);
        let path = root.write(DLL_NAME, &bytes);
        let error = inspect_source_dll(&path).unwrap_err();
        assert!(
            matches!(error, DeployError::SourceNotX64 { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("32 位 x86"), "{error}");
    }

    #[test]
    fn inspect_source_rejects_dll_without_export_table() {
        let root = TempDir::new("libmmbd-preflight-no-exports");
        // >10 KiB 的合法 x64 PE，但没有任何导出表。
        let mut builder = PeBuilder::new(MACHINE_X64);
        builder.place(&vec![0u8; 11 * 1024], 4);
        let path = root.write(DLL_NAME, &builder.finish());
        let error = inspect_source_dll(&path).unwrap_err();
        assert!(
            matches!(
                error,
                DeployError::MissingAacsExports {
                    named_exports: 0,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn inspect_source_rejects_dll_missing_aacs_core_symbols() {
        let root = TempDir::new("libmmbd-preflight-missing-aacs");
        // 只有 aacs_open，缺 aacs_decrypt_unit。
        let only_open = root.write("only-open.dll", &libmmbd_dll_with_exports(&["aacs_open"]));
        let error = inspect_source_dll(&only_open).unwrap_err();
        match &error {
            DeployError::MissingAacsExports { missing, .. } => {
                assert_eq!(missing, &vec!["aacs_decrypt_unit".to_string()]);
            }
            other => panic!("错误类型不符: {other:?}"),
        }
        assert!(error.to_string().contains("aacs_decrypt_unit"), "{error}");

        // 只有无关符号。
        let unrelated = root.write("unrelated.dll", &libmmbd_dll_with_exports(&["mmbd_open"]));
        assert!(matches!(
            inspect_source_dll(&unrelated),
            Err(DeployError::MissingAacsExports { .. })
        ));
    }

    // ─── 部署（带门禁）────────────────────────────────────────────────────

    #[test]
    fn deploy_checked_copies_and_reports_source_metadata() {
        let root = TempDir::new("libmmbd-deploy-checked");
        let makemkv_dir = root.mkdir("makemkv");
        let dll = libmmbd_dll();
        valid_install(makemkv_dir.clone(), &dll);
        let mpv_dir = root.mkdir("mpv");

        let report = deploy_libmmbd_checked(&mpv_dir, &makemkv_dir).expect("应部署成功");
        assert!(report.outcome.copied && !report.outcome.already_in_place);
        assert_eq!(report.outcome.bytes, Some(dll.len() as u64));
        assert_eq!(
            report.outcome.sha256.as_deref(),
            Some(report.source.sha256.as_str())
        );
        assert_eq!(report.source.bytes, dll.len() as u64);
        assert_eq!(
            report.source.exports.named_exports,
            expected_exports().len()
        );
        assert_eq!(fs::read(mpv_dir.join(DLL_NAME)).unwrap(), dll);

        // 幂等：第二次不再拷贝，outcome 仍带 size/SHA256。
        let again = deploy_libmmbd_checked(&mpv_dir, &makemkv_dir).expect("幂等部署应成功");
        assert!(again.outcome.already_in_place && !again.outcome.copied);
        assert_eq!(
            again.outcome.sha256.as_deref(),
            Some(report.source.sha256.as_str())
        );
    }

    #[test]
    fn deploy_checked_rejects_invalid_source_without_writing() {
        let root = TempDir::new("libmmbd-deploy-gate");
        let makemkv_dir = root.mkdir("makemkv");
        let mpv_dir = root.mkdir("mpv");
        // 源 DLL 只有 20 字节：门禁拒绝。
        root.write("makemkv/makemkvcon64.exe", b"stub");
        root.write("makemkv/libmmbd64.dll", b"this-is-not-a-libmmbd");

        assert!(matches!(
            deploy_libmmbd_checked(&mpv_dir, &makemkv_dir),
            Err(DeployError::SourceTooSmall { .. })
        ));
        assert!(!mpv_dir.join(DLL_NAME).exists(), "门禁失败不得写目标");
        assert!(!mpv_dir.join("libmmbd64.dll.bak").exists());
    }

    #[test]
    fn deploy_checked_requires_target_directory() {
        let root = TempDir::new("libmmbd-deploy-no-target");
        let makemkv_dir = root.mkdir("makemkv");
        valid_install(makemkv_dir.clone(), &libmmbd_dll());
        let missing_mpv = root.path().join("missing-mpv");
        assert!(matches!(
            deploy_libmmbd_checked(&missing_mpv, &makemkv_dir),
            Err(DeployError::TargetDirMissing(_))
        ));
    }

    // ─── 探测 / 漂移检测 ─────────────────────────────────────────────────

    #[test]
    fn probe_missing_makemkv_is_missing() {
        let result = probe(None, None);
        assert_eq!(result.id, ID);
        assert_eq!(result.state, ProbeState::Missing);
    }

    #[test]
    fn probe_source_without_mpv_is_warn() {
        let root = TempDir::new("libmmbd-no-mpv");
        let makemkv_dir = root.mkdir("makemkv");
        let install = valid_install(makemkv_dir.clone(), &libmmbd_dll());

        let result = probe(Some(&install), None);
        assert_eq!(result.state, ProbeState::Warn);
        assert_eq!(result.path, Some(makemkv_dir.join(DLL_NAME)));
        assert_eq!(result.version.as_deref(), Some("2.0.0"));
    }

    #[test]
    fn probe_not_yet_deployed_is_warn_then_ok_after_manual_placement() {
        let root = TempDir::new("libmmbd-deploy-state");
        let makemkv_dir = root.mkdir("makemkv");
        let mpv_dir = root.mkdir("mpv");
        root.write("mpv/mpv.exe", b"stub");
        let dll = libmmbd_dll();
        let install = valid_install(makemkv_dir.clone(), &dll);
        let mpv = fake_mpv(&mpv_dir, MpvSource::Installed);

        let before = probe(Some(&install), Some(&mpv));
        assert_eq!(before.state, ProbeState::Warn, "{before:?}");
        assert!(before.detail.contains("可部署"), "{}", before.detail);

        // 模拟「已部署」（内容一致；只改 mtime 不应误报）。
        root.write("mpv/libmmbd64.dll", &dll);
        let deployed = mpv_dir.join(DLL_NAME);
        set_mtime(&deployed, 30);
        let after = probe(Some(&install), Some(&mpv));
        assert_eq!(after.state, ProbeState::Ok, "{after:?}");
        assert_eq!(after.path, Some(deployed));
    }

    #[test]
    fn probe_path_mpv_is_not_a_deploy_target() {
        let root = TempDir::new("libmmbd-path-mpv");
        let makemkv_dir = root.mkdir("makemkv");
        let mpv_dir = root.mkdir("pathbin");
        root.write("pathbin/mpv.exe", b"stub");
        let install = valid_install(makemkv_dir.clone(), &libmmbd_dll());
        let mpv = fake_mpv(&mpv_dir, MpvSource::Path);

        let result = probe(Some(&install), Some(&mpv));
        assert_eq!(result.state, ProbeState::Warn);
        assert!(
            result.detail.contains("未安装应用管理的 mpv"),
            "{}",
            result.detail
        );
    }

    #[test]
    fn probe_deployed_size_mismatch_is_warn() {
        let root = TempDir::new("libmmbd-size-mismatch");
        let makemkv_dir = root.mkdir("makemkv");
        let mpv_dir = root.mkdir("mpv");
        root.write("mpv/mpv.exe", b"stub");
        let install = valid_install(makemkv_dir.clone(), &libmmbd_dll());
        // 目标副本是旧版/截断的：大小与源不一致 → Warn 提示重新部署（不能报 Ok）。
        root.write(
            "mpv/libmmbd64.dll",
            &pe_with_padded_exports(MACHINE_X64, &[], 8 * 1024),
        );
        let mpv = fake_mpv(&mpv_dir, MpvSource::Installed);

        let result = probe(Some(&install), Some(&mpv));
        assert_eq!(result.state, ProbeState::Warn, "{result:?}");
        assert!(result.detail.contains("不一致"), "{}", result.detail);
        assert!(result.detail.contains("重新部署"), "{}", result.detail);
        assert_eq!(result.path, Some(mpv_dir.join(DLL_NAME)));
    }

    #[test]
    fn probe_zero_byte_deployed_target_is_warn() {
        let root = TempDir::new("libmmbd-zero-target");
        let makemkv_dir = root.mkdir("makemkv");
        let mpv_dir = root.mkdir("mpv");
        root.write("mpv/mpv.exe", b"stub");
        let install = valid_install(makemkv_dir.clone(), &libmmbd_dll());
        root.write("mpv/libmmbd64.dll", b"");
        let mpv = fake_mpv(&mpv_dir, MpvSource::Installed);

        let result = probe(Some(&install), Some(&mpv));
        assert_eq!(result.state, ProbeState::Warn, "{result:?}");
        assert!(result.detail.contains("0 字节"), "{}", result.detail);
    }

    #[test]
    fn probe_same_size_but_changed_content_is_warn() {
        let root = TempDir::new("libmmbd-same-size-upgrade");
        let makemkv_dir = root.mkdir("makemkv");
        let mpv_dir = root.mkdir("mpv");
        root.write("mpv/mpv.exe", b"stub");
        let source_bytes = libmmbd_dll();
        let install = valid_install(makemkv_dir.clone(), &source_bytes);

        // 目标与源同大小、不同内容（模拟「同字节数的 MakeMKV 小版本升级」）。
        let mut deployed_bytes = source_bytes.clone();
        deployed_bytes[0x300] ^= 0xFF;
        root.write("mpv/libmmbd64.dll", &deployed_bytes);
        // mtime 不同，触发内容 SHA256 比较。
        set_mtime(&makemkv_dir.join(DLL_NAME), 60);
        set_mtime(&mpv_dir.join(DLL_NAME), 5);

        let mpv = fake_mpv(&mpv_dir, MpvSource::Installed);
        let result = probe(Some(&install), Some(&mpv));
        assert_eq!(result.state, ProbeState::Warn, "{result:?}");
        assert!(result.detail.contains("SHA256"), "{}", result.detail);
        assert!(result.detail.contains("重新部署"), "{}", result.detail);
    }

    #[test]
    fn probe_same_size_same_content_different_mtime_is_ok() {
        let root = TempDir::new("libmmbd-same-content");
        let makemkv_dir = root.mkdir("makemkv");
        let mpv_dir = root.mkdir("mpv");
        root.write("mpv/mpv.exe", b"stub");
        let dll = libmmbd_dll();
        let install = valid_install(makemkv_dir.clone(), &dll);
        root.write("mpv/libmmbd64.dll", &dll);
        set_mtime(&makemkv_dir.join(DLL_NAME), 120);
        set_mtime(&mpv_dir.join(DLL_NAME), 3);

        let mpv = fake_mpv(&mpv_dir, MpvSource::Installed);
        let result = probe(Some(&install), Some(&mpv));
        assert_eq!(result.state, ProbeState::Ok, "{result:?}");
        assert!(result.detail.contains("SHA256 一致"), "{}", result.detail);
    }

    #[test]
    fn probe_same_size_and_mtime_uses_fast_path_ok() {
        let root = TempDir::new("libmmbd-same-mtime");
        let makemkv_dir = root.mkdir("makemkv");
        let mpv_dir = root.mkdir("mpv");
        root.write("mpv/mpv.exe", b"stub");
        let dll = libmmbd_dll();
        let install = valid_install(makemkv_dir.clone(), &dll);
        root.write("mpv/libmmbd64.dll", &dll);
        // 源/目标 mtime 完全一致（例如用户手工复制后保留了时间戳）。
        let shared_mtime = SystemTime::now() - Duration::from_secs(45);
        set_mtime_to(&makemkv_dir.join(DLL_NAME), shared_mtime);
        set_mtime_to(&mpv_dir.join(DLL_NAME), shared_mtime);

        let mpv = fake_mpv(&mpv_dir, MpvSource::Installed);
        let result = probe(Some(&install), Some(&mpv));
        assert_eq!(result.state, ProbeState::Ok, "{result:?}");
        assert!(result.detail.contains("修改时间一致"), "{}", result.detail);
    }

    #[test]
    fn probe_invalid_source_abi_is_warn() {
        let root = TempDir::new("libmmbd-invalid-source");
        let makemkv_dir = root.mkdir("makemkv");
        let mpv_dir = root.mkdir("mpv");
        root.write("mpv/mpv.exe", b"stub");
        // 源 DLL 不是有效 PE（模拟误拷/损坏）：即使目标目录里有同名文件也不能报 Ok。
        root.write("makemkv/makemkvcon64.exe", b"stub");
        root.write("makemkv/libmmbd64.dll", b"definitely-not-a-libmmbd");
        root.write("mpv/libmmbd64.dll", b"definitely-not-a-libmmbd");
        let install = inspect_dir(
            makemkv_dir,
            Some("2.0.0".to_string()),
            InstallSource::DefaultDir,
        )
        .unwrap();
        let mpv = fake_mpv(&mpv_dir, MpvSource::Installed);

        let result = probe(Some(&install), Some(&mpv));
        assert_eq!(result.state, ProbeState::Warn, "{result:?}");
        assert!(result.detail.contains("ABI 预检"), "{}", result.detail);
    }
}

/// Linux 专属：系统 `libmmbd.so.0` / `libmmbd.so` 发现（不依赖 Windows DLL 复制）。
#[cfg(all(test, not(windows)))]
mod linux_tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    #[test]
    fn linux_system_libmmbd_is_found_by_soname_without_mpv_deploy() {
        let root = TempDir::new("libmmbd-linux");
        let first = root.mkdir("lib1");
        let second = root.mkdir("lib2");
        // 第一个目录只有无关库；第二个目录有 soname。
        std::fs::write(first.join("libaacs.so.0"), b"aacs").unwrap();
        std::fs::write(second.join("libmmbd.so.0"), b"mmbd").unwrap();
        assert_eq!(
            find_libmmbd_in_dirs(&[first.clone(), second.clone()], &LINUX_LIBMMBD_NAMES),
            Some(second.join("libmmbd.so.0"))
        );
        // 只有开发包 `.so`（无 soname）也接受。
        let third = root.mkdir("lib3");
        std::fs::write(third.join("libmmbd.so"), b"mmbd").unwrap();
        assert_eq!(
            find_libmmbd_in_dirs(&[third.clone()], &LINUX_LIBMMBD_NAMES),
            Some(third.join("libmmbd.so"))
        );
        // 无关目录不命中。
        assert!(find_libmmbd_in_dirs(&[first], &LINUX_LIBMMBD_NAMES).is_none());
        // Linux 探测不需要 MakeMKV/mpv 参数；未安装时是 Missing 而不是崩溃。
        let result = probe(None, None);
        assert!(matches!(result.state, ProbeState::Ok | ProbeState::Missing));
    }
}
