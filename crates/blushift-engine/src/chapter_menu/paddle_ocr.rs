//! 可选增强 OCR：PaddleOCR **PP-OCRv6 small**（纯 Rust `pure-onnx-ocr` / tract）。
//!
//! # 定位
//!
//! 默认安装包**不包含**模型；Windows 内置 OCR（[`super::ocr`]）仍是开箱即用路径。
//! 本模块提供：
//! - 模型状态（[`status_with_override`]）：是否可用、模型目录、缺失/损坏文件、版本、
//!   预计下载大小（**只读本地文件系统，绝不联网**）；
//! - 显式安装（[`install_models_with`]）：只有命令 `chapter_ocr_install_models` 会调用，
//!   用 `deps::downloader` 流式下载到 staging → 大小/ONNX 魔数/YAML 标记校验 →
//!   备份旧文件 → 原子替换；失败/取消**保留旧模型**；
//! - Paddle OCR 执行（[`ocr_chapter_names`]）与 polygon → [`super::ocr::OcrLine`] 转换，
//!   之后按 Paddle 区域的坐标配对编号与标题，未识别到编号时复用 Windows OCR 的选名规则。
//!
//! # 模型与路径
//!
//! 目录布局（与 HF 仓库同名）：
//!
//! ```text
//! <deps>\paddleocr\PP-OCRv6_small_det\{inference.onnx,inference.yml}
//! <deps>\paddleocr\PP-OCRv6_small_rec\{inference.onnx,inference.yml}
//! ```
//!
//! `<deps>` 优先 `%LOCALAPPDATA%\Blushift\deps`，缺失时回退便携 `<exe>\data\deps`。
//! 显式覆盖 `BLUSHIFT_PADDLEOCR_MODELS=<paddleocr 根目录>`（仅读取；覆盖存在时不自动安装，
//! 避免测试/运维配置被安装命令悄悄改写）。
//!
//! # 安全边界
//!
//! - **不自动联网**：本模块任何状态查询/OCR 都不发请求；只有安装入口会下载；
//! - 下载固定 HTTPS URL（HuggingFace `PaddlePaddle/PP-OCRv6_small_{det,rec}_onnx`）；
//! - 校验真实文件大小区间、扩展名、ONNX protobuf 魔数（首字节 `0x08` = ir_version）、
//!   YAML UTF-8/模型名标记，拒绝 HTML 登录页/半截文件；
//! - 只有全部 4 个文件下载并校验通过后才一次性替换；任一步失败保留旧模型；
//! - 单测通过 `HttpFetcher` 注入 mock（零网络、零用户目录），真实下载测试 `#[ignore]` +
//!   `BLUSHIFT_PADDLEOCR_REAL_TEST=1` 门禁。

use std::path::{Path, PathBuf};
#[cfg(feature = "ocr")]
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
#[cfg(feature = "ocr")]
use std::time::SystemTime;

#[cfg(feature = "ocr")]
use pure_onnx_ocr::{OcrEngine, OcrEngineBuilder};
use serde::Serialize;

use crate::deps::CancelToken;
use crate::deps::downloader::{
    DownloadError, DownloadOptions, DownloadRequest, HttpFetcher, UreqFetcher, download_with_cancel,
};
use crate::deps::env::ProbeEnv;

use super::ocr::{self, CandidateSource, ChapterNameCandidate, OcrLine, OcrWord};
use super::{coded, codes};

/// 引擎标识（DTO `engine` 字段；与 Windows OCR 的 `"windows"` 对应）。
pub const ENGINE_ID: &str = "paddle";
const COMPILED_IN: bool = cfg!(feature = "ocr");
/// 模型版本（目录名 + 展示用）。
pub const MODEL_VERSION: &str = "PP-OCRv6_small";
/// deps 下的组件目录名。
pub const MODEL_COMPONENT: &str = "paddleocr";
/// det 模型目录名（HuggingFace 仓库名）。
pub const DET_MODEL_DIR: &str = "PP-OCRv6_small_det";
/// rec 模型目录名（HuggingFace 仓库名）。
pub const REC_MODEL_DIR: &str = "PP-OCRv6_small_rec";
/// PaddleOCR 3.x 推理模型文件名。
pub const MODEL_FILE_NAME: &str = "inference.onnx";
/// PaddleOCR 3.x 模型配置（含预处理/字典）文件名。
pub const CONFIG_FILE_NAME: &str = "inference.yml";
/// 显式模型根覆盖（只读；安装命令拒绝在覆盖生效时写入）。
pub const MODELS_ENV_OVERRIDE: &str = "BLUSHIFT_PADDLEOCR_MODELS";
/// 安装命令整体超时（下载 4 个文件约 31 MB；慢网最多 15 分钟）。
pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// 预计下载字节数（HF 2026-12 实测：det onnx 9,880,512 + det yml 885 +
/// rec onnx 21,159,378 + rec yml 150,579）。
pub const EXPECTED_DOWNLOAD_BYTES: u64 = 9_880_512 + 885 + 21_159_378 + 150_579;

/// 下载 URL（固定 HuggingFace 仓库；不在安装入口之外使用）。
pub const DET_ONNX_URL: &str =
    "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/main/inference.onnx";
pub const DET_CONFIG_URL: &str =
    "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/main/inference.yml";
pub const REC_ONNX_URL: &str =
    "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx/resolve/main/inference.onnx";
pub const REC_CONFIG_URL: &str =
    "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx/resolve/main/inference.yml";

/// 模型类别（决定落盘子目录）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    Det,
    Rec,
}

impl ModelKind {
    /// 落盘子目录（HF 仓库同名）。
    pub const fn dir_name(self) -> &'static str {
        match self {
            Self::Det => DET_MODEL_DIR,
            Self::Rec => REC_MODEL_DIR,
        }
    }
}

/// 文件内容类型（校验策略）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelContent {
    /// ONNX protobuf（校验魔数 + 大小区间）。
    Onnx,
    /// PaddleOCR `inference.yml`（UTF-8 + 模型名标记 + 大小区间）。
    Yaml,
}

/// 单个模型文件规格（公开字段便于单测构造小型合成资产，不联网）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelAsset {
    /// det / rec。
    pub kind: ModelKind,
    /// 内容类型。
    pub content: ModelContent,
    /// 文件名（`inference.onnx` / `inference.yml`）。
    pub file_name: &'static str,
    /// 下载 URL。
    pub url: &'static str,
    /// 允许的最小字节数（防止 HTML/错误页/截断文件）。
    pub min_bytes: u64,
    /// 允许的最大字节数（防止磁盘被异常响应塞满）。
    pub max_bytes: u64,
    /// 预期字节数（状态显示「预计下载大小」；允许上游小改但不作为硬校验）。
    pub expected_bytes: u64,
    /// YAML 必须包含的模型名标记（ONNX 为 `None`）。
    pub marker: Option<&'static str>,
}

impl ModelAsset {
    /// 相对 `<paddleocr>` 根的落盘路径（`PP-OCRv6_small_det/inference.onnx`）。
    pub fn relative_name(&self) -> String {
        format!("{}/{}", self.kind.dir_name(), self.file_name)
    }

    /// 用于错误提示的中文标签（`PP-OCRv6_small_det/inference.onnx`）。
    pub fn display_name(&self) -> String {
        self.relative_name()
    }
}

/// 固定模型清单（顺序 = 下载/部署顺序：det 先、rec 后）。
pub const MODEL_ASSETS: [ModelAsset; 4] = [
    ModelAsset {
        kind: ModelKind::Det,
        content: ModelContent::Onnx,
        file_name: MODEL_FILE_NAME,
        url: DET_ONNX_URL,
        // HF 实测 9,880,512；留 ±12% 余量（上游重新导出时仍可安装，但异常 HTML/截断必拒绝）。
        min_bytes: 8_700_000,
        max_bytes: 11_100_000,
        expected_bytes: 9_880_512,
        marker: None,
    },
    ModelAsset {
        kind: ModelKind::Det,
        content: ModelContent::Yaml,
        file_name: CONFIG_FILE_NAME,
        url: DET_CONFIG_URL,
        min_bytes: 200,
        max_bytes: 20_000,
        expected_bytes: 885,
        marker: Some("PP-OCRv6_small_det"),
    },
    ModelAsset {
        kind: ModelKind::Rec,
        content: ModelContent::Onnx,
        file_name: MODEL_FILE_NAME,
        url: REC_ONNX_URL,
        // HF 实测 21,159,378；±15% 余量。
        min_bytes: 18_000_000,
        max_bytes: 24_500_000,
        expected_bytes: 21_159_378,
        marker: None,
    },
    ModelAsset {
        kind: ModelKind::Rec,
        content: ModelContent::Yaml,
        file_name: CONFIG_FILE_NAME,
        url: REC_CONFIG_URL,
        // 150,579 B（内含 50 语种 character_dict）；过小基本可判定为错误页。
        min_bytes: 100_000,
        max_bytes: 1_000_000,
        expected_bytes: 150_579,
        marker: Some("PP-OCRv6_small_rec"),
    },
];

// ─── DTO ─────────────────────────────────────────────────────────────────────

/// 单个模型文件状态（`chapter_ocr_engine_status`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaddleModelFileDto {
    /// `PP-OCRv6_small_det/inference.onnx`。
    pub name: String,
    /// 下载 URL（UI「安装」时可展示来源）。
    pub url: String,
    /// 预期字节数（HF 固定版本）。
    pub expected_bytes: u64,
    /// 文件是否存在（普通文件）。
    pub present: bool,
    /// 是否存在且通过大小/魔数/标记校验。
    pub valid: bool,
}

/// `chapter_ocr_engine_status` 返回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaddleOcrStatusDto {
    /// 恒为 `"paddle"`。
    pub engine: String,
    /// 当前构建是否包含 PaddleOCR 推理引擎。
    pub compiled_in: bool,
    pub windows_ocr_supported: bool,
    /// 当前构建包含 PaddleOCR，且 4 个模型文件全部通过校验。
    pub available: bool,
    /// `PP-OCRv6_small`。
    pub version: String,
    /// 实际解析到的模型根目录（未安装时为计划安装目录，供 UI 显示）。
    pub model_dir: Option<String>,
    /// 安装命令的落盘根目录（`%LOCALAPPDATA%\Blushift\deps\paddleocr` 或便携回退）。
    pub install_dir: String,
    /// 来源：`override` / `user` / `portable`。
    pub source: String,
    /// 缺失（不存在）的文件名列表。
    pub missing_files: Vec<String>,
    /// 存在但校验失败（大小/魔数/YAML 标记）的文件名列表。
    pub invalid_files: Vec<String>,
    /// 预计下载大小（4 个文件之和，字节）。
    pub expected_download_bytes: u64,
    /// 当前已存在的模型文件字节数（不含缺失/损坏内容）。
    pub installed_bytes: u64,
    /// 逐文件状态（UI 可显示进度/来源）。
    pub files: Vec<PaddleModelFileDto>,
    /// 中文说明（为什么不可用/覆盖配置是否生效）。
    pub detail: String,
}

/// 安装成功后单个文件记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaddleInstalledFileDto {
    pub name: String,
    pub bytes: u64,
    /// 小写 hex SHA256（下载器流式计算；记录用于审计，不硬编码固定哈希）。
    pub sha256: String,
}

/// `chapter_ocr_install_models` 返回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaddleOcrInstallDto {
    pub installed: bool,
    pub version: String,
    pub model_dir: String,
    /// 实际写入的总字节数。
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub files: Vec<PaddleInstalledFileDto>,
    pub message: String,
}

// ─── 路径与解析 ──────────────────────────────────────────────────────────────

/// 一套完整模型路径（4 个文件）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPaths {
    pub root: PathBuf,
    pub det_dir: PathBuf,
    pub det_model: PathBuf,
    pub det_config: PathBuf,
    pub rec_dir: PathBuf,
    pub rec_model: PathBuf,
    pub rec_config: PathBuf,
}

impl ModelPaths {
    /// det 目录（`OcrEngineBuilder::det_model_dir`）。
    pub fn det_model_dir(&self) -> &Path {
        &self.det_dir
    }

    /// rec 目录（`OcrEngineBuilder::rec_model_dir`）。
    pub fn rec_model_dir(&self) -> &Path {
        &self.rec_dir
    }
}

/// 模型来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSource {
    /// `BLUSHIFT_PADDLEOCR_MODELS` 显式覆盖。
    Override,
    /// `%LOCALAPPDATA%\Blushift\deps\paddleocr`。
    User,
    /// 便携 `<exe>\data\deps\paddleocr`。
    Portable,
}

impl ModelSource {
    /// DTO 字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Override => "override",
            Self::User => "user",
            Self::Portable => "portable",
        }
    }
}

/// 解析成功后的模型信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModels {
    pub paths: ModelPaths,
    pub source: ModelSource,
}

/// 按根目录拼出 4 个文件路径。
pub fn paths_for_root(root: &Path) -> ModelPaths {
    let det_dir = root.join(DET_MODEL_DIR);
    let rec_dir = root.join(REC_MODEL_DIR);
    ModelPaths {
        root: root.to_path_buf(),
        det_model: det_dir.join(MODEL_FILE_NAME),
        det_config: det_dir.join(CONFIG_FILE_NAME),
        det_dir,
        rec_model: rec_dir.join(MODEL_FILE_NAME),
        rec_config: rec_dir.join(CONFIG_FILE_NAME),
        rec_dir,
    }
}

/// 显式覆盖根（`BLUSHIFT_PADDLEOCR_MODELS`；空值视为未设置）。
pub fn override_root_from_env() -> Option<PathBuf> {
    std::env::var_os(MODELS_ENV_OVERRIDE)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

/// 用户态安装根（`%LOCALAPPDATA%\Blushift\deps\paddleocr`）。
pub fn user_root(env: &ProbeEnv) -> Option<PathBuf> {
    env.deps_root().map(|root| root.join(MODEL_COMPONENT))
}

/// 便携安装根（`<exe>\data\deps\paddleocr`）。
pub fn portable_root(env: &ProbeEnv) -> Option<PathBuf> {
    let root = env.portable_deps_root().join(MODEL_COMPONENT);
    (!env.exe_dir.as_os_str().is_empty()).then_some(root)
}

/// 安装命令写入根：用户态优先，`%LOCALAPPDATA%` 缺失时回退便携布局。
pub fn install_root(env: &ProbeEnv) -> Result<PathBuf, String> {
    user_root(env).or_else(|| portable_root(env)).ok_or_else(|| {
        coded(
            codes::OCR_PADDLE_INSTALL_FAILED,
            "无法定位 Paddle 模型安装目录（%LOCALAPPDATA% 缺失且便携目录不可用）",
        )
    })
}

// ─── 校验 ────────────────────────────────────────────────────────────────────

/// ONNX protobuf 魔数：首字段 `ir_version`（field 1, varint）→ 首字节 `0x08`，
/// 第二字节为 varint 起始（值非 0）。HTML/JSON/文本页面首字节不可能命中。
pub fn is_onnx_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0x08 && bytes[1] != 0 && bytes[1] < 0x80
}

/// 校验一个模型文件（大小区间 + 内容类型）；返回文件字节数。
///
/// 规则：
/// - 必须是普通文件，大小在 `[min_bytes, max_bytes]`；
/// - ONNX：读取头 8 字节做魔数校验；
/// - YAML：必须 UTF-8、不是 HTML 页面、包含模型名标记。
pub fn validate_asset_path(asset: &ModelAsset, path: &Path) -> Result<u64, String> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("文件不可读（{}）：{error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("不是普通文件（{}）", path.display()));
    }
    let len = metadata.len();
    if len < asset.min_bytes || len > asset.max_bytes {
        return Err(format!(
            "大小 {} 字节不在允许区间 [{}, {}]（疑似错误页/截断/异常导出）",
            len, asset.min_bytes, asset.max_bytes
        ));
    }
    match asset.content {
        ModelContent::Onnx => {
            use std::io::Read as _;
            let mut file = std::fs::File::open(path)
                .map_err(|error| format!("打开文件失败（{}）：{error}", path.display()))?;
            let mut head = [0u8; 8];
            file.read_exact(&mut head)
                .map_err(|error| format!("读取 ONNX 文件头失败（{}）：{error}", path.display()))?;
            if !is_onnx_magic(&head) {
                return Err(format!(
                    "ONNX 魔数校验失败（头字节 {}；期望首字节 0x08 的 protobuf 模型，\
                     而不是 HTML/文本/损坏文件）",
                    hex_prefix(&head)
                ));
            }
        }
        ModelContent::Yaml => {
            let bytes = std::fs::read(path)
                .map_err(|error| format!("读取配置失败（{}）：{error}", path.display()))?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|error| format!("inference.yml 不是有效 UTF-8：{error}"))?;
            let trimmed = text.trim_start_matches('\u{feff}').trim_start();
            if trimmed.starts_with('<') || trimmed.starts_with("<!DOCTYPE") {
                return Err("inference.yml 内容是 HTML/XML 页面（疑似代理/登录页劫持）".to_string());
            }
            if let Some(marker) = asset.marker {
                if !text.contains(marker) {
                    return Err(format!(
                        "inference.yml 缺少模型标记 {marker:?}（可能下载到了其它模型）"
                    ));
                }
            }
        }
    }
    Ok(len)
}

fn hex_prefix(bytes: &[u8]) -> String {
    bytes
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

// ─── 状态 ────────────────────────────────────────────────────────────────────

/// 单个根目录的检查结果（内部）。
#[derive(Debug, Clone)]
struct RootInspection {
    root: PathBuf,
    source: ModelSource,
    missing: Vec<String>,
    invalid: Vec<String>,
    present_bytes: u64,
    present_count: usize,
    resolved: Option<ModelPaths>,
}

impl RootInspection {
    fn has_any(&self) -> bool {
        self.present_count > 0
    }
}

fn inspect_root(root: &Path, source: ModelSource) -> RootInspection {
    let mut missing = Vec::new();
    let mut invalid = Vec::new();
    let mut present_bytes = 0u64;
    let mut present_count = 0usize;
    for asset in MODEL_ASSETS {
        let path = root.join(asset.relative_name());
        match std::fs::metadata(&path) {
            Err(_) => missing.push(asset.relative_name()),
            Ok(metadata) if !metadata.is_file() => missing.push(asset.relative_name()),
            Ok(metadata) => {
                present_count += 1;
                present_bytes = present_bytes.saturating_add(metadata.len());
                if let Err(reason) = validate_asset_path(&asset, &path) {
                    invalid.push(format!("{}（{reason}）", asset.relative_name()));
                }
            }
        }
    }
    let resolved = (missing.is_empty() && invalid.is_empty()).then(|| paths_for_root(root));
    RootInspection {
        root: root.to_path_buf(),
        source,
        missing,
        invalid,
        present_bytes,
        present_count,
        resolved,
    }
}

/// 选择要展示/解析的模型根（override > user > portable）。
///
/// 返回：
/// - 任一布局 4 文件全部有效 → `resolved = Some(paths)`；
/// - 否则返回「最值得展示」的根：override 配置时必为 override；否则优先已有文件的
///   用户态目录，其次便携目录，再次用户态安装目录（计划安装位置）。
fn inspect_models_inner(env: &ProbeEnv, override_root: Option<&Path>) -> RootInspection {
    if let Some(root) = override_root {
        return inspect_root(root, ModelSource::Override);
    }
    let user = user_root(env).map(|root| inspect_root(&root, ModelSource::User));
    let portable = portable_root(env).map(|root| inspect_root(&root, ModelSource::Portable));
    if let Some(user) = &user {
        if user.resolved.is_some() {
            return user.clone();
        }
    }
    if let Some(portable) = &portable {
        if portable.resolved.is_some() {
            return portable.clone();
        }
    }
    if let Some(user) = user.as_ref().filter(|inspection| inspection.has_any()) {
        return user.clone();
    }
    if let Some(portable) = portable.as_ref().filter(|inspection| inspection.has_any()) {
        return portable.clone();
    }
    // 完全未安装：展示用户态安装目录（缺失全部 4 个文件）。
    user.or(portable).unwrap_or_else(|| {
        inspect_root(&PathBuf::from(MODEL_COMPONENT), ModelSource::Portable)
    })
}

/// 解析可用模型（OCR 入口使用）；不可用时返回稳定错误码。
pub fn resolve_models(env: &ProbeEnv) -> Result<ResolvedModels, String> {
    let override_root = override_root_from_env();
    let inspection = inspect_models_inner(env, override_root.as_deref());
    if let Some(paths) = inspection.resolved {
        return Ok(ResolvedModels {
            paths,
            source: inspection.source,
        });
    }
    let missing = inspection
        .missing
        .iter()
        .chain(inspection.invalid.iter())
        .cloned()
        .collect::<Vec<_>>();
    let detail = missing.join("、");
    if inspection.source == ModelSource::Override {
        return Err(coded(
            codes::OCR_PADDLE_MODELS_OVERRIDE_INVALID,
            format!(
                "{MODELS_ENV_OVERRIDE}={} 指向的 Paddle 模型不完整/无效（{}）；\
                 显式覆盖生效时不会自动安装或回退其它目录，请修复该目录或清除环境变量",
                inspection.root.display(),
                if detail.is_empty() { "目录不存在".to_string() } else { detail },
            ),
        ));
    }
    let install_dir = install_root(env)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| inspection.root.display().to_string());
    let has_invalid = !inspection.invalid.is_empty();
    let (code, headline) = if has_invalid {
        (
            codes::OCR_PADDLE_MODELS_INVALID,
            "Paddle OCR 模型文件无效（大小/ONNX 魔数/YAML 标记校验失败）",
        )
    } else {
        (
            codes::OCR_PADDLE_MODELS_MISSING,
            "Paddle OCR 模型未安装或文件缺失",
        )
    };
    Err(coded(
        code,
        format!(
            "{headline}（查找目录：{}；缺失/无效：{}；预计下载 {}）。\
             请在应用中下载增强 OCR（chapter_ocr_install_models），或手动将模型放到 {}",
            inspection.root.display(),
            if detail.is_empty() { "无".to_string() } else { detail },
            human_bytes(EXPECTED_DOWNLOAD_BYTES),
            install_dir,
        ),
    ))
}

/// 状态查询（可注入覆盖根；单测不读真实环境变量）。
pub fn status_with_override(env: &ProbeEnv, override_root: Option<&Path>) -> PaddleOcrStatusDto {
    let inspection = inspect_models_inner(env, override_root);
    let install_dir = install_root(env)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| inspection.root.display().to_string());
    let paths = paths_for_root(&inspection.root);
    let mut files = Vec::with_capacity(MODEL_ASSETS.len());
    let mut missing_files = Vec::new();
    let mut invalid_files = Vec::new();
    for asset in MODEL_ASSETS {
        let path = inspection.root.join(asset.relative_name());
        let present = path.is_file();
        let valid = present && validate_asset_path(&asset, &path).is_ok();
        if !present {
            missing_files.push(asset.relative_name());
        } else if !valid {
            invalid_files.push(asset.relative_name());
        }
        files.push(PaddleModelFileDto {
            name: asset.relative_name(),
            url: asset.url.to_string(),
            expected_bytes: asset.expected_bytes,
            present,
            valid,
        });
    }
    let available = COMPILED_IN && missing_files.is_empty() && invalid_files.is_empty();
    let detail = if !COMPILED_IN {
        feature_disabled_detail().to_string()
    } else if let Some(override_root) = override_root {
        if available {
            format!(
                "Paddle OCR 模型已就绪（来源：{MODELS_ENV_OVERRIDE}，{}，{} 个文件，{}）",
                inspection.root.display(),
                MODEL_ASSETS.len(),
                human_bytes(inspection.present_bytes)
            )
        } else {
            format!(
                "{MODELS_ENV_OVERRIDE}={} 配置的模型不完整/无效（缺失 {}，损坏 {}）。\
                 请修复该目录，或清除环境变量后调用 chapter_ocr_install_models",
                override_root.display(),
                missing_files.len(),
                invalid_files.len()
            )
        }
    } else if available {
        format!(
            "Paddle OCR 模型已就绪（来源：{}，{}，{}）",
            inspection.source.as_str(),
            inspection.root.display(),
            human_bytes(inspection.present_bytes)
        )
    } else {
        format!(
            "Paddle OCR 模型未就绪（缺失 {}，损坏 {}，共需 {} 个文件）。\
             请在应用中下载增强 OCR（预计 {}），或手动将模型放到 {install_dir}",
            missing_files.len(),
            invalid_files.len(),
            MODEL_ASSETS.len(),
            human_bytes(EXPECTED_DOWNLOAD_BYTES)
        )
    };
    PaddleOcrStatusDto {
        engine: ENGINE_ID.to_string(),
        compiled_in: COMPILED_IN,
        windows_ocr_supported: cfg!(windows),
        available,
        version: MODEL_VERSION.to_string(),
        model_dir: Some(paths.root.display().to_string()),
        install_dir,
        source: inspection.source.as_str().to_string(),
        missing_files,
        invalid_files,
        expected_download_bytes: EXPECTED_DOWNLOAD_BYTES,
        installed_bytes: inspection.present_bytes,
        files,
        detail,
    }
}

/// 生产状态查询（读取进程环境 + `BLUSHIFT_PADDLEOCR_MODELS`）。
pub fn status_from_process() -> PaddleOcrStatusDto {
    let env = ProbeEnv::from_process();
    let override_root = override_root_from_env();
    status_with_override(&env, override_root.as_deref())
}

// ─── 下载/安装 ───────────────────────────────────────────────────────────────

/// 内部安装报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub root: PathBuf,
    pub bytes: u64,
    pub files: Vec<PaddleInstalledFileDto>,
}

/// 下载一个资产到 staging 并校验。
fn download_asset(
    fetcher: &dyn HttpFetcher,
    asset: &ModelAsset,
    staging: &Path,
    cancel: Option<&CancelToken>,
    deadline: Instant,
) -> Result<(PathBuf, u64, String), String> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(cancelled_error());
    }
    ensure_deadline(deadline)?;
    let destination = staging.join(asset.relative_name());
    let options = DownloadOptions {
        // 网络瞬断重试 2 次；每个分块都检查取消令牌。
        max_attempts: 2,
        retry_delay: Duration::from_millis(500),
        max_bytes: Some(asset.max_bytes),
        ..DownloadOptions::default()
    };
    let report = download_with_cancel(
        fetcher,
        &DownloadRequest::verified(asset.url, None, None),
        &destination,
        &options,
        cancel,
        &mut |_downloaded, _total| {},
    )
    .map_err(|error| match error {
        DownloadError::Cancelled => cancelled_error(),
        other => coded(
            codes::OCR_PADDLE_DOWNLOAD_FAILED,
            format!(
                "下载 {} 失败（{}）：{other}",
                asset.display_name(),
                asset.url
            ),
        ),
    })?;
    let size = validate_asset_path(asset, &destination).map_err(|reason| {
        let _ = std::fs::remove_file(&destination);
        coded(
            codes::OCR_PADDLE_MODEL_INVALID,
            format!(
                "下载的 {} 校验失败：{reason}（URL：{}）",
                asset.display_name(),
                asset.url
            ),
        )
    })?;
    Ok((destination, size, report.sha256))
}

fn cancelled_error() -> String {
    coded(
        codes::OCR_PADDLE_INSTALL_CANCELLED,
        "Paddle 模型安装已取消（旧模型保持不变）",
    )
}

fn ensure_deadline(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        return Err(coded(
            codes::OCR_PADDLE_INSTALL_TIMEOUT,
            "Paddle 模型安装超时（旧模型保持不变）",
        ));
    }
    Ok(())
}

/// 把 staging 目录中的 4 个文件原子替换到目标目录；失败回滚已替换文件。
fn commit_staged_models(
    target_root: &Path,
    assets: &[ModelAsset],
    staging: &Path,
) -> Result<(), String> {
    #[derive(Debug)]
    struct Committed {
        target: PathBuf,
        backup: Option<PathBuf>,
    }
    // 先确保目标子目录存在（失败时还没动旧文件）。
    for kind in [ModelKind::Det, ModelKind::Rec] {
        let dir = target_root.join(kind.dir_name());
        if let Err(error) = std::fs::create_dir_all(&dir) {
            return Err(coded(
                codes::OCR_PADDLE_INSTALL_FAILED,
                format!("创建模型目录失败（{}）：{error}", dir.display()),
            ));
        }
    }
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut committed: Vec<Committed> = Vec::new();
    let mut error_message: Option<String> = None;
    for asset in assets {
        let source = staging.join(asset.relative_name());
        let target = target_root.join(asset.relative_name());
        let backup = if target.exists() {
            let backup = target.with_file_name(format!(
                "{}.bak-{}-{sequence}",
                asset.file_name,
                std::process::id()
            ));
            if let Err(error) = std::fs::rename(&target, &backup) {
                error_message = Some(format!(
                    "备份旧模型失败（{} → {}）：{error}",
                    target.display(),
                    backup.display()
                ));
                break;
            }
            Some(backup)
        } else {
            None
        };
        match std::fs::rename(&source, &target) {
            Ok(()) => committed.push(Committed { target, backup }),
            Err(error) => {
                // 本次目标未替换成功：先把刚备份的旧文件放回，再由统一回滚处理之前文件。
                if let Some(backup) = &backup {
                    let _ = std::fs::rename(backup, &target);
                }
                error_message = Some(format!(
                    "替换模型文件失败（{} → {}）：{error}",
                    source.display(),
                    target.display()
                ));
                break;
            }
        }
    }
    if let Some(message) = error_message {
        // 回滚：删除新文件并恢复旧文件。
        let mut rollback_errors = Vec::new();
        for entry in committed.iter().rev() {
            if entry.target.exists() {
                if let Err(error) = std::fs::remove_file(&entry.target) {
                    rollback_errors
                        .push(format!("删除新文件失败（{}）：{error}", entry.target.display()));
                }
            }
            if let Some(backup) = &entry.backup {
                if let Err(error) = std::fs::rename(backup, &entry.target) {
                    rollback_errors.push(format!(
                        "恢复旧模型失败（{} → {}）：{error}",
                        backup.display(),
                        entry.target.display()
                    ));
                }
            }
        }
        let suffix = if rollback_errors.is_empty() {
            "已回滚，旧模型保持不变".to_string()
        } else {
            format!("回滚不完整：{}", rollback_errors.join("；"))
        };
        return Err(coded(
            codes::OCR_PADDLE_INSTALL_FAILED,
            format!("部署 Paddle 模型失败：{message}；{suffix}"),
        ));
    }
    // 全部替换成功：删除备份。
    for entry in committed {
        if let Some(backup) = entry.backup {
            let _ = std::fs::remove_file(backup);
        }
    }
    Ok(())
}

/// 安装核心：下载 → 校验 → 原子部署（可注入 fetcher/assets，单测零网络）。
///
/// 返回前保证：
/// - 4 个文件全部通过校验后才替换；失败/取消/超时不会留下半套新模型；
/// - staging 目录总会被清理；旧模型在失败路径保持不变（回滚）。
pub fn install_models_with_assets(
    target_root: &Path,
    fetcher: &dyn HttpFetcher,
    assets: &[ModelAsset],
    cancel: Option<&CancelToken>,
    deadline: Instant,
) -> Result<InstallReport, String> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(cancelled_error());
    }
    ensure_deadline(deadline)?;
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let staging = target_root.join(format!(".staging-{}-{sequence}", std::process::id()));
    if let Err(error) = std::fs::create_dir_all(&staging) {
        return Err(coded(
            codes::OCR_PADDLE_INSTALL_FAILED,
            format!("创建模型临时目录失败（{}）：{error}", staging.display()),
        ));
    }
    let outcome = (|| -> Result<InstallReport, String> {
        let mut files = Vec::with_capacity(assets.len());
        let mut bytes = 0u64;
        for asset in assets {
            let (_path, size, sha256) = download_asset(fetcher, asset, &staging, cancel, deadline)?;
            bytes = bytes.saturating_add(size);
            files.push(PaddleInstalledFileDto {
                name: asset.relative_name(),
                bytes: size,
                sha256,
            });
        }
        // 最后检查点：全部下载完成后、任何替换之前。
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(cancelled_error());
        }
        ensure_deadline(deadline)?;
        commit_staged_models(target_root, assets, &staging)?;
        Ok(InstallReport {
            root: target_root.to_path_buf(),
            bytes,
            files,
        })
    })();
    let _ = std::fs::remove_dir_all(&staging);
    outcome
}

/// 生产安装入口（`chapter_ocr_install_models` 调用）：定位安装根并下载固定模型。
///
/// 显式覆盖 `BLUSHIFT_PADDLEOCR_MODELS` 生效时拒绝安装（覆盖目录只读，避免配置被改写）。
pub fn install_models_with(
    env: &ProbeEnv,
    fetcher: &dyn HttpFetcher,
    cancel: Option<&CancelToken>,
    timeout: Duration,
) -> Result<PaddleOcrInstallDto, String> {
    ensure_feature_available()?;
    let started = Instant::now();
    if let Some(override_root) = override_root_from_env() {
        return Err(coded(
            codes::OCR_PADDLE_MODELS_OVERRIDE_INVALID,
            format!(
                "{MODELS_ENV_OVERRIDE}={} 已生效：覆盖目录只读，安装命令不会写入；\
                 请清除该环境变量后安装到默认 deps 目录",
                override_root.display()
            ),
        ));
    }
    let root = install_root(env)?;
    let report =
        install_models_with_assets(&root, fetcher, &MODEL_ASSETS, cancel, Instant::now() + timeout)?;
    Ok(PaddleOcrInstallDto {
        installed: true,
        version: MODEL_VERSION.to_string(),
        model_dir: report.root.display().to_string(),
        bytes: report.bytes,
        elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        files: report.files,
        message: format!(
            "Paddle OCR 模型安装完成：{}（{} 个文件，{}，{} ms）；\
             engine=auto 现在会优先使用 Paddle，engine=paddle 可直接使用",
            report.root.display(),
            MODEL_ASSETS.len(),
            human_bytes(report.bytes),
            started.elapsed().as_millis()
        ),
    })
}

/// 生产用 HTTP 下载器（ureq + rustls；连接/读超时来自 deps 默认值）。
pub fn default_fetcher() -> UreqFetcher {
    UreqFetcher::new()
}

fn human_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{bytes} B")
    }
}

// ─── 引擎与 OCR ──────────────────────────────────────────────────────────────

/// 引擎缓存（模型加载/optimize 消耗数秒；菜单 OCR 常连续调用）。
#[cfg(feature = "ocr")]
struct CachedEngine {
    det: PathBuf,
    rec: PathBuf,
    det_size: u64,
    rec_size: u64,
    det_modified: Option<SystemTime>,
    rec_modified: Option<SystemTime>,
    engine: OcrEngine,
}

#[cfg(feature = "ocr")]
static ENGINE_CACHE: Mutex<Option<CachedEngine>> = Mutex::new(None);

#[cfg(feature = "ocr")]
fn lock_cache() -> MutexGuard<'static, Option<CachedEngine>> {
    match ENGINE_CACHE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(feature = "ocr")]
fn file_signature(path: &Path) -> (u64, Option<SystemTime>) {
    match std::fs::metadata(path) {
        Ok(metadata) => (metadata.len(), metadata.modified().ok()),
        Err(_) => (0, None),
    }
}

#[cfg(feature = "ocr")]
fn build_engine(paths: &ModelPaths) -> Result<OcrEngine, String> {
    let threads = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(2)
        .clamp(1, 8);
    let engine = OcrEngineBuilder::new()
        .det_model_dir(paths.det_model_dir())
        .rec_model_dir(paths.rec_model_dir())
        .inference_threads(threads)
        .build()
        .map_err(|error| {
            coded(
                codes::OCR_PADDLE_ENGINE_FAILED,
                format!(
                    "Paddle OCR 引擎初始化失败（模型目录：{}）：{error}",
                    paths.root.display()
                ),
            )
        })?;
    Ok(engine)
}

/// 读取图片尺寸（仅读文件头，不解码整图）。
#[cfg(feature = "ocr")]
fn image_dimensions(path: &Path) -> Result<(u32, u32), String> {
    let reader = image::ImageReader::open(path).map_err(|error| {
        coded(
            codes::OCR_IMAGE_INVALID,
            format!("打不开菜单截图（{}）：{error}", path.display()),
        )
    })?;
    let reader = reader.with_guessed_format().map_err(|error| {
        coded(
            codes::OCR_IMAGE_INVALID,
            format!("无法识别菜单截图格式（{}）：{error}", path.display()),
        )
    })?;
    reader.into_dimensions().map_err(|error| {
        coded(
            codes::OCR_IMAGE_INVALID,
            format!("读取菜单截图尺寸失败（{}）：{error}", path.display()),
        )
    })
}

/// 一块 PaddleOCR 识别区域（文字 + 置信度 + 像素 polygon）。
#[derive(Debug, Clone, PartialEq)]
pub struct PaddleTextRegion {
    pub text: String,
    pub confidence: f32,
    pub points: Vec<(f64, f64)>,
}

impl PaddleTextRegion {
    /// polygon 的轴对齐包围盒 `(x, y, width, height)`；空 polygon 返回 `None`。
    pub fn bbox(&self) -> Option<(f64, f64, f64, f64)> {
        let first = self.points.first()?;
        let mut min_x = first.0;
        let mut min_y = first.1;
        let mut max_x = first.0;
        let mut max_y = first.1;
        for (x, y) in &self.points {
            min_x = min_x.min(*x);
            min_y = min_y.min(*y);
            max_x = max_x.max(*x);
            max_y = max_y.max(*y);
        }
        let width = (max_x - min_x).max(1.0);
        let height = (max_y - min_y).max(1.0);
        Some((min_x, min_y, width, height))
    }
}

/// 清洗 OCR 区域文本：去除 NUL/控制字符/零宽字符、NBSP 转空格、折叠空白，
/// 裁剪首尾菜单装饰符（项目符号/箭头/分隔符）；不改变引号/括号/正文标点。
pub fn clean_region_text(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len());
    for character in raw.chars() {
        match character {
            '\u{00a0}' | '\u{2007}' | '\u{202f}' => text.push(' '),
            '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}' => {}
            '\n' | '\r' | '\t' => text.push(' '),
            other if other.is_control() => {}
            other => text.push(other),
        }
    }
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .trim_matches(|character: char| is_decoration(character))
        .to_string()
}

/// 菜单装饰符/分隔符（`normalize_name` 也会裁剪正文级同类字符）。
fn is_decoration(character: char) -> bool {
    character.is_whitespace()
        || matches!(
            character,
            '.' | ':'
                | ';'
                | ','
                | '|'
                | '·'
                | '•'
                | '‣'
                | '▪'
                | '▫'
                | '◆'
                | '◇'
                | '▶'
                | '►'
                | '▸'
                | '›'
                | '»'
                | '>'
                | '<'
                | '«'
                | '‹'
                | '-'
                | '–'
                | '—'
                | '_'
                | '/'
                | '\\'
                | '~'
        )
}

/// PaddleOCR 区域 → 统一 [`OcrLine`]（纯函数）：
/// 按 polygon 垂直重叠聚类成行 → 行内按 x 排序 → 每区域一个 [`OcrWord`]。
///
/// 返回 `(lines, warnings)`；低置信度区域会给出警告（不丢弃文本，交启发式判断）。
pub fn regions_to_ocr_lines(regions: &[PaddleTextRegion]) -> (Vec<OcrLine>, Vec<String>) {
    /// 行聚类时的垂直重叠比例阈值（0.5 = 半行高重叠视为同一行）。
    const ROW_OVERLAP_RATIO: f64 = 0.5;
    /// 行中心差阈值（相对最大行高）。
    const ROW_CENTER_RATIO: f64 = 0.45;

    struct PreparedRegion {
        text: String,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }
    struct LineBucket {
        regions: Vec<PreparedRegion>,
        top: f64,
        bottom: f64,
    }
    impl LineBucket {
        fn center_y(&self) -> f64 {
            (self.top + self.bottom) / 2.0
        }
        fn overlaps_row(&self, region: &PreparedRegion) -> bool {
            // 真正的垂直区间交集：`[region.y, region.y + height] ∩ [top, bottom]`。
            // 旧写法 `y.min(bottom) - (y + height).max(top)` 恒 <= 0，导致
            // ROW_OVERLAP_RATIO 永远不生效（只有中心距兜底）。
            let overlap =
                (region.y + region.height).min(self.bottom) - region.y.max(self.top);
            let overlap = overlap.max(0.0);
            let min_height = region.height.min(self.bottom - self.top).max(1.0);
            if overlap / min_height >= ROW_OVERLAP_RATIO {
                return true;
            }
            let max_height = region.height.max(self.bottom - self.top).max(1.0);
            (region.y + region.height / 2.0 - self.center_y()).abs() <= max_height * ROW_CENTER_RATIO
        }
    }

    let mut prepared = Vec::new();
    let mut low_confidence = 0usize;
    let mut skipped = 0usize;
    for region in regions {
        let text = clean_region_text(&region.text);
        if text.is_empty() || !text.chars().any(char::is_alphanumeric) {
            skipped += 1;
            continue;
        }
        let Some((x, y, width, height)) = region.bbox() else {
            skipped += 1;
            continue;
        };
        if region.confidence < 0.5 {
            low_confidence += 1;
        }
        prepared.push(PreparedRegion {
            text,
            x,
            y,
            width,
            height,
        });
    }
    prepared.sort_by(|left, right| {
        (left.y + left.height / 2.0)
            .total_cmp(&(right.y + right.height / 2.0))
            .then(left.x.total_cmp(&right.x))
    });
    let mut buckets: Vec<LineBucket> = Vec::new();
    for region in prepared {
        let mut target: Option<usize> = None;
        for (index, bucket) in buckets.iter().enumerate() {
            if bucket.overlaps_row(&region) {
                target = Some(index);
                break;
            }
        }
        match target {
            Some(index) => {
                let bucket = &mut buckets[index];
                bucket.top = bucket.top.min(region.y);
                bucket.bottom = bucket.bottom.max(region.y + region.height);
                bucket.regions.push(region);
            }
            None => buckets.push(LineBucket {
                top: region.y,
                bottom: region.y + region.height,
                regions: vec![region],
            }),
        }
    }
    buckets.sort_by(|left, right| {
        left.top
            .total_cmp(&right.top)
            .then(left.center_y().total_cmp(&right.center_y()))
    });
    let mut lines = Vec::with_capacity(buckets.len());
    for mut bucket in buckets {
        bucket
            .regions
            .sort_by(|left, right| left.x.total_cmp(&right.x));
        let text = ocr::join_words(bucket.regions.iter().map(|region| region.text.as_str()));
        if text.trim().is_empty() {
            continue;
        }
        let words = bucket
            .regions
            .iter()
            .map(|region| OcrWord {
                text: region.text.clone(),
                x: region.x,
                y: region.y,
                width: region.width,
                height: region.height,
            })
            .collect::<Vec<_>>();
        lines.push(OcrLine { text, words });
    }
    let mut warnings = Vec::new();
    if low_confidence > 0 {
        warnings.push(format!(
            "Paddle OCR 有 {low_confidence} 个低置信度区域（<0.5）：章节名可能含错字，请逐行校对"
        ));
    }
    if skipped > 0 {
        warnings.push(format!(
            "Paddle OCR 已忽略 {skipped} 个空/纯符号区域（菜单装饰/图标）"
        ));
    }
    (lines, warnings)
}

/// 同一行内「标签 → 标题」允许的最大水平间隙（像素）。
///
/// PaddleOCR 按行检测：菜单同一视觉行的多列章节、页眉/背景文字会被合并进同一
/// [`OcrLine`]。标题区域与标签之间通常 ≤ 20px；背景/第三列文字与标题之间常见
/// 80–300px 的空隙。超过该阈值即视为不属于本章标题，避免把背景文字拼进章节名。
const MAX_TITLE_GAP: f64 = 40.0;
/// 无标签标题与标签列之间允许的水平偏移（标题通常从标签右侧开始）。
const ORPHAN_COLUMN_TOLERANCE: f64 = 80.0;
const LABEL_COLUMN_ALIGNMENT: f64 = 24.0;
const ORPHAN_ROW_ALIGNMENT: f64 = 8.0;
const ORPHAN_EDGE_MAX_DISTANCE: f64 = 60.0;

fn words_bbox(words: &[&OcrWord]) -> (f64, f64, f64, f64) {
    let mut iter = words.iter();
    let Some(first) = iter.next() else {
        return (0.0, 0.0, 0.0, 0.0);
    };
    let mut x = first.x;
    let mut y = first.y;
    let mut right = first.x + first.width;
    let mut bottom = first.y + first.height;
    for word in iter {
        x = x.min(word.x);
        y = y.min(word.y);
        right = right.max(word.x + word.width);
        bottom = bottom.max(word.y + word.height);
    }
    (x, y, (right - x).max(0.0), (bottom - y).max(0.0))
}

/// Paddle 的识别区域既可能是单独编号，也可能同时包含编号和标题。
fn region_label(text: &str, count: usize) -> Option<(u32, &str)> {
    ocr::parse_label_token(text)
        .map(|label| (label, ""))
        .or_else(|| {
            ocr::split_label_and_title(text, true)
                .filter(|(label, _)| (1..=count as u32).contains(label))
        })
}

fn has_plain_number_prefix(text: &str, title: &str) -> bool {
    text.trim()
        .split_once(char::is_whitespace)
        .is_some_and(|(prefix, rest)| {
            !title.is_empty()
                && (prefix.len() == 1 || !prefix.starts_with('0'))
                && prefix.bytes().all(|byte| byte.is_ascii_digit())
                && rest.trim_start() == title
        })
}

/// 每一行按编号和水平间隙切分，保留编号候选及其余可能是漏读编号的标题。
fn extract_chapter_candidates(
    lines: &[OcrLine],
    count: usize,
) -> (Vec<Option<ChapterNameCandidate>>, Vec<ChapterNameCandidate>) {
    let mut slots = vec![None; count];
    let mut orphans = Vec::new();
    for line in lines {
        let words: Vec<_> = line
            .words
            .iter()
            .filter(|word| !word.text.trim().is_empty())
            .collect();
        let labels: Vec<_> = words
            .iter()
            .map(|word| region_label(&word.text, count))
            .collect();
        let mut start = 0;
        while start < words.len() {
            let (label, first_title) = match labels[start] {
                Some((label, title)) => (Some(label), title),
                None => (None, words[start].text.as_str()),
            };
            let mut end = start + 1;
            let mut right = words[start].x + words[start].width;
            while end < words.len() && words[end].x - right <= MAX_TITLE_GAP {
                // "2 Worlds" 紧跟独立编号时可以是该章的标题。
                let needs_title = label.is_some() && first_title.is_empty() && end == start + 1;
                if labels[end].is_some_and(|(_, title)| {
                    !needs_title || !has_plain_number_prefix(&words[end].text, title)
                }) {
                    break;
                }
                right = right.max(words[end].x + words[end].width);
                end += 1;
            }
            let segment = &words[start..end];
            start = end;
            if label.is_some_and(|label| !(1..=count as u32).contains(&label)) {
                continue;
            }
            let name = ocr::normalize_name(&ocr::join_words(
                std::iter::once(first_title)
                    .chain(segment.iter().skip(1).map(|word| word.text.as_str())),
            ));
            if !ocr::looks_like_name(&name)
                || ocr::is_ui_text(&name)
                || ocr::is_generic_chapter_label(&name)
            {
                continue;
            }
            let (x, y, width, height) = words_bbox(segment);
            let candidate = ChapterNameCandidate {
                name,
                source: CandidateSource::NumberLabel,
                label,
                line_text: Some(line.text.clone()),
                x,
                y,
                width,
                height,
                padded: false,
            };
            if let Some(label) = label {
                let slot = &mut slots[(label - 1) as usize];
                if slot.is_none() {
                    *slot = Some(candidate);
                }
            } else {
                orphans.push(candidate);
            }
        }
    }
    (slots, orphans)
}

/// 用同列相邻编号夹出缺号。网格边缘还需另一列的同行编号佐证。
fn infer_orphan_label(
    orphan: &ChapterNameCandidate,
    slots: &[Option<ChapterNameCandidate>],
    lines: &[OcrLine],
) -> Option<u32> {
    let column_x = slots
        .iter()
        .flatten()
        .map(|candidate| candidate.x)
        .filter(|x| {
            (-LABEL_COLUMN_ALIGNMENT..=ORPHAN_COLUMN_TOLERANCE).contains(&(orphan.x - x))
        })
        .min_by(|left, right| (orphan.x - left).abs().total_cmp(&(orphan.x - right).abs()))?;
    let orphan_y = orphan.y + orphan.height / 2.0;
    let mut above: Option<(u32, f64)> = None;
    let mut below: Option<(u32, f64)> = None;
    let mut has_other_column_on_row = false;
    for (index, slot) in slots.iter().enumerate() {
        let Some(candidate) = slot else {
            continue;
        };
        let delta = candidate.y + candidate.height / 2.0 - orphan_y;
        let distance = delta.abs();
        let overlap = (candidate.y + candidate.height).min(orphan.y + orphan.height)
            - candidate.y.max(orphan.y);
        let same_row =
            distance <= ORPHAN_ROW_ALIGNMENT || overlap >= candidate.height.min(orphan.height) / 2.0;
        if (candidate.x - column_x).abs() > LABEL_COLUMN_ALIGNMENT {
            has_other_column_on_row |= same_row;
            continue;
        }
        if same_row {
            return None;
        }
        let neighbor = if delta < 0.0 { &mut above } else { &mut below };
        if neighbor.as_ref().is_none_or(|(_, nearest)| distance < *nearest) {
            *neighbor = Some((index as u32 + 1, distance));
        }
    }

    let (first, last) = match (above, below) {
        (Some((above, _)), Some((below, _))) => (above + 1, below - 1),
        (None, Some((below, distance)))
            if below > 1 && has_other_column_on_row && distance <= ORPHAN_EDGE_MAX_DISTANCE =>
        {
            (below - 1, below - 1)
        }
        (Some((above, distance)), None)
            if above < slots.len() as u32
                && has_other_column_on_row
                && distance <= ORPHAN_EDGE_MAX_DISTANCE =>
        {
            (above + 1, above + 1)
        }
        _ => return None,
    };
    let mut missing = (first..=last).filter(|label| slots[(*label - 1) as usize].is_none());
    let label = missing.next()?;
    if missing.next().is_some() {
        return None;
    }
    if let (Some((above, before)), Some((below, after))) = (above, below) {
        let row_step = (before + after) / f64::from(below - above);
        let expected = row_step * f64::from(label - above);
        if (expected - before).abs() > (row_step / 2.0).max(ORPHAN_ROW_ALIGNMENT) {
            return None;
        }
    }
    // 本列若已读到该编号但未读到标题，不能用别处的文字替换该章。
    if lines.iter().flat_map(|line| &line.words).any(|word| {
        (word.x - column_x).abs() <= LABEL_COLUMN_ALIGNMENT
            && ocr::parse_label_token(&word.text) == Some(label)
    }) {
        return None;
    }
    Some(label)
}

/// Paddle 候选按编号回填原槽位，只有行列位置能唯一确定缺号时才补标题。
/// 未识别出编号章节时沿用 `fallback`。
pub fn enhance_chapter_candidates(
    lines: &[OcrLine],
    count: usize,
    fallback: Vec<ChapterNameCandidate>,
) -> Vec<ChapterNameCandidate> {
    let (mut slots, orphans) = extract_chapter_candidates(lines, count);
    if slots.iter().all(Option::is_none) {
        return fallback.into_iter().take(count).collect();
    }

    let mut claims = vec![0usize; count];
    let inferred: Vec<_> = orphans
        .into_iter()
        .filter_map(|mut orphan| {
            let label = infer_orphan_label(&orphan, &slots, lines)?;
            let index = (label - 1) as usize;
            claims[index] += 1;
            orphan.label = Some(label);
            Some((index, orphan))
        })
        .collect();
    for (index, candidate) in inferred {
        if claims[index] == 1 {
            slots[index] = Some(candidate);
        }
    }
    // 仍不足 N 个 → `Chapter N` 兜底（编号与槽位一一对应，不再受 OCR 顺序影响）。
    slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.unwrap_or_else(|| ChapterNameCandidate {
                name: format!("Chapter {}", index + 1),
                source: CandidateSource::Fallback,
                label: None,
                line_text: None,
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
                padded: true,
            })
        })
        .collect()
}

/// 用已解析模型执行 Paddle OCR（结果转换到统一 [`ocr::OcrResult`]）。
#[cfg(feature = "ocr")]
fn run_paddle_engine(    models: &ModelPaths,
    image_path: &Path,
) -> Result<(ocr::OcrResult, Vec<String>), String> {
    let (width, height) = image_dimensions(image_path)?;
    let det_signature = file_signature(&models.det_model);
    let rec_signature = file_signature(&models.rec_model);
    let mut cache = lock_cache();
    let needs_rebuild = match cache.as_ref() {
        Some(cached) => {
            cached.det != models.det_model
                || cached.rec != models.rec_model
                || cached.det_size != det_signature.0
                || cached.rec_size != rec_signature.0
                || cached.det_modified != det_signature.1
                || cached.rec_modified != rec_signature.1
        }
        None => true,
    };
    if needs_rebuild {
        let engine = build_engine(models)?;
        *cache = Some(CachedEngine {
            det: models.det_model.clone(),
            rec: models.rec_model.clone(),
            det_size: det_signature.0,
            rec_size: rec_signature.0,
            det_modified: det_signature.1,
            rec_modified: rec_signature.1,
            engine,
        });
    }
    let cached = cache.as_ref().expect("引擎缓存刚被填充"); // 上面的 needs_rebuild 分支保证 Some
    let results = cached.engine.run_from_path(image_path).map_err(|error| {
        coded(
            codes::OCR_PADDLE_ENGINE_FAILED,
            format!("Paddle OCR 推理失败（{}）：{error}", image_path.display()),
        )
    })?;
    let regions = results
        .iter()
        .map(|result| PaddleTextRegion {
            text: result.text.clone(),
            confidence: result.confidence,
            points: result
                .bounding_box
                .exterior()
                .points()
                .map(|point| (point.x(), point.y()))
                .collect(),
        })
        .collect::<Vec<_>>();
    let (lines, warnings) = regions_to_ocr_lines(&regions);
    Ok((
        ocr::OcrResult {
            language: "PP-OCRv6_small".to_string(),
            width,
            height,
            lines,
        },
        warnings,
    ))
}

fn feature_disabled_detail() -> &'static str {
    if cfg!(windows) {
        "当前构建未启用 PaddleOCR（ocr 特性已关闭）。请更换启用 ocr 特性的构建，或选择 Windows 内置 OCR"
    } else {
        "当前构建未启用 PaddleOCR（ocr 特性已关闭）。请更换启用 ocr 特性的构建"
    }
}

pub(super) fn ensure_feature_available() -> Result<(), String> {
    if COMPILED_IN {
        Ok(())
    } else {
        Err(coded(codes::OCR_ENGINE_UNAVAILABLE, feature_disabled_detail()))
    }
}

/// 全流程：校验输入 → 解析模型 → Paddle OCR → 统一行/候选/警告。
///
/// 与 Windows OCR 共用 [`ocr::select_chapter_names`] 与 [`ocr::candidate_warnings`]；
/// 模型不可用时返回模型诊断。未启用 `ocr` 特性时返回 `[OCR_ENGINE_UNAVAILABLE]`。
pub fn ocr_chapter_names(
    image_path: &str,
    count: usize,
    language: Option<&str>,
    env: &ProbeEnv,
) -> Result<(ocr::OcrResult, Vec<ChapterNameCandidate>, Vec<String>), String> {
    let count = ocr::validate_count(count)?;
    let language = ocr::normalize_language(language)?;
    let image_path = ocr::validate_image_path(image_path)?;

    #[cfg(not(feature = "ocr"))]
    {
        let _ = (env, count, language, image_path);
        Err(coded(codes::OCR_ENGINE_UNAVAILABLE, feature_disabled_detail()))
    }

    #[cfg(feature = "ocr")]
    {
        let resolved = resolve_models(env)?;
        let (result, mut warnings) = run_paddle_engine(&resolved.paths, &image_path)?;
        // 复用现有启发式做兜底，再用 Paddle 专用增强修正行合并/漏标签问题。
        let fallback = ocr::select_chapter_names(&result.lines, count);
        let candidates = enhance_chapter_candidates(&result.lines, count, fallback);
        warnings.extend(ocr::candidate_warnings(&result.lines, &candidates, count));
        // 语言对 PP-OCRv6 多语种字典无意义（无需 Windows 语言包）；DTO 仍回显调用方标签。
        let result = ocr::OcrResult {
            language,
            width: result.width,
            height: result.height,
            lines: result.lines,
        };
        Ok((result, candidates, warnings))
    }
}

/// 组装 Paddle 引擎展示文案（`ChapterOcrDto.engineDetail`）。
pub fn engine_detail() -> String {
    format!(
        "PaddleOCR {MODEL_VERSION} det+rec ONNX（pure-onnx-ocr 0.3.2 / tract，纯 Rust、\
         无 C/C++/ONNX Runtime；50 语种字典，无需 Windows OCR 语言包）"
    )
}

// ─── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    fn tiny_assets() -> Vec<ModelAsset> {
        vec![
            ModelAsset {
                kind: ModelKind::Det,
                content: ModelContent::Onnx,
                file_name: MODEL_FILE_NAME,
                url: "https://example.test/det/inference.onnx",
                min_bytes: 8,
                max_bytes: 64,
                expected_bytes: 16,
                marker: None,
            },
            ModelAsset {
                kind: ModelKind::Det,
                content: ModelContent::Yaml,
                file_name: CONFIG_FILE_NAME,
                url: "https://example.test/det/inference.yml",
                min_bytes: 4,
                max_bytes: 128,
                expected_bytes: 31,
                marker: Some("TINY-DET"),
            },
            ModelAsset {
                kind: ModelKind::Rec,
                content: ModelContent::Onnx,
                file_name: MODEL_FILE_NAME,
                url: "https://example.test/rec/inference.onnx",
                min_bytes: 8,
                max_bytes: 64,
                expected_bytes: 16,
                marker: None,
            },
            ModelAsset {
                kind: ModelKind::Rec,
                content: ModelContent::Yaml,
                file_name: CONFIG_FILE_NAME,
                url: "https://example.test/rec/inference.yml",
                min_bytes: 4,
                max_bytes: 128,
                expected_bytes: 31,
                marker: Some("TINY-REC"),
            },
        ]
    }

    fn onnx_body(len: usize) -> Vec<u8> {
        assert!(len >= 2);
        let mut bytes = vec![0u8; len];
        bytes[0] = 0x08;
        bytes[1] = 0x0A;
        bytes
    }

    fn fake_complete_models(root: &Path, det_onnx: bool, rec_onnx: bool) {
        let assets = MODEL_ASSETS;
        for (index, asset) in assets.iter().enumerate() {
            let path = root.join(asset.relative_name());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let body = match asset.content {
                ModelContent::Onnx => {
                    let ok = if index < 2 { det_onnx } else { rec_onnx };
                    let mut bytes = vec![0u8; asset.expected_bytes as usize];
                    if ok {
                        bytes[0] = 0x08;
                        bytes[1] = 0x0A;
                    } else {
                        bytes[0] = b'<';
                    }
                    bytes
                }
                ModelContent::Yaml => {
                    let mut text = format!("Global:\n  model_name: {}\n", asset.marker.unwrap());
                    while text.len() < asset.expected_bytes as usize {
                        text.push('#');
                    }
                    text.truncate(asset.expected_bytes as usize);
                    text.into_bytes()
                }
            };
            std::fs::write(&path, body).unwrap();
        }
    }

    fn mock_all_assets(fetcher: &crate::deps::downloader::MockFetcher, assets: &[ModelAsset]) {
        for asset in assets {
            let body = match asset.content {
                ModelContent::Onnx => onnx_body(asset.expected_bytes as usize),
                ModelContent::Yaml => {
                    format!("Global:\n  model_name: {}\n", asset.marker.unwrap()).into_bytes()
                }
            };
            fetcher.push_bytes(body);
        }
    }

    #[test]
    fn model_assets_pin_expected_urls_sizes_and_names() {
        assert_eq!(MODEL_ASSETS.len(), 4);
        let urls = MODEL_ASSETS.map(|asset| asset.url);
        assert_eq!(
            urls,
            [DET_ONNX_URL, DET_CONFIG_URL, REC_ONNX_URL, REC_CONFIG_URL]
        );
        assert!(DET_ONNX_URL.starts_with("https://huggingface.co/PaddlePaddle/"));
        assert_eq!(
            MODEL_ASSETS
                .iter()
                .map(|asset| asset.expected_bytes)
                .sum::<u64>(),
            EXPECTED_DOWNLOAD_BYTES
        );
        assert_eq!(
            MODEL_ASSETS[0].relative_name(),
            "PP-OCRv6_small_det/inference.onnx"
        );
        assert_eq!(
            MODEL_ASSETS[3].relative_name(),
            "PP-OCRv6_small_rec/inference.yml"
        );
        // URL 必须是 HTTPS（不接受明文）。
        for asset in MODEL_ASSETS {
            assert!(asset.url.starts_with("https://"), "{}", asset.url);
        }
    }

    #[test]
    fn onnx_magic_rejects_html_empty_and_text() {
        assert!(is_onnx_magic(&[0x08, 0x0A, 0x12, 0x00]));
        assert!(!is_onnx_magic(&[]));
        assert!(!is_onnx_magic(&[0x08]));
        assert!(!is_onnx_magic(b"<!DOCTYPE html>"));
        assert!(!is_onnx_magic(b"{\"error\":\"x\"}"));
        assert!(!is_onnx_magic(&[0x08, 0x00]));
    }

    #[test]
    fn validate_asset_path_checks_size_magic_and_marker() {
        let root = TempDir::new("paddle-validate-asset");
        let assets = tiny_assets();
        let det_onnx = &assets[0];
        let good = root.write("good.onnx", &onnx_body(16));
        assert_eq!(validate_asset_path(det_onnx, &good).unwrap(), 16);

        let bad_magic = root.write("bad.onnx", b"<!DOCTYPE html><html>login</html>");
        let error = validate_asset_path(det_onnx, &bad_magic).unwrap_err();
        assert!(error.contains("魔数"), "got: {error}");

        let too_small = root.write("small.onnx", &onnx_body(2));
        let error = validate_asset_path(det_onnx, &too_small).unwrap_err();
        assert!(error.contains("大小"), "got: {error}");

        let rec_config = &assets[3];
        let good_yml = root.write(
            "good.yml",
            b"Global:\n  model_name: TINY-REC\nPostProcess:\n  character_dict: []\n",
        );
        assert!(validate_asset_path(rec_config, &good_yml).is_ok());

        let wrong_marker = root.write("wrong.yml", b"Global:\n  model_name: OTHER\n");
        let error = validate_asset_path(rec_config, &wrong_marker).unwrap_err();
        assert!(error.contains("模型标记"), "got: {error}");

        let html = root.write("html.yml", b"<!DOCTYPE html><html></html>");
        let error = validate_asset_path(rec_config, &html).unwrap_err();
        assert!(error.contains("HTML"), "got: {error}");
    }

    #[test]
    fn paths_and_sources_resolve_user_then_portable() {
        let root = TempDir::new("paddle-paths");
        let env = ProbeEnv::for_test(root.path());
        let paths = paths_for_root(root.path());
        assert!(
            paths
                .det_model
                .ends_with("PP-OCRv6_small_det/inference.onnx")
        );
        assert!(
            paths
                .rec_config
                .ends_with("PP-OCRv6_small_rec/inference.yml")
        );
        assert_eq!(
            user_root(&env).unwrap(),
            root.path().join("local/Blushift/deps/paddleocr")
        );
        assert_eq!(
            portable_root(&env).unwrap(),
            root.path().join("app/data/deps/paddleocr")
        );

        // 完全未安装：缺失 4 个文件，计划安装到用户态目录。
        let inspection = inspect_models_inner(&env, None);
        assert_eq!(inspection.source, ModelSource::User);
        assert_eq!(inspection.missing.len(), 4);
        assert!(inspection.resolved.is_none());

        // 便携目录完整 → 解析到 portable；用户目录仍为空。
        fake_complete_models(&portable_root(&env).unwrap(), true, true);
        let resolved = resolve_models(&env).unwrap();
        assert_eq!(resolved.source, ModelSource::Portable);

        // 用户目录完整 → 用户态优先。
        fake_complete_models(&user_root(&env).unwrap(), true, true);
        let resolved = resolve_models(&env).unwrap();
        assert_eq!(resolved.source, ModelSource::User);
    }

    #[test]
    fn status_reports_model_files_independently_of_build_support() {
        let root = TempDir::new("paddle-status");
        let env = ProbeEnv::for_test(root.path());
        let status = status_with_override(&env, None);
        assert!(!status.available);
        assert_eq!(status.compiled_in, cfg!(feature = "ocr"));
        assert_eq!(status.windows_ocr_supported, cfg!(windows));
        assert_eq!(status.engine, "paddle");
        assert_eq!(status.version, "PP-OCRv6_small");
        assert_eq!(status.missing_files.len(), 4);
        assert!(status.invalid_files.is_empty());
        assert_eq!(status.expected_download_bytes, EXPECTED_DOWNLOAD_BYTES);
        assert_eq!(status.source, "user");
        assert_eq!(status.files.len(), 4);
        assert!(status.files.iter().all(|file| !file.present));
        assert!(
            status
                .model_dir
                .as_deref()
                .unwrap()
                .ends_with("paddleocr")
        );

        // 损坏的 rec onnx + 缺失 yml → invalid/missing 分别列出。
        fake_complete_models(&user_root(&env).unwrap(), true, false);
        std::fs::remove_file(user_root(&env).unwrap().join(MODEL_ASSETS[1].relative_name()))
            .unwrap();
        let status = status_with_override(&env, None);
        assert!(!status.available);
        assert_eq!(status.invalid_files.len(), 1);
        assert_eq!(status.missing_files.len(), 1);
        assert!(status.invalid_files[0].contains("PP-OCRv6_small_rec/inference.onnx"));

        // 两种构建都报告实际文件。只有包含推理引擎的构建报告可用。
        fake_complete_models(&user_root(&env).unwrap(), true, true);
        let status = status_with_override(&env, None);
        assert_eq!(status.available, cfg!(feature = "ocr"));
        assert!(status.invalid_files.is_empty());
        assert!(status.missing_files.is_empty());
        assert!(status.files.iter().all(|file| file.valid));
        assert_eq!(status.installed_bytes, EXPECTED_DOWNLOAD_BYTES);
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["compiledIn"], cfg!(feature = "ocr"));
        assert!(json.get("expectedDownloadBytes").is_some());
        assert!(json.get("missingFiles").is_some());
        assert!(json.get("installDir").is_some());
    }

    #[test]
    fn override_models_are_read_only_and_reported() {
        let root = TempDir::new("paddle-override");
        let env = ProbeEnv::for_test(root.path());
        let override_root = root.path().join("custom-models");
        fake_complete_models(&override_root, true, true);
        let status = status_with_override(&env, Some(&override_root));
        assert_eq!(status.available, cfg!(feature = "ocr"));
        assert_eq!(status.source, "override");
        assert_eq!(
            status.model_dir.as_deref().unwrap(),
            override_root.display().to_string()
        );

        // 不完整覆盖目录：状态明确不可用，不会偷偷回退用户/便携目录。
        let empty_override = root.path().join("empty-models");
        std::fs::create_dir_all(&empty_override).unwrap();
        let status = status_with_override(&env, Some(&empty_override));
        assert!(!status.available);
        assert_eq!(status.source, "override");
        assert_eq!(status.missing_files.len(), 4);
        if cfg!(feature = "ocr") {
            assert!(status.detail.contains(MODELS_ENV_OVERRIDE));
        } else {
            assert!(status.detail.contains("ocr 特性已关闭"));
        }

        // 解析失败给出稳定错误码（不完整覆盖目录不会被静默替换为用户/便携模型）。
        let inspection = inspect_models_inner(&env, Some(&empty_override));
        assert!(inspection.resolved.is_none());
    }

    #[cfg(not(feature = "ocr"))]
    #[test]
    fn slim_build_rejects_inference_and_install_even_with_complete_models() {
        use crate::deps::downloader::MockFetcher;

        let root = TempDir::new("paddle-feature-disabled");
        let env = ProbeEnv::for_test(root.path());
        let models = portable_root(&env).unwrap();
        fake_complete_models(&models, true, true);
        let status = status_with_override(&env, None);
        assert!(!status.compiled_in);
        assert!(!status.available);
        assert_eq!(status.source, "portable");
        assert!(status.detail.contains("更换启用 ocr 特性的构建"));

        let image = root.write("menu.png", b"stub");
        let error = ocr_chapter_names(image.to_str().unwrap(), 1, None, &env).unwrap_err();
        assert!(error.starts_with("[OCR_ENGINE_UNAVAILABLE]"), "{error}");

        let fetcher = MockFetcher::new();
        let error = install_models_with(&env, &fetcher, None, INSTALL_TIMEOUT).unwrap_err();
        assert!(error.starts_with("[OCR_ENGINE_UNAVAILABLE]"), "{error}");
        assert_eq!(fetcher.request_count(), 0);
        assert!(!install_root(&env).unwrap().exists());
    }

    #[test]
    fn install_downloads_validates_and_atomically_replaces() {
        use crate::deps::downloader::MockFetcher;
        let root = TempDir::new("paddle-install-ok");
        let target = root.path().join("paddleocr");
        // 预置旧模型（成功安装后应被替换）。
        std::fs::create_dir_all(target.join(DET_MODEL_DIR)).unwrap();
        std::fs::write(target.join(DET_MODEL_DIR).join(MODEL_FILE_NAME), b"OLD-ONNX").unwrap();
        let assets = tiny_assets();
        let fetcher = MockFetcher::new();
        mock_all_assets(&fetcher, &assets);
        let report = install_models_with_assets(
            &target,
            &fetcher,
            &assets,
            None,
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(
            report.bytes,
            assets
                .iter()
                .map(|asset| asset.expected_bytes)
                .sum::<u64>()
        );
        assert_eq!(report.files.len(), 4);
        assert_eq!(fetcher.request_count(), 4);
        for asset in &assets {
            let path = target.join(asset.relative_name());
            assert!(path.is_file(), "缺少 {}", path.display());
            // 新文件已替换（旧内容不再存在）。
            assert_ne!(std::fs::read(&path).unwrap(), b"OLD-ONNX");
        }
        // staging 与备份均已清理。
        let leftovers = std::fs::read_dir(&target)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            leftovers.iter().all(|name| !name.starts_with(".staging-")),
            "staging 未清理：{leftovers:?}"
        );
        assert!(
            !leftovers.iter().any(|name| name.contains(".bak-")),
            "备份未清理：{leftovers:?}"
        );
    }

    #[test]
    fn install_failure_keeps_existing_models() {
        use crate::deps::downloader::MockFetcher;
        let root = TempDir::new("paddle-install-fail");
        let target = root.path().join("paddleocr");
        let assets = tiny_assets();
        // 旧模型：4 个文件均为 OLD。
        for asset in &assets {
            let path = target.join(asset.relative_name());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"OLD").unwrap();
        }
        let fetcher = MockFetcher::new();
        // 前 2 个正常，第 3 个（rec onnx）返回 HTML → 校验失败。
        for (index, asset) in assets.iter().enumerate() {
            if index == 2 {
                fetcher.push_bytes(b"<!DOCTYPE html><html>login</html>");
            } else {
                let body = match asset.content {
                    ModelContent::Onnx => onnx_body(asset.expected_bytes as usize),
                    ModelContent::Yaml => {
                        format!("Global:\n  model_name: {}\n", asset.marker.unwrap()).into_bytes()
                    }
                };
                fetcher.push_bytes(body);
            }
        }
        let error = install_models_with_assets(
            &target,
            &fetcher,
            &assets,
            None,
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap_err();
        assert!(
            error.starts_with("[OCR_PADDLE_MODEL_INVALID]"),
            "got: {error}"
        );
        for asset in &assets {
            assert_eq!(
                std::fs::read(target.join(asset.relative_name())).unwrap(),
                b"OLD",
                "失败安装改动了旧模型：{}",
                asset.relative_name()
            );
        }
        assert!(
            !std::fs::read_dir(&target)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().starts_with(".staging-")),
            "staging 未清理"
        );
    }

    #[test]
    fn install_commit_failure_rolls_back_previous_files() {
        use crate::deps::downloader::MockFetcher;
        let root = TempDir::new("paddle-install-rollback");
        let target = root.path().join("paddleocr");
        // 旧模型：det 已存在（将在第 1 个文件替换成功），rec 也存在（第 2 个文件将失败）。
        let old_det_path = target.join(DET_MODEL_DIR).join(MODEL_FILE_NAME);
        let old_rec_path = target.join(REC_MODEL_DIR).join(MODEL_FILE_NAME);
        std::fs::create_dir_all(old_det_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(old_rec_path.parent().unwrap()).unwrap();
        std::fs::write(&old_det_path, b"OLD-DET").unwrap();
        std::fs::write(&old_rec_path, b"OLD-REC").unwrap();
        // 在 rec 的备份路径上预置「目录」：rename(文件 → 目录) 必然失败，且与进程/序号无关。
        for sequence in 0..=64u64 {
            let blocker = old_rec_path.with_file_name(format!(
                "{MODEL_FILE_NAME}.bak-{}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&blocker).unwrap();
        }

        let det_asset = ModelAsset {
            kind: ModelKind::Det,
            content: ModelContent::Onnx,
            file_name: MODEL_FILE_NAME,
            url: "https://example.test/det.onnx",
            min_bytes: 8,
            max_bytes: 64,
            expected_bytes: 16,
            marker: None,
        };
        let rec_asset = ModelAsset {
            kind: ModelKind::Rec,
            ..det_asset
        };
        let assets = vec![det_asset, rec_asset];
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(onnx_body(16));
        fetcher.push_bytes(onnx_body(16));
        let error = install_models_with_assets(
            &target,
            &fetcher,
            &assets,
            None,
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap_err();
        assert!(
            error.starts_with("[OCR_PADDLE_INSTALL_FAILED]"),
            "got: {error}"
        );
        assert!(error.contains("已回滚"), "got: {error}");
        assert_eq!(
            std::fs::read(&old_det_path).unwrap(),
            b"OLD-DET",
            "回滚应恢复第 1 个已替换文件的旧内容"
        );
        assert_eq!(
            std::fs::read(&old_rec_path).unwrap(),
            b"OLD-REC",
            "失败文件不应被替换"
        );
        assert!(
            !std::fs::read_dir(target.join(DET_MODEL_DIR))
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().contains(".bak-")
                    && entry.path().is_file()),
            "回滚后仍有备份文件"
        );
        assert!(
            !std::fs::read_dir(&target)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().starts_with(".staging-")),
            "staging 未清理"
        );
    }

    #[test]
    fn install_cancel_and_timeout_do_not_touch_disk() {
        use crate::deps::downloader::MockFetcher;
        let root = TempDir::new("paddle-install-cancel");
        let target = root.path().join("paddleocr");
        let assets = tiny_assets();

        let fetcher = MockFetcher::new();
        let cancel = CancelToken::new();
        cancel.cancel();
        let error = install_models_with_assets(
            &target,
            &fetcher,
            &assets,
            Some(&cancel),
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap_err();
        assert!(
            error.starts_with("[OCR_PADDLE_INSTALL_CANCELLED]"),
            "got: {error}"
        );
        assert_eq!(fetcher.request_count(), 0);

        let fetcher = MockFetcher::new();
        let error = install_models_with_assets(
            &target,
            &fetcher,
            &assets,
            None,
            Instant::now() - Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(
            error.starts_with("[OCR_PADDLE_INSTALL_TIMEOUT]"),
            "got: {error}"
        );
        assert_eq!(fetcher.request_count(), 0);
        assert!(
            !target.exists()
                || !std::fs::read_dir(&target)
                    .unwrap()
                    .filter_map(Result::ok)
                    .any(|entry| entry.file_name().to_string_lossy().starts_with(".staging-")),
            "超时路径留下了 staging"
        );
    }

    #[test]
    fn install_download_error_is_structured() {
        use crate::deps::downloader::MockFetcher;
        let root = TempDir::new("paddle-install-net");
        let target = root.path().join("paddleocr");
        let assets = tiny_assets();
        let fetcher = MockFetcher::new();
        fetcher.push_error("模拟断网");
        let error = install_models_with_assets(
            &target,
            &fetcher,
            &assets,
            None,
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap_err();
        assert!(
            error.starts_with("[OCR_PADDLE_DOWNLOAD_FAILED]"),
            "got: {error}"
        );
        assert!(!target.join(assets[0].relative_name()).exists());
    }

    fn ocr_word(text: &str, x: f64, y: f64, width: f64) -> OcrWord {
        OcrWord {
            text: text.to_string(),
            x,
            y,
            width,
            height: 20.0,
        }
    }

    fn ocr_line(words: Vec<OcrWord>) -> OcrLine {
        let text = ocr::join_words(words.iter().map(|word| word.text.as_str()));
        OcrLine { text, words }
    }

    /// 模拟真实两列菜单：页眉/页脚、高亮行漏标签（1/11）、第三列背景文字并入标题行。
    fn enhancement_fixture_lines() -> Vec<OcrLine> {
        let mut lines = vec![
            ocr_line(vec![
                ocr_word("Language", 481.0, 16.0, 64.0),
                ocr_word("THE DREAMER", 746.0, 16.0, 120.0),
            ]),
            ocr_line(vec![
                ocr_word("Chapter Selection", 98.0, 50.0, 110.0),
                ocr_word("English", 338.0, 50.0, 60.0),
            ]),
            ocr_line(vec![
                ocr_word("Opening VCR", 98.0, 168.0, 90.0),
                ocr_word("18", 322.0, 168.0, 16.0),
                ocr_word("Spirit Chant", 350.0, 168.0, 77.0),
            ]),
        ];
        let mut y = 198.0;
        for label in 2..=10u32 {
            lines.push(ocr_line(vec![
                ocr_word(&format!("{label:02}"), 67.0, y, 19.0),
                ocr_word(&format!("Left {label}"), 100.0, y, 90.0),
                ocr_word(&format!("{}", label + 17), 322.0, y, 16.0),
                ocr_word(&format!("Right {}", label + 17), 351.0, y, 90.0),
            ]));
            y += 25.0;
        }
        lines.push(ocr_line(vec![
            ocr_word("The Pilgrim", 99.0, 425.0, 75.0),
            ocr_word("28", 321.0, 425.0, 17.0),
            ocr_word("NOVA FIVE☆ ULTRA LIVE Opening VCR", 352.0, 425.0, 188.0),
            ocr_word("明方舟", 820.0, 425.0, 47.0),
            ocr_word("202", 946.0, 425.0, 45.0),
        ]));
        let mut y = 452.0;
        for label in 12..=17u32 {
            lines.push(ocr_line(vec![
                ocr_word(&format!("{label:02}"), 67.0, y, 19.0),
                ocr_word(&format!("Left {label}"), 100.0, y, 90.0),
                ocr_word(&format!("{}", label + 17), 322.0, y, 16.0),
                ocr_word(&format!("Right {}", label + 17), 351.0, y, 90.0),
            ]));
            y += 25.0;
        }
        lines.push(ocr_line(vec![
            ocr_word("Back", 17.0, 678.0, 36.0),
            ocr_word("1", 1229.0, 678.0, 51.0),
        ]));
        lines
    }

    #[test]
    fn enhance_fills_missed_labels_and_trims_background_text() {
        let lines = enhancement_fixture_lines();
        let candidates = enhance_chapter_candidates(&lines, 34, Vec::new());
        assert_eq!(candidates.len(), 34);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.source == CandidateSource::NumberLabel),
            "全部候选都应是数字标签行：{candidates:?}"
        );
        let labels = candidates
            .iter()
            .map(|candidate| candidate.label.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(labels, (1..=34).collect::<Vec<_>>());
        // 高亮行漏识别的 1 / 11 用行首标题补回。
        assert_eq!(candidates[0].name, "Opening VCR");
        assert_eq!(candidates[10].name, "The Pilgrim");
        // 第三列背景文字（明方舟 / 202）不进入章节名。
        let label28 = candidates
            .iter()
            .find(|candidate| candidate.label == Some(28))
            .unwrap();
        assert_eq!(label28.name, "NOVA FIVE☆ ULTRA LIVE Opening VCR");
        assert!(!label28.name.contains("明方舟"));

        // 页眉/页脚在编号网格之外，不能作为兜底章节名；不足时补 Chapter N。
        let header = ChapterNameCandidate {
            name: "Chapter Selection".to_string(),
            source: CandidateSource::OcrLine,
            label: None,
            line_text: Some("Chapter Selection".to_string()),
            x: 98.0,
            y: 50.0,
            width: 110.0,
            height: 20.0,
            padded: false,
        };
        let footer = ChapterNameCandidate {
            name: "Back".to_string(),
            source: CandidateSource::OcrLine,
            label: None,
            line_text: Some("Back 1".to_string()),
            x: 17.0,
            y: 678.0,
            width: 36.0,
            height: 20.0,
            padded: false,
        };
        let with_fallback = enhance_chapter_candidates(&lines, 35, vec![header, footer]);
        assert_eq!(with_fallback.len(), 35);
        assert_eq!(with_fallback[34].name, "Chapter 35");
        assert!(with_fallback[34].padded);
        assert!(
            with_fallback
                .iter()
                .all(|candidate| candidate.name != "Chapter Selection" && candidate.name != "Back")
        );
    }

    #[test]
    fn enhance_handles_merged_and_separate_labels_on_the_same_row() {
        let lines = vec![
            ocr_line(vec![
                ocr_word("01", 60.0, 100.0, 20.0),
                ocr_word("Opening", 92.0, 100.0, 70.0),
                ocr_word("02Journey", 182.0, 100.0, 105.0),
            ]),
            ocr_line(vec![
                ocr_word("03、序曲", 60.0, 130.0, 104.0),
                ocr_word("04", 185.0, 130.0, 18.0),
                ocr_word("Finale", 215.0, 130.0, 60.0),
                ocr_word("Watermark", 330.0, 130.0, 90.0),
            ]),
            ocr_line(vec![
                ocr_word("06", 60.0, 190.0, 20.0),
                ocr_word("2024 Live", 92.0, 190.0, 80.0),
            ]),
            ocr_line(vec![
                ocr_word("07", 60.0, 220.0, 20.0),
                ocr_word("2AM", 92.0, 220.0, 50.0),
            ]),
            ocr_line(vec![
                ocr_word("08", 60.0, 250.0, 20.0),
                ocr_word("2 Worlds", 92.0, 250.0, 70.0),
            ]),
            ocr_line(vec![
                ocr_word("05", 60.0, 280.0, 20.0),
                ocr_word("09 Epilogue", 92.0, 280.0, 90.0),
            ]),
        ];
        let candidates = enhance_chapter_candidates(&lines, 9, ocr::select_chapter_names(&lines, 9));
        for (index, name) in [
            "Opening",
            "Journey",
            "序曲",
            "Finale",
            "Chapter 5",
            "2024 Live",
            "2AM",
            "2 Worlds",
            "Epilogue",
        ]
        .into_iter()
        .enumerate()
        {
            let candidate = &candidates[index];
            assert_eq!(candidate.name, name);
            assert_eq!(candidate.padded, index == 4);
            assert_eq!(candidate.label, (index != 4).then_some(index as u32 + 1));
        }
    }

    #[test]
    fn enhance_assigns_orphan_to_its_column_without_filling_an_earlier_gap() {
        let lines = vec![
            ocr_line(vec![
                ocr_word("01 Opening", 60.0, 100.0, 100.0),
                ocr_word("05 Aerial", 320.0, 100.0, 100.0),
            ]),
            ocr_line(vec![
                ocr_word("02 Journey", 60.0, 130.0, 100.0),
                ocr_word("Reprise", 350.0, 130.0, 70.0),
            ]),
            ocr_line(vec![
                ocr_word("04 Finale", 60.0, 160.0, 100.0),
                ocr_word("07 Farewell", 320.0, 160.0, 100.0),
            ]),
        ];
        let candidates = enhance_chapter_candidates(&lines, 7, ocr::select_chapter_names(&lines, 7));
        assert!(candidates[2].padded);
        assert_eq!(candidates[2].label, None);
        assert_eq!(candidates[5].name, "Reprise");
        assert_eq!(candidates[5].label, Some(6));
    }

    #[test]
    fn enhance_leaves_unproven_or_competing_orphan_matches_padded() {
        let lines = vec![
            ocr_line(vec![ocr_word("Unrelated Heading", 95.0, 72.0, 100.0)]),
            ocr_line(vec![ocr_word("07 Opening", 60.0, 100.0, 100.0)]),
            ocr_line(vec![ocr_word("Ambiguous Title", 95.0, 130.0, 100.0)]),
            ocr_line(vec![ocr_word("10 Journey", 60.0, 190.0, 100.0)]),
            ocr_line(vec![ocr_word("Competing Title", 95.0, 215.0, 100.0)]),
            ocr_line(vec![ocr_word("Other Title", 95.0, 240.0, 100.0)]),
            ocr_line(vec![ocr_word("12 Finale", 60.0, 265.0, 100.0)]),
        ];
        let candidates =
            enhance_chapter_candidates(&lines, 12, ocr::select_chapter_names(&lines, 12));
        for label in [6, 8, 9, 11] {
            let candidate = &candidates[label - 1];
            assert!(candidate.padded, "{candidate:?}");
            assert_eq!(candidate.name, format!("Chapter {label}"));
        }
    }

    #[test]
    fn enhance_uses_the_expected_row_when_only_one_label_is_missing() {
        let lines = vec![
            ocr_line(vec![ocr_word("01 Opening", 60.0, 100.0, 100.0)]),
            ocr_line(vec![ocr_word("Nearby Watermark", 95.0, 120.0, 110.0)]),
            ocr_line(vec![ocr_word("Reprise", 95.0, 165.0, 100.0)]),
            ocr_line(vec![ocr_word("03 Finale", 60.0, 230.0, 100.0)]),
        ];
        let candidates = enhance_chapter_candidates(&lines, 3, ocr::select_chapter_names(&lines, 3));
        assert_eq!(candidates[1].label, Some(2));
        assert_eq!(candidates[1].name, "Reprise");
    }

    #[test]
    fn enhance_leaves_a_visible_label_with_an_unread_title_padded() {
        let lines = vec![
            ocr_line(vec![ocr_word("01 Opening", 60.0, 100.0, 100.0)]),
            ocr_line(vec![ocr_word("02", 60.0, 135.0, 20.0)]),
            ocr_line(vec![ocr_word("Background Text", 95.0, 165.0, 115.0)]),
            ocr_line(vec![ocr_word("03 Finale", 60.0, 230.0, 100.0)]),
        ];
        let candidates = enhance_chapter_candidates(&lines, 3, ocr::select_chapter_names(&lines, 3));
        assert!(candidates[1].padded);
        assert_eq!(candidates[1].name, "Chapter 2");
    }

    #[test]
    fn enhance_keeps_numbered_slots_without_shifting_on_missing_label() {
        // 编号 3 缺失：第 4 章必须留在 slot 3（不能因缺号被挤到 slot 2）。
        let lines = vec![
            ocr_line(vec![
                ocr_word("1", 67.0, 100.0, 19.0),
                ocr_word("Opening", 100.0, 100.0, 90.0),
            ]),
            ocr_line(vec![
                ocr_word("2", 67.0, 130.0, 19.0),
                ocr_word("Journey", 100.0, 130.0, 90.0),
            ]),
            ocr_line(vec![
                ocr_word("4", 67.0, 160.0, 19.0),
                ocr_word("Finale", 100.0, 160.0, 90.0),
            ]),
        ];
        let candidates = enhance_chapter_candidates(&lines, 4, Vec::new());
        assert_eq!(candidates.len(), 4);
        assert_eq!(candidates[0].name, "Opening");
        assert_eq!(candidates[0].label, Some(1));
        assert_eq!(candidates[1].name, "Journey");
        assert_eq!(candidates[2].name, "Chapter 3");
        assert!(candidates[2].padded);
        assert_eq!(candidates[3].name, "Finale");
        assert_eq!(candidates[3].label, Some(4));
    }

    #[test]
    fn enhance_page_two_keeps_early_slots_padded_and_orphan_gets_page_label() {
        // Page 2：标签 7/8/10/11/12；第 9 章只识别到行首标题（无标签）。
        // 缺号 9 必须由该标题补回，且前面的 1..6 槽位保持 padded（前端与 Page 1 合并）。
        let lines = vec![
            ocr_line(vec![
                ocr_word("07", 67.0, 100.0, 19.0),
                ocr_word("Seven", 100.0, 100.0, 80.0),
            ]),
            ocr_line(vec![
                ocr_word("08", 67.0, 130.0, 19.0),
                ocr_word("Eight", 100.0, 130.0, 80.0),
            ]),
            // 第 9 章漏标签（行首标题），同行右列是第 10 章标签（用于触发行首标题提取）。
            ocr_line(vec![
                ocr_word("Nine", 100.0, 160.0, 60.0),
                ocr_word("10", 322.0, 160.0, 16.0),
                ocr_word("Ten", 350.0, 160.0, 60.0),
            ]),
            ocr_line(vec![
                ocr_word("11", 67.0, 190.0, 19.0),
                ocr_word("Eleven", 100.0, 190.0, 80.0),
            ]),
            ocr_line(vec![
                ocr_word("12", 67.0, 220.0, 19.0),
                ocr_word("Twelve", 100.0, 220.0, 80.0),
            ]),
        ];
        let candidates = enhance_chapter_candidates(&lines, 12, Vec::new());
        assert_eq!(candidates.len(), 12);
        for (index, candidate) in candidates.iter().take(6).enumerate() {
            assert_eq!(candidate.name, format!("Chapter {}", index + 1));
            assert!(candidate.padded, "Page 2 不应填充 slot {index}");
            assert_eq!(candidate.label, None);
        }
        assert_eq!(candidates[6].name, "Seven");
        assert_eq!(candidates[6].label, Some(7));
        assert_eq!(candidates[7].name, "Eight");
        assert_eq!(candidates[7].label, Some(8));
        // 行首无标签标题补的是当前页缺号 9，绝不能抢第 1 章。
        assert_eq!(candidates[8].name, "Nine");
        assert_eq!(candidates[8].label, Some(9));
        assert!(!candidates[8].padded);
        assert_eq!(candidates[9].label, Some(10));
        assert_eq!(candidates[10].label, Some(11));
        assert_eq!(candidates[11].label, Some(12));
        assert!(candidates.iter().all(|candidate| candidate.label != Some(1)));
    }

    #[test]
    fn regions_cluster_into_rows_sorted_by_x() {
        let regions = vec![
            PaddleTextRegion {
                text: "  Opening\u{00a0} ".to_string(),
                confidence: 0.99,
                points: vec![
                    (100.0, 10.0),
                    (200.0, 10.0),
                    (200.0, 30.0),
                    (100.0, 30.0),
                ],
            },
            PaddleTextRegion {
                text: "1.".to_string(),
                confidence: 0.98,
                points: vec![(10.0, 12.0), (40.0, 12.0), (40.0, 32.0), (10.0, 32.0)],
            },
            PaddleTextRegion {
                text: "Night".to_string(),
                confidence: 0.9,
                points: vec![(20.0, 60.0), (90.0, 60.0), (90.0, 80.0), (20.0, 80.0)],
            },
            PaddleTextRegion {
                text: "2.".to_string(),
                confidence: 0.4,
                points: vec![(0.0, 62.0), (16.0, 62.0), (16.0, 82.0), (0.0, 82.0)],
            },
            PaddleTextRegion {
                text: "•••".to_string(),
                confidence: 0.99,
                points: vec![(0.0, 0.0), (5.0, 0.0), (5.0, 5.0), (0.0, 5.0)],
            },
        ];
        let (lines, warnings) = regions_to_ocr_lines(&regions);
        assert_eq!(lines.len(), 2);
        // 行首/行尾的项目符号与编号标点被清洗（`1.` → `1`）。
        assert_eq!(lines[0].text, "1 Opening");
        assert_eq!(lines[1].text, "2 Night");
        assert_eq!(lines[0].words.len(), 2);
        assert_eq!(lines[0].words[0].text, "1");
        assert_eq!(lines[0].words[1].text, "Opening");
        assert!(warnings.iter().any(|warning| warning.contains("纯符号")));
        assert!(warnings.iter().any(|warning| warning.contains("低置信度")));

        // 转换出的行可直接交给现有启发式。
        let candidates = ocr::select_chapter_names(&lines, 2);
        assert_eq!(candidates[0].name, "Opening");
        assert_eq!(candidates[0].label, Some(1));
        assert_eq!(candidates[1].name, "Night");
    }

    #[test]
    fn regions_with_large_vertical_overlap_share_a_row_even_when_centers_differ() {
        // 高框 0..100（center=50）与矮框 92..100（center=96，diff=46 > max_height*0.45=45）。
        // 垂直交集 8px / min(100,8)=1.0 >= ROW_OVERLAP_RATIO，必须聚成同一行；
        // 旧的反向区间公式 overlap=0 时会错误地拆成两行。
        let regions = vec![
            PaddleTextRegion {
                text: "1".to_string(),
                confidence: 0.99,
                points: vec![(0.0, 0.0), (20.0, 0.0), (20.0, 100.0), (0.0, 100.0)],
            },
            PaddleTextRegion {
                text: "Opening".to_string(),
                confidence: 0.99,
                points: vec![(50.0, 92.0), (150.0, 92.0), (150.0, 100.0), (50.0, 100.0)],
            },
        ];
        let (lines, _) = regions_to_ocr_lines(&regions);
        assert_eq!(lines.len(), 1, "垂直重叠 1.0 的两框应在同一行：{lines:?}");
        assert_eq!(lines[0].words.len(), 2);
        assert_eq!(lines[0].text, "1 Opening");
        let candidates = ocr::select_chapter_names(&lines, 1);
        assert_eq!(candidates[0].name, "Opening");
        assert_eq!(candidates[0].label, Some(1));
    }

    #[test]
    fn regions_keep_cjk_without_spaces_and_drop_empty() {
        let regions = vec![
            PaddleTextRegion {
                text: "第".to_string(),
                confidence: 0.9,
                points: vec![(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0)],
            },
            PaddleTextRegion {
                text: "1".to_string(),
                confidence: 0.9,
                points: vec![(20.0, 0.0), (30.0, 0.0), (30.0, 20.0), (20.0, 20.0)],
            },
            PaddleTextRegion {
                text: "章".to_string(),
                confidence: 0.9,
                points: vec![(30.0, 0.0), (50.0, 0.0), (50.0, 20.0), (30.0, 20.0)],
            },
            PaddleTextRegion {
                text: "\u{200b}".to_string(),
                confidence: 0.9,
                points: vec![(0.0, 50.0), (1.0, 50.0), (1.0, 51.0), (0.0, 51.0)],
            },
        ];
        let (lines, _) = regions_to_ocr_lines(&regions);
        assert_eq!(lines.len(), 1);
        // CJK 词之间不插空格（join_words 规则）；归一化/选名复用 Windows OCR 同一条链路。
        assert_eq!(lines[0].text, "第1章");
        let candidates = ocr::select_chapter_names(&lines, 1);
        assert_eq!(candidates[0].name, "第1章");
    }

    #[test]
    fn engine_detail_mentions_models_and_runtime() {
        let detail = engine_detail();
        assert!(detail.contains("PP-OCRv6_small"));
        assert!(detail.contains("pure-onnx-ocr 0.3.2"));
        assert!(detail.contains("tract"));
    }

    #[test]
    fn human_bytes_formats_mib() {
        assert_eq!(human_bytes(EXPECTED_DOWNLOAD_BYTES), "29.7 MiB");
        assert_eq!(human_bytes(512), "512 B");
    }

    /// 真实 OCR（模型已由 `BLUSHIFT_PADDLEOCR_MODELS` 预置/预下载；不联网、不重复下载）。
    ///
    /// 运行方式：
    /// `BLUSHIFT_PADDLEOCR_REAL_TEST=1 BLUSHIFT_PADDLEOCR_MODELS=C:\Temp\paddle-models \
    ///  BLUSHIFT_PADDLEOCR_TEST_IMAGE=C:\Temp\g-chapters-menu5.png \
    ///  cargo test --lib real_paddle_ocr_with_existing_models_when_enabled -- --ignored --nocapture`
    #[cfg(feature = "ocr")]
    #[test]
    #[ignore = "真实 Paddle OCR（BLUSHIFT_PADDLEOCR_MODELS 指向预下载模型）；需 BLUSHIFT_PADDLEOCR_REAL_TEST=1"]
    fn real_paddle_ocr_with_existing_models_when_enabled() {
        if std::env::var("BLUSHIFT_PADDLEOCR_REAL_TEST").as_deref() != Ok("1") {
            eprintln!("跳过：未设置 BLUSHIFT_PADDLEOCR_REAL_TEST=1");
            return;
        }
        let Some(root) = override_root_from_env() else {
            eprintln!("跳过：未设置 {MODELS_ENV_OVERRIDE}");
            return;
        };
        let env = ProbeEnv::for_test(&root);
        let status = status_with_override(&env, Some(&root));
        println!(
            "status: available={} source={} bytes={} detail={}",
            status.available, status.source, status.installed_bytes, status.detail
        );
        assert!(status.available, "预下载模型不完整：{status:?}");

        let image = std::env::var("BLUSHIFT_PADDLEOCR_TEST_IMAGE")
            .unwrap_or_else(|_| r"C:\Temp\g-chapters-menu5.png".to_string());
        let started = Instant::now();
        let (result, candidates, warnings) =
            ocr_chapter_names(&image, 34, Some("en-US"), &env).expect("真实 Paddle OCR 失败");
        println!(
            "ocr: {}x{}, {} lines, {} candidates, {} ms, warnings={:?}",
            result.width,
            result.height,
            result.lines.len(),
            candidates.len(),
            started.elapsed().as_millis(),
            warnings
        );
        for (index, line) in result.lines.iter().enumerate() {
            println!(
                "RAW {:02} y={:.0} text={:?} words={:?}",
                index + 1,
                line.words.first().map(|word| word.y).unwrap_or_default(),
                line.text,
                line.words
                    .iter()
                    .map(|word| format!(
                        "{}@{:.0}+{:.0}",
                        word.text, word.x, word.width
                    ))
                    .collect::<Vec<_>>()
            );
        }
        for (index, candidate) in candidates.iter().enumerate() {
            println!(
                "{:02} [{}] {} (label={:?}, x={:.0}, y={:.0})",
                index + 1,
                candidate.source.as_str(),
                candidate.name,
                candidate.label,
                candidate.x,
                candidate.y
            );
        }
        assert_eq!(candidates.len(), 34);
        // 真实菜单（1280x720，两列 34 章）：34 个都应是数字标签行；高亮行漏识别的
        // 1/11 由行首标题补回，第三列背景文字不应混入章节名。
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.source == CandidateSource::NumberLabel),
            "非数字标签候选：{candidates:?}"
        );
        assert_eq!(candidates[0].name, "Opening VCR");
        assert_eq!(candidates[10].name, "The Pilgrim");
        assert!(
            !candidates
                .iter()
                .any(|candidate| candidate.name.contains("Chapter Selection")
                    || candidate.name.contains("明方舟"))
        );

        // 引擎缓存：同一进程第二次 OCR 不再重新加载/优化模型。
        let warm_started = Instant::now();
        let (_, warm_candidates, _) =
            ocr_chapter_names(&image, 34, Some("en-US"), &env).expect("第二次 Paddle OCR 失败");
        println!("warm ocr: {} ms", warm_started.elapsed().as_millis());
        assert_eq!(
            warm_candidates
                .iter()
                .map(|candidate| candidate.name.clone())
                .collect::<Vec<_>>(),
            candidates
                .iter()
                .map(|candidate| candidate.name.clone())
                .collect::<Vec<_>>()
        );
    }

    /// 真实下载 + 真实 OCR（联网约 31 MB，仅显式门禁运行）。
    ///
    /// 运行方式：
    /// `BLUSHIFT_PADDLEOCR_REAL_TEST=1 BLUSHIFT_PADDLEOCR_TEST_IMAGE=C:\Temp\g-chapters-menu5.png \
    ///  cargo test --lib real_paddle_download_and_ocr_when_enabled -- --ignored --nocapture`
    #[cfg(feature = "ocr")]
    #[test]
    #[ignore = "真实下载 PP-OCRv6 small（约 31 MB）并识别菜单截图；需 BLUSHIFT_PADDLEOCR_REAL_TEST=1"]
    fn real_paddle_download_and_ocr_when_enabled() {
        if std::env::var("BLUSHIFT_PADDLEOCR_REAL_TEST").as_deref() != Ok("1") {
            eprintln!("跳过：未设置 BLUSHIFT_PADDLEOCR_REAL_TEST=1");
            return;
        }
        let root = TempDir::new("paddle-real");
        let env = ProbeEnv::for_test(root.path());
        let fetcher = default_fetcher();
        let installed = install_models_with(&env, &fetcher, None, INSTALL_TIMEOUT)
            .expect("真实下载/安装 PP-OCRv6 small 失败");
        println!(
            "installed: {} bytes, {} files, {} ms, dir={}",
            installed.bytes,
            installed.files.len(),
            installed.elapsed_ms,
            installed.model_dir
        );
        assert!(installed.installed);
        assert_eq!(installed.files.len(), 4);

        let image = std::env::var("BLUSHIFT_PADDLEOCR_TEST_IMAGE")
            .unwrap_or_else(|_| r"C:\Temp\g-chapters-menu5.png".to_string());
        assert!(
            Path::new(&image).is_file(),
            "真实 OCR 测试图片不存在：{image}（可用 BLUSHIFT_PADDLEOCR_TEST_IMAGE 指定）"
        );
        let started = Instant::now();
        let (result, candidates, warnings) =
            ocr_chapter_names(&image, 34, Some("en-US"), &env).expect("真实 Paddle OCR 失败");
        println!(
            "ocr: {}x{}, {} lines, {} candidates, {} ms, warnings={:?}",
            result.width,
            result.height,
            result.lines.len(),
            candidates.len(),
            started.elapsed().as_millis(),
            warnings
        );
        for (index, candidate) in candidates.iter().enumerate() {
            println!(
                "{:02} [{}] {} (label={:?}, x={:.0}, y={:.0})",
                index + 1,
                candidate.source.as_str(),
                candidate.name,
                candidate.label,
                candidate.x,
                candidate.y
            );
        }
        assert_eq!(candidates.len(), 34);
        assert!(!result.lines.is_empty(), "真实菜单截图未识别出文本");
        let padded = candidates
            .iter()
            .filter(|candidate| candidate.padded)
            .count();
        assert!(
            padded < 34,
            "真实菜单截图一个章节名都没识别出来（全部 Chapter N 兜底）"
        );
    }
}
