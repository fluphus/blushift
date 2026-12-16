//! 菜单 OCR：调用 Windows 内置 OCR（`Windows.Media.Ocr`，PowerShell 5.1 投影），
//! 并用纯函数启发式从 OCR 行/词坐标里挑出「章节名」。
//!
//! # 进程边界与脚本来源
//!
//! Windows OCR 没有稳定的直连 Rust 接口（WinRT 元数据/激活需要额外依赖），这里走
//! **嵌入 + 进程隔离**：
//! - 脚本源码在 `tools/ocr/win-ocr.ps1`，编译期通过 `include_str!` 嵌入二进制；
//! - 运行时把脚本落盘到应用缓存 `<cache>/chapter-menu/win-ocr.ps1` 再以
//!   `powershell.exe -ExecutionPolicy Bypass -File …` 调用（安装包无需附带 tools 目录）；
//! - 结果由脚本写入 UTF-8 JSON 文件（`-OutputPath`）再读回，**避免 PowerShell 5.1
//!   重定向 stdout 时的 ANSI 代码页把日文/中文章节名转坏**；
//! - 结构化错误：缺 PowerShell / 缺脚本 / 图片不存在/不可解码 / OCR 语言未安装 等都有稳定
//!   `[OCR_*]` 错误码；测试可注入 `CommandRunner`，默认不执行任何真实进程。
//!
//! # 启发式（纯函数 [`select_chapter_names`]）
//!
//! 1. **数字标签 + 同行右侧文本优先**：行内找到 `1` / `01.` / `第 1 章` 的数字标签词后，
//!    取同一行里位于标签右侧的词拼成章节名；同一行可含多个标签（网格菜单）；
//! 2. 行内没有词级标签时，回退解析整行文本 `"1. Opening"` / `"01 Opening"`；
//! 3. 有效编号直接映射到对应章节，缺号不前移。没有有效编号时按菜单格排序；
//! 4. 过滤 `Back`/`Play`/`Setup`/`Top Menu` 等 UI 文案（**精确匹配**，不误伤
//!    `Play Me` 这类真实章节名）、纯数字/纯符号行、`Chapter 1` 这类占位行；
//! 5. CJK 词拼接不插空格（Windows OCR 对中日文常按字/词切分）；仍不足 N 个时补
//!    `Chapter N`（`padded=true`，命令层 warning 会说明）。
//!
//! 章节时间**不来自 OCR**：时间一律由 [`super::mpls`] 的 `.mpls` PlayListMark 提供。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::deps::env::ProbeEnv;
use crate::deps::smoke::{CommandOutput, CommandRunner};

use super::{MAX_CHAPTER_NAME_CHARS, cache_dir_for_env, coded, codes};

/// Windows OCR 脚本（编译期嵌入；运行时落盘到缓存）。
pub const EMBEDDED_OCR_SCRIPT: &str = include_str!("../../../../tools/ocr/win-ocr.ps1");
/// 落盘脚本文件名。
pub const OCR_SCRIPT_FILE_NAME: &str = "win-ocr.ps1";
/// OCR 进程超时（首次加载语言模型可能较慢；正常 1–5 秒）。
pub const OCR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
/// 图片大小上限（菜单截图通常 < 10 MiB；32 MiB 足够 4K PNG）。
pub const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
/// 源路径长度上限。
pub const MAX_IMAGE_PATH_CHARS: usize = 4096;
/// 单次 OCR 返回的章节候选数量上限（与写盘上限一致：支持 101–500 章 MPLS 播放列表）。
pub const MAX_OCR_COUNT: usize = super::MAX_CHAPTERS;
/// 支持/推荐的 OCR 语言（Windows OCR 语言包标签）。
pub const SUPPORTED_LANGUAGES: [&str; 4] = ["en-US", "ja", "zh-Hans-CN", "zh-Hant-HK"];
/// 默认 OCR 语言（Blushift 主要面向中文用户菜单，但截图多为英文片名；默认英文最稳）。
pub const DEFAULT_LANGUAGE: &str = "en-US";
/// PowerShell 显式路径覆盖（测试/故障排查）。
pub const POWERSHELL_ENV_OVERRIDE: &str = "BLUSHIFT_POWERSHELL";
/// OCR 脚本显式路径覆盖（测试/故障排查；设置后必须存在）。
pub const OCR_SCRIPT_ENV_OVERRIDE: &str = "BLUSHIFT_OCR_PS1";

const IMAGE_EXTENSIONS: [&str; 7] = ["png", "jpg", "jpeg", "bmp", "tif", "tiff", "gif"];

/// OCR 识别出的一个词及其像素包围盒。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrWord {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default)]
    pub width: f64,
    #[serde(default)]
    pub height: f64,
}

/// OCR 识别出的一行（含分词坐标）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrLine {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub words: Vec<OcrWord>,
}

/// OCR 进程返回。
#[derive(Debug, Clone, PartialEq)]
pub struct OcrResult {
    pub language: String,
    pub width: u32,
    pub height: u32,
    pub lines: Vec<OcrLine>,
}

/// 候选章节名来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateSource {
    /// 数字标签 + 同行右侧文本。
    NumberLabel,
    /// 无数字标签时按菜单布局取得的文本。
    OcrLine,
    /// OCR 不足 N 个时的 `Chapter N` 兜底。
    Fallback,
}

impl CandidateSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NumberLabel => "number_label",
            Self::OcrLine => "ocr_line",
            Self::Fallback => "fallback",
        }
    }
}

/// OCR 启发式输出的章节名候选。
#[derive(Debug, Clone, PartialEq)]
pub struct ChapterNameCandidate {
    /// 清洗后的章节名（非空）。
    pub name: String,
    pub source: CandidateSource,
    /// 数字标签（如 `01` → 1；无标签为 `None`）。
    pub label: Option<u32>,
    /// 命中 OCR 行的原始文本（诊断/去重用）。
    pub line_text: Option<String>,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// 是否为 `Chapter N` 兜底名。
    pub padded: bool,
}

/// OCR 环境（可注入：PowerShell/脚本/缓存目录；单测不执行真实进程、不碰用户目录）。
#[derive(Debug, Clone)]
pub struct OcrEnv {
    /// 显式覆盖的 PowerShell（设置后必须存在，配置错误不静默回退）。
    pub powershell_override: Option<PathBuf>,
    /// PowerShell 候选路径（按优先级；只做 `is_file` 检查）。
    pub powershell_candidates: Vec<PathBuf>,
    /// 显式覆盖的 OCR 脚本（设置后必须存在）。
    pub script_override: Option<PathBuf>,
    /// 脚本落盘/OCR 中间文件目录。
    pub cache_dir: Option<PathBuf>,
}

impl OcrEnv {
    /// 生产环境：`BLUSHIFT_POWERSHELL` → `%SystemRoot%\System32\WindowsPowerShell\v1.0\
    /// powershell.exe` → `PATH`；脚本覆盖来自 `BLUSHIFT_OCR_PS1`。
    pub fn from_process() -> Self {
        let env = ProbeEnv::from_process();
        Self::from_probe_env(&env)
    }

    /// 从探测环境快照构造（便于复用，不重复读环境）。
    pub fn from_probe_env(env: &ProbeEnv) -> Self {
        let powershell_override = std::env::var_os(POWERSHELL_ENV_OVERRIDE).map(PathBuf::from);
        let script_override = std::env::var_os(OCR_SCRIPT_ENV_OVERRIDE).map(PathBuf::from);
        let mut powershell_candidates = Vec::new();
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            powershell_candidates.push(
                PathBuf::from(system_root)
                    .join("System32")
                    .join("WindowsPowerShell")
                    .join("v1.0")
                    .join("powershell.exe"),
            );
        }
        for dir in &env.path_dirs {
            powershell_candidates.push(dir.join("powershell.exe"));
        }
        Self {
            powershell_override,
            powershell_candidates,
            script_override,
            cache_dir: cache_dir_for_env(env),
        }
    }

    /// 测试/注入用环境（不读真实环境变量）。
    #[cfg(test)]
    pub fn for_test(cache_dir: Option<PathBuf>) -> Self {
        Self {
            powershell_override: None,
            powershell_candidates: Vec::new(),
            script_override: None,
            cache_dir,
        }
    }
}

// ─── 路径/输入校验 ──────────────────────────────────────────────────────────

/// 规整 OCR 语言标签（容许常见别名），输出 [`SUPPORTED_LANGUAGES`] 中的规范标签。
pub fn normalize_language(raw: Option<&str>) -> Result<String, String> {
    let trimmed = raw.map(str::trim).filter(|value| !value.is_empty());
    let Some(trimmed) = trimmed else {
        return Ok(DEFAULT_LANGUAGE.to_string());
    };
    let canonical = match trimmed {
        value if value.eq_ignore_ascii_case("en") || value.eq_ignore_ascii_case("en-us") => "en-US",
        value if value.eq_ignore_ascii_case("ja") || value.eq_ignore_ascii_case("ja-jp") => "ja",
        value
            if value.eq_ignore_ascii_case("zh-cn")
                || value.eq_ignore_ascii_case("zh-hans")
                || value.eq_ignore_ascii_case("zh-hans-cn") =>
        {
            "zh-Hans-CN"
        }
        value
            if value.eq_ignore_ascii_case("zh-tw")
                || value.eq_ignore_ascii_case("zh-hk")
                || value.eq_ignore_ascii_case("zh-hant")
                || value.eq_ignore_ascii_case("zh-hant-hk") =>
        {
            "zh-Hant-HK"
        }
        _ => {
            return Err(coded(
                codes::OCR_LANGUAGE_UNSUPPORTED,
                format!(
                    "不支持的 OCR 语言：{trimmed:?}（可选：{}）",
                    SUPPORTED_LANGUAGES.join(" / ")
                ),
            ));
        }
    };
    Ok(canonical.to_string())
}

/// 校验章节数量：`1..=MAX_OCR_COUNT`。
pub fn validate_count(count: usize) -> Result<usize, String> {
    if !(1..=MAX_OCR_COUNT).contains(&count) {
        return Err(coded(
            codes::OCR_INPUT_INVALID,
            format!("章节数量超出范围：{count}（允许 1–{MAX_OCR_COUNT}）"),
        ));
    }
    Ok(count)
}

/// 校验图片路径：绝对路径、存在、普通文件、允许的扩展名、大小 0 < size ≤ 32 MiB。
pub fn validate_image_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(coded(
            codes::OCR_INPUT_INVALID,
            "图片路径为空：请先截取/选择菜单截图",
        ));
    }
    if trimmed.chars().count() > MAX_IMAGE_PATH_CHARS {
        return Err(coded(
            codes::OCR_INPUT_INVALID,
            format!("图片路径过长（上限 {MAX_IMAGE_PATH_CHARS} 字符）"),
        ));
    }
    if trimmed
        .chars()
        .any(|ch| ch == '\0' || (ch.is_control() && ch != '\t'))
    {
        return Err(coded(
            codes::OCR_INPUT_INVALID,
            "图片路径包含控制字符/NUL：已拒绝",
        ));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(coded(
            codes::OCR_INPUT_INVALID,
            format!("图片路径必须是绝对路径：{trimmed:?}"),
        ));
    }
    let metadata = std::fs::metadata(&path).map_err(|error| {
        coded(
            codes::OCR_IMAGE_NOT_FOUND,
            format!("图片不存在或不可读（{}）：{error}", path.display()),
        )
    })?;
    if !metadata.is_file() {
        return Err(coded(
            codes::OCR_IMAGE_INVALID,
            format!("图片路径不是普通文件：{}", path.display()),
        ));
    }
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    if !extension
        .as_deref()
        .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext))
    {
        return Err(coded(
            codes::OCR_IMAGE_UNSUPPORTED,
            format!(
                "不支持的图片格式：{}（支持：{}）",
                path.display(),
                IMAGE_EXTENSIONS.join(" / ")
            ),
        ));
    }
    if metadata.len() == 0 {
        return Err(coded(
            codes::OCR_IMAGE_INVALID,
            format!("图片为空文件：{}", path.display()),
        ));
    }
    if metadata.len() > MAX_IMAGE_BYTES {
        return Err(coded(
            codes::OCR_IMAGE_TOO_LARGE,
            format!(
                "图片过大：{}（{} 字节，上限 {MAX_IMAGE_BYTES}）",
                path.display(),
                metadata.len()
            ),
        ));
    }
    Ok(path)
}

/// 把路径转成 Windows OCR 可接受的绝对路径（去掉 `\\?\` 扩展前缀）。
pub fn canonical_image_path(path: &Path) -> Result<PathBuf, String> {
    let canonical = path.canonicalize().map_err(|error| {
        coded(
            codes::OCR_IMAGE_NOT_FOUND,
            format!("无法解析图片绝对路径（{}）：{error}", path.display()),
        )
    })?;
    #[cfg(windows)]
    {
        let text = canonical.to_string_lossy().into_owned();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{rest}")));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(rest));
        }
    }
    Ok(canonical)
}

// ─── 脚本/PowerShell 定位 ───────────────────────────────────────────────────

/// 定位 PowerShell 可执行文件。
pub fn resolve_powershell(env: &OcrEnv) -> Result<PathBuf, String> {
    if let Some(override_path) = env.powershell_override.as_ref() {
        if override_path.is_file() {
            return Ok(override_path.clone());
        }
        return Err(coded(
            codes::OCR_POWERSHELL_NOT_FOUND,
            format!(
                "{POWERSHELL_ENV_OVERRIDE}={} 不存在或不是文件：配置错误时不静默回退",
                override_path.display()
            ),
        ));
    }
    env.powershell_candidates
        .iter()
        .find(|candidate| candidate.is_file())
        .cloned()
        .ok_or_else(|| {
            coded(
                codes::OCR_POWERSHELL_NOT_FOUND,
                "未找到 powershell.exe（Windows PowerShell 5.1）：请确认 \
                 %SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe 存在（Windows 10/11 自带）"
                    .to_string(),
            )
        })
}

/// 定位 OCR 脚本：显式覆盖优先；否则把嵌入脚本落盘到缓存目录。
pub fn resolve_script(env: &OcrEnv) -> Result<PathBuf, String> {
    if let Some(override_path) = env.script_override.as_ref() {
        if override_path.is_file() {
            return Ok(override_path.clone());
        }
        return Err(coded(
            codes::OCR_SCRIPT_NOT_FOUND,
            format!(
                "{OCR_SCRIPT_ENV_OVERRIDE}={} 不存在或不是文件",
                override_path.display()
            ),
        ));
    }
    let dir = env.cache_dir.clone().ok_or_else(|| {
        coded(
            codes::OCR_CACHE_UNAVAILABLE,
            "无法定位 OCR 脚本缓存目录（%LOCALAPPDATA% 缺失且临时目录不可用）",
        )
    })?;
    materialize_embedded_script(&dir)
}

/// 把嵌入脚本写到 `dir/win-ocr.ps1`；内容一致时复用，避免每次 OCR 都重写。
pub fn materialize_embedded_script(dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|error| {
        coded(
            codes::OCR_SCRIPT_WRITE_FAILED,
            format!("创建 OCR 脚本缓存目录失败（{}）：{error}", dir.display()),
        )
    })?;
    let target = dir.join(OCR_SCRIPT_FILE_NAME);
    if std::fs::read(&target).is_ok_and(|bytes| bytes.as_slice() == EMBEDDED_OCR_SCRIPT.as_bytes())
    {
        return Ok(target);
    }
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let temp = dir.join(format!(
        "{OCR_SCRIPT_FILE_NAME}.tmp-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&temp, EMBEDDED_OCR_SCRIPT.as_bytes()).map_err(|error| {
        coded(
            codes::OCR_SCRIPT_WRITE_FAILED,
            format!("写入 OCR 脚本失败（{}）：{error}", temp.display()),
        )
    })?;
    let renamed = std::fs::rename(&temp, &target);
    if renamed.is_err() {
        // Windows 上目标已存在时 rename 会失败：删旧再改名（并发下另一个线程可能已写好，
        // 此时同名内容一致，直接复用即可）。
        let _ = std::fs::remove_file(&target);
        if let Err(error) = std::fs::rename(&temp, &target) {
            let _ = std::fs::remove_file(&temp);
            if std::fs::read(&target)
                .is_ok_and(|bytes| bytes.as_slice() == EMBEDDED_OCR_SCRIPT.as_bytes())
            {
                return Ok(target);
            }
            return Err(coded(
                codes::OCR_SCRIPT_WRITE_FAILED,
                format!("保存 OCR 脚本失败（{}）：{error}", target.display()),
            ));
        }
    }
    Ok(target)
}

// ─── 进程调用 ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct RawOcrResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    available: Vec<String>,
    #[serde(default)]
    language: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    lines: Vec<OcrLine>,
}

/// 临时产物清理守卫（Drop 时尽力删除 OCR JSON）。
struct TempFileGuard {
    path: PathBuf,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 全流程：校验输入 → 定位 PowerShell/脚本 → 调脚本 → 解析 JSON → 启发式选名。
pub fn ocr_chapter_names(
    image_path: &str,
    count: usize,
    language: Option<&str>,
    env: &OcrEnv,
    runner: &dyn CommandRunner,
) -> Result<(OcrResult, Vec<ChapterNameCandidate>, Vec<String>), String> {
    let count = validate_count(count)?;
    let language = normalize_language(language)?;
    let image_path = validate_image_path(image_path)?;
    let powershell = resolve_powershell(env)?;
    let script = resolve_script(env)?;
    let result = run_ocr_process(&image_path, &language, &powershell, &script, env, runner)?;

    let candidates = select_chapter_names(&result.lines, count);
    let warnings = candidate_warnings(&result.lines, &candidates, count);
    Ok((result, candidates, warnings))
}

/// 根据 OCR 行与启发式候选生成用户可见警告（Windows OCR / Paddle OCR 共用）。
///
/// 纯函数：只读入参，不访问文件系统/进程；保证两套引擎的提示文案一致。
pub fn candidate_warnings(
    lines: &[OcrLine],
    candidates: &[ChapterNameCandidate],
    count: usize,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut recognized = candidates
        .iter()
        .take(count)
        .filter(|candidate| !candidate.padded)
        .peekable();
    if lines.is_empty() {
        warnings.push("OCR 未识别到任何文本（菜单可能未显示/画面过暗/语言包不匹配）".to_string());
    } else if recognized.peek().is_none() {
        warnings.push(
            "OCR 未识别出可用的章节名（无「数字标签+右侧文本」也无可选文本行）；请换菜单页/语言重试"
                .to_string(),
        );
    } else if !recognized.any(|candidate| candidate.label.is_some()) {
        warnings.push(
            "未识别到可用编号，名称按菜单位置排列；请对照原图核对行列顺序和漏读项。".to_string(),
        );
    }
    warnings
}

/// 调用 PowerShell OCR 脚本并解析其 UTF-8 JSON 结果（不含启发式）。
pub fn run_ocr_process(
    image_path: &Path,
    language: &str,
    powershell: &Path,
    script: &Path,
    env: &OcrEnv,
    runner: &dyn CommandRunner,
) -> Result<OcrResult, String> {
    let image_absolute = canonical_image_path(image_path)?;
    let output_dir = env.cache_dir.clone().unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&output_dir).map_err(|error| {
        coded(
            codes::OCR_CACHE_UNAVAILABLE,
            format!("创建 OCR 临时目录失败（{}）：{error}", output_dir.display()),
        )
    })?;
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let output_path = output_dir.join(format!(
        "ocr-{}-{}.json",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _guard = TempFileGuard {
        path: output_path.clone(),
    };

    let image_text = image_absolute.to_string_lossy().into_owned();
    let script_text = script.to_string_lossy().into_owned();
    let output_text = output_path.to_string_lossy().into_owned();
    let args = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        script_text.as_str(),
        "-ImagePath",
        image_text.as_str(),
        "-LanguageTag",
        language,
        "-OutputPath",
        output_text.as_str(),
    ];
    let output = runner
        .run_version(powershell, &args, OCR_TIMEOUT)
        .map_err(|error| {
            let code = if error.kind() == std::io::ErrorKind::TimedOut {
                codes::OCR_TIMEOUT
            } else {
                codes::OCR_PROCESS_FAILED
            };
            coded(
                code,
                format!("运行 Windows OCR 失败（{}）：{error}", powershell.display()),
            )
        })?;

    if !output_path.is_file() {
        return Err(coded(
            codes::OCR_PROCESS_FAILED,
            format!(
                "Windows OCR 未产生结果文件（退出码 {:?}）：{}",
                output.status_code,
                combined_output_excerpt(&output)
            ),
        ));
    }
    let bytes = std::fs::read(&output_path).map_err(|error| {
        coded(
            codes::OCR_RESULT_INVALID,
            format!("读取 OCR 结果失败（{}）：{error}", output_path.display()),
        )
    })?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    let response: RawOcrResponse = serde_json::from_str(text).map_err(|error| {
        coded(
            codes::OCR_RESULT_INVALID,
            format!(
                "OCR 结果 JSON 无法解析（{}）：{error}；退出码 {:?}；{}",
                output_path.display(),
                output.status_code,
                combined_output_excerpt(&output)
            ),
        )
    })?;

    if !response.ok {
        let code = match response.code.as_str() {
            "OCR_LANGUAGE_UNAVAILABLE" => codes::OCR_LANGUAGE_UNAVAILABLE,
            "OCR_IMAGE_NOT_FOUND" => codes::OCR_IMAGE_NOT_FOUND,
            "OCR_IMAGE_INVALID" => codes::OCR_IMAGE_INVALID,
            "OCR_WINRT_UNAVAILABLE" => codes::OCR_WINRT_UNAVAILABLE,
            _ => codes::OCR_PROCESS_FAILED,
        };
        let mut message = format!("Windows OCR 失败：{}", response.message);
        if !response.available.is_empty() {
            message.push_str(&format!(
                "（已安装 OCR 语言：{}）",
                response.available.join(" / ")
            ));
        }
        return Err(coded(code, message));
    }

    Ok(OcrResult {
        language: if response.language.is_empty() {
            language.to_string()
        } else {
            response.language
        },
        width: response.width,
        height: response.height,
        lines: response.lines,
    })
}

fn combined_output_excerpt(output: &CommandOutput) -> String {
    let mut text = output.combined();
    text = text.trim().to_string();
    const LIMIT: usize = 1200;
    if text.chars().count() > LIMIT {
        text = text.chars().take(LIMIT).collect::<String>() + "…（截断）";
    }
    if text.is_empty() {
        "（无输出）".to_string()
    } else {
        text
    }
}

// ─── OCR 启发式（纯函数）───────────────────────────────────────────────────

const LABEL_X_TOLERANCE: f64 = 3.0;

/// 从 OCR 行/词坐标里选出 `count` 个章节名候选（纯函数，可单测）。
///
/// 规则见模块文档；任何输入都不会 panic。返回长度恒为 `count`（不足补 `Chapter N`）。
pub fn select_chapter_names(lines: &[OcrLine], count: usize) -> Vec<ChapterNameCandidate> {
    if count == 0 {
        return Vec::new();
    }
    let views: Vec<LineView> = lines.iter().filter_map(LineView::new).collect();

    // 1) 数字标签 + 同行右侧文本。
    let mut numbered: Vec<ChapterNameCandidate> = Vec::new();
    for view in &views {
        numbered.extend(numbered_candidates(view));
    }
    pair_detached_labels(&views, count, &mut numbered);
    numbered.sort_by(|left, right| {
        left.label
            .cmp(&right.label)
            .then(left.y.total_cmp(&right.y))
            .then(left.x.total_cmp(&right.x))
    });
    let mut seen_labels: Vec<u32> = Vec::new();
    numbered.retain(|candidate| match candidate.label {
        Some(label) if seen_labels.contains(&label) => false,
        Some(label) => {
            seen_labels.push(label);
            true
        }
        None => true,
    });

    // 2) 编号直接落槽位：`label = N` → `slots[N - 1]`。缺失编号保留空槽，
    //    这样第 10 章缺失不会把第 11 章挤到 slot 9；Page 2（标签 7..=12）也
    //    不会覆盖 Page 1 的前 6 个槽位（保持 `padded: true` 供前端合并）。
    let mut slots: Vec<Option<ChapterNameCandidate>> = vec![None; count];
    for candidate in numbered {
        let Some(label) = candidate.label else {
            continue;
        };
        if (1..=count as u32).contains(&label) {
            let slot = &mut slots[(label - 1) as usize];
            if slot.is_none() {
                *slot = Some(candidate);
            }
        }
    }
    let placed_numbered = slots.iter().any(Option::is_some);

    if !placed_numbered {
        for (slot, cell) in slots
            .iter_mut()
            .zip(super::reading_order::unnumbered(lines))
        {
            *slot = Some(cell);
        }
    }

    // 4) 仍不足 N 个 → `Chapter N` 兜底（槽位序号即章节号）。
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

/// OCR 行视图（词已清洗；bbox = 词包围盒并集）。
struct LineView {
    text: String,
    words: Vec<OcrWord>,
    bbox: (f64, f64, f64, f64),
}

impl LineView {
    fn new(line: &OcrLine) -> Option<Self> {
        let words: Vec<OcrWord> = line
            .words
            .iter()
            .filter(|word| !word.text.trim().is_empty())
            .cloned()
            .collect();
        let text = if line.text.trim().is_empty() {
            join_words(words.iter().map(|word| word.text.as_str()))
        } else {
            line.text.trim().to_string()
        };
        if text.is_empty() {
            return None;
        }
        let bbox = if words.is_empty() {
            (0.0, 0.0, 0.0, 0.0)
        } else {
            let x = words
                .iter()
                .map(|word| word.x)
                .fold(f64::INFINITY, f64::min);
            let y = words
                .iter()
                .map(|word| word.y)
                .fold(f64::INFINITY, f64::min);
            let right = words
                .iter()
                .map(|word| word.x + word.width)
                .fold(f64::NEG_INFINITY, f64::max);
            let bottom = words
                .iter()
                .map(|word| word.y + word.height)
                .fold(f64::NEG_INFINITY, f64::max);
            (x, y, right - x, bottom - y)
        };
        Some(Self { text, words, bbox })
    }
}

/// 日语等菜单中，Windows OCR 有时把同一行的编号和正文作为两条记录，且
/// 记录顺序与画面无关。仅补齐紧邻、同高、单一对应的空槽，不改原始 OCR 行。
fn pair_detached_labels(views: &[LineView], count: usize, named: &mut Vec<ChapterNameCandidate>) {
    let mut labels = std::collections::BTreeMap::new();
    for line in views {
        let [word] = line.words.as_slice() else {
            continue;
        };
        let Some(label) = parse_label_token(&word.text) else {
            continue;
        };
        if label > 0 && label as usize <= count && parse_label_token(&line.text) == Some(label) {
            // 两个孤立编号相同，无法判断归属。
            labels
                .entry(label)
                .and_modify(|v| *v = None)
                .or_insert(Some(word));
        }
    }
    let mut pairs = Vec::new();
    for (label, word) in labels {
        let Some(word) = word else { continue };
        if named.iter().any(|item| item.label == Some(label)) {
            continue;
        }
        let mut nearby = views.iter().enumerate().filter(|(_, line)| {
            let (x, y, _, height) = line.bbox;
            let gap = x - (word.x + word.width);
            let offset = (y + height / 2.0 - word.y - word.height / 2.0).abs();
            height > 0.0
                && word.height > 0.0
                && (0.5..=2.0).contains(&(height / word.height))
                && (0.0..=2.0 * word.height).contains(&gap)
                && offset <= 0.35 * word.height
                && !line.words.is_empty()
                && split_label_and_title(&line.text, true).is_none()
                && line
                    .words
                    .iter()
                    .all(|part| parse_label_token(&part.text).is_none())
        });
        if let Some((index, _)) = nearby.next()
            && nearby.next().is_none()
        {
            pairs.push((label, word, index));
        }
    }
    for &(label, word, index) in &pairs {
        if pairs
            .iter()
            .any(|&(other, _, i)| index == i && other != label)
        {
            continue;
        }
        let title = &views[index];
        let name = join_words(title.words.iter().map(|part| part.text.as_str()));
        let bbox = segment_bbox(title.words.iter(), word);
        push_number_candidate(named, title, label, &name, bbox);
    }
}

/// 单行中的「数字标签 + 右侧文本」候选（同一行可有多个，支持网格菜单）。
fn numbered_candidates(view: &LineView) -> Vec<ChapterNameCandidate> {
    let mut candidates = Vec::new();
    if view.words.is_empty() {
        if let Some((label, name)) = split_label_from_text(&view.text) {
            push_number_candidate(&mut candidates, view, label, &name, view.bbox);
        }
        return candidates;
    }
    let words = &view.words;
    let mut index = 0usize;
    while index < words.len() {
        let current = &words[index];
        let token = current.text.trim();
        let Some(label) = parse_label_token(token) else {
            index += 1;
            continue;
        };
        // 标签右侧、下一个数字标签之前的词属于本节章节名（网格菜单同一行可有多章）。
        let mut segment_end = words.len();
        for probe in index + 1..words.len() {
            if parse_label_token(words[probe].text.trim()).is_some() {
                segment_end = probe;
                break;
            }
        }
        let segment: Vec<&OcrWord> = words[index + 1..segment_end]
            .iter()
            .filter(|word| {
                !word.text.trim().is_empty()
                    // 章节名必须在标签右侧（允许少量 OCR 包围盒重叠）。
                    && word.x + word.width > current.x + LABEL_X_TOLERANCE
            })
            .collect();
        let name = join_words(segment.iter().map(|word| word.text.as_str()));
        let bbox = segment_bbox(segment.iter().copied(), current);
        push_number_candidate(&mut candidates, view, label, &name, bbox);
        index = if segment_end > index + 1 {
            segment_end
        } else {
            index + 1
        };
    }
    // 词级没有拆出名字（OCR 把 "1.Opening" 当一个词）→ 整行文本回退。
    if candidates.is_empty() {
        if let Some((label, name)) = split_label_from_text(&view.text) {
            push_number_candidate(&mut candidates, view, label, &name, view.bbox);
        }
    }
    candidates
}

fn segment_bbox<'a>(
    words: impl Iterator<Item = &'a OcrWord>,
    label: &OcrWord,
) -> (f64, f64, f64, f64) {
    let mut x = label.x;
    let mut y = label.y;
    let mut right = label.x + label.width;
    let mut bottom = label.y + label.height;
    for word in words {
        x = x.min(word.x);
        y = y.min(word.y);
        right = right.max(word.x + word.width);
        bottom = bottom.max(word.y + word.height);
    }
    (x, y, (right - x).max(0.0), (bottom - y).max(0.0))
}

fn push_number_candidate(
    candidates: &mut Vec<ChapterNameCandidate>,
    view: &LineView,
    label: u32,
    raw_name: &str,
    bbox: (f64, f64, f64, f64),
) {
    let name = normalize_name(raw_name);
    if name.is_empty()
        || !looks_like_name(&name)
        || is_ui_text(&name)
        || is_generic_chapter_label(&name)
    {
        return;
    }
    candidates.push(ChapterNameCandidate {
        name,
        source: CandidateSource::NumberLabel,
        label: Some(label),
        line_text: Some(view.text.clone()),
        x: bbox.0,
        y: bbox.1,
        width: bbox.2,
        height: bbox.3,
        padded: false,
    });
}

/// 解析一个词是否是数字标签（`1`、`01`、`01.`、`#2`、`第 1 章` 的 `1`）。
pub(crate) fn parse_label_token(raw: &str) -> Option<u32> {
    let stripped = raw.trim().trim_start_matches('#').trim();
    let stripped = stripped.trim_end_matches(is_label_separator);
    if stripped.is_empty()
        || stripped.len() > 3
        || !stripped.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    stripped.parse::<u32>().ok().filter(|label| *label <= 999)
}

/// 从整行文本解析 `"1. Opening"` / `"01 Opening"` / `"1、序曲"` 形式的标签。
fn split_label_from_text(raw: &str) -> Option<(u32, String)> {
    split_label_and_title(raw, false).map(|(label, title)| (label, title.to_string()))
}

/// Paddle 在同一 OCR 行内可能识别多个区域。分隔符、前导零或 CJK 正文可标记编号边界，
/// 避免把 `2AM`、`2024 Live` 之类的标题中的数字当作新标签。
pub(super) fn split_label_and_title(raw: &str, require_boundary: bool) -> Option<(u32, &str)> {
    let text = raw.trim().trim_start_matches('#').trim();
    let digits_end = text.bytes().take(3).take_while(u8::is_ascii_digit).count();
    if digits_end == 0 {
        return None;
    }
    let rest = &text[digits_end..];
    let zero_padded = digits_end > 1 && text.starts_with('0');
    if require_boundary
        && !rest.starts_with(|character: char| {
            character.is_whitespace()
                || is_label_separator(character)
                || (character.is_alphabetic() && (zero_padded || is_cjk_like(character)))
        })
    {
        return None;
    }
    let title = rest
        .trim_start()
        .trim_start_matches(is_label_separator)
        .trim_start();
    let label = text[..digits_end].parse().ok()?;
    (!title.is_empty()).then_some((label, title))
}

fn is_label_separator(character: char) -> bool {
    matches!(
        character,
        '.' | ':' | '：' | '、' | ')' | '）' | '|' | '-' | '–' | '—'
    )
}

/// 规范化章节名：折叠空白、去掉 CJK 字间 OCR 空格、裁剪首尾标点/分隔符、
/// 截断到名称长度上限。
pub fn normalize_name(raw: &str) -> String {
    let mut text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    text = remove_spaces_between_cjk(&text);
    text = text
        .trim_matches(|character: char| {
            character.is_whitespace()
                || matches!(
                    character,
                    '.' | ':'
                        | ';'
                        | ','
                        | '|'
                        | '·'
                        | '•'
                        | '>'
                        | '»'
                        | '›'
                        | '<'
                        | '«'
                        | '‹'
                        | '-'
                        | '–'
                        | '—'
                        | '_'
                        | '/'
                        | '\\'
                )
        })
        .to_string();
    if text.chars().count() > MAX_CHAPTER_NAME_CHARS {
        text = text.chars().take(MAX_CHAPTER_NAME_CHARS).collect();
        text = text.trim_end().to_string();
    }
    text
}

/// 去掉 CJK 字符之间的空格（Windows OCR 对中日文常逐字输出并用空格分隔）。
fn remove_spaces_between_cjk(text: &str) -> String {
    if !text.contains(' ') {
        return text.to_string();
    }
    let characters: Vec<char> = text.chars().collect();
    let mut output = String::with_capacity(text.len());
    for (index, character) in characters.iter().copied().enumerate() {
        if character == ' ' {
            let previous = output.chars().last();
            let next = characters.get(index + 1).copied();
            if previous.is_some_and(is_cjk_like) && next.is_some_and(is_cjk_like) {
                continue;
            }
        }
        output.push(character);
    }
    output
}

/// 拼接 OCR 词：CJK/全角标点之间不插空格，其它按空格连接。
pub(crate) fn join_words<'a>(words: impl Iterator<Item = &'a str>) -> String {
    let mut result = String::new();
    for raw in words {
        let word = raw.trim();
        if word.is_empty() {
            continue;
        }
        if !result.is_empty() {
            let left = result.chars().last().unwrap_or(' ');
            let right = word.chars().next().unwrap_or(' ');
            if !is_cjk_like(left)
                && !is_cjk_like(right)
                && !is_opening_punctuation(left)
                && !is_closing_punctuation(right)
            {
                result.push(' ');
            }
        }
        result.push_str(word);
    }
    result
}

pub(crate) fn is_cjk_like(character: char) -> bool {
    matches!(character as u32,
        0x3000..=0x303F   // CJK 标点
        | 0x3040..=0x30FF // 平假名/片假名
        | 0x3400..=0x4DBF // CJK 扩展 A
        | 0x4E00..=0x9FFF // CJK 统一表意
        | 0xF900..=0xFAFF // CJK 兼容表意
        | 0xAC00..=0xD7AF // 韩文
        | 0xFF01..=0xFF60 // 全角 ASCII 变体/标点
        | 0xFFE0..=0xFFE6
    )
}

fn is_opening_punctuation(character: char) -> bool {
    matches!(
        character,
        '(' | '（' | '[' | '【' | '「' | '『' | '《' | '〈' | '“' | '‘'
    )
}

fn is_closing_punctuation(character: char) -> bool {
    matches!(
        character,
        ')' | '）' | ']' | '】' | '」' | '』' | '》' | '〉' | '”' | '’' | ',' | '.' | '，' | '。'
    )
}

/// 「像章节名」：1–120 字符、至少 2 个字母/汉字、排除纯数字/符号。
pub(crate) fn looks_like_name(text: &str) -> bool {
    let trimmed = text.trim();
    let length = trimmed.chars().count();
    if length == 0 || length > MAX_CHAPTER_NAME_CHARS {
        return false;
    }
    let letters = trimmed
        .chars()
        .filter(|character| character.is_alphabetic())
        .count();
    letters >= 2
}

/// `Chapter 3` / `Scene 02` 这类占位行（不是真正的章节名）。
pub(crate) fn is_generic_chapter_label(text: &str) -> bool {
    let normalized = text.trim().to_lowercase();
    for prefix in ["chapter", "chap.", "chap", "ch.", "scene", "episode", "ep."] {
        if let Some(rest) = normalized.strip_prefix(prefix) {
            let rest = rest.trim();
            if !rest.is_empty() && rest.chars().all(|character| character.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

/// UI 文案精确过滤（大小写不敏感；只做整词/整句匹配，不误伤真实章节名）。
///
/// 英文/中文/日文常见菜单项都覆盖；CJK OCR 常在字间插空格，因此同时比较去空格形式
/// （`返 回` → `返回`），避免把「返回」误当章节名。
pub fn is_ui_text(text: &str) -> bool {
    let normalized = text
        .trim()
        .trim_end_matches(|character: char| {
            matches!(
                character,
                '.' | ':' | '：' | '>' | '»' | '›' | '|' | '-' | '–'
            )
        })
        .to_lowercase();
    let compact: String = normalized
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    UI_TEXTS.contains(&normalized.as_str()) || UI_TEXTS.contains(&compact.as_str())
}

const UI_TEXTS: [&str; 142] = [
    // English（常见光盘菜单/播放器 UI）
    "back",
    "go back",
    "return",
    "exit",
    "quit",
    "play",
    "play movie",
    "play film",
    "play all",
    "play all chapters",
    "play main feature",
    "resume",
    "resume movie",
    "resume playback",
    "continue",
    "start",
    "start movie",
    "start film",
    "menu",
    "main menu",
    "top menu",
    "pop-up menu",
    "popup menu",
    "pop up menu",
    "root menu",
    "title menu",
    "subtitle menu",
    "audio menu",
    "chapter menu",
    "setup",
    "settings",
    "configuration",
    "options",
    "special features",
    "bonus features",
    "bonus",
    "extras",
    "scenes",
    "scene selection",
    "scene index",
    "chapter selection",
    "chapter index",
    "chapters",
    "next",
    "previous",
    "next page",
    "previous page",
    "next chapter",
    "previous chapter",
    "audio",
    "audio options",
    "subtitles",
    "subtitle",
    "subtitles options",
    "subtitle options",
    "language",
    "languages",
    "angle",
    "angles",
    "trailer",
    "trailers",
    "search",
    "select",
    "ok",
    "cancel",
    "enter",
    "skip",
    "skip intro",
    "feature presentation",
    "index",
    "main feature",
    "play feature",
    "return to main menu",
    // 中文（简体/繁体；去空格后匹配）
    "返回",
    "返回主菜单",
    "主菜单",
    "顶部菜单",
    "弹出菜单",
    "播放",
    "播放电影",
    "播放全部",
    "继续播放",
    "开始",
    "设置",
    "设定",
    "选项",
    "字幕",
    "字幕选项",
    "音频",
    "音频选项",
    "语言",
    "角度",
    "章节",
    "章节选择",
    "场景",
    "场景选择",
    "花絮",
    "特典",
    "预告",
    "预告片",
    "搜索",
    "选择",
    "确定",
    "取消",
    "退出",
    "下一章",
    "上一章",
    "下一页",
    "上一页",
    "正片",
    "正片播放",
    // 日本語（去空格后匹配）
    "戻る",
    "メインメニュー",
    "トップメニュー",
    "ポップアップメニュー",
    "再生",
    "再生する",
    "本編再生",
    "すべて再生",
    "設定",
    "セットアップ",
    "オプション",
    "字幕",
    "音声",
    "言語",
    "角度",
    "チャプター",
    "チャプター選択",
    "シーン",
    "シーン選択",
    "特典",
    "予告",
    "予告編",
    "検索",
    "選択",
    "決定",
    "キャンセル",
    "終了",
    "次へ",
    "前へ",
    "メニュー",
    "スキップ",
];

// ─── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::smoke::CommandOutput;
    use crate::deps::test_support::TempDir;
    use std::sync::Mutex;

    fn word(text: &str, x: f64, y: f64, width: f64, height: f64) -> OcrWord {
        OcrWord {
            text: text.to_string(),
            x,
            y,
            width,
            height,
        }
    }

    fn line(text: &str, words: Vec<OcrWord>) -> OcrLine {
        OcrLine {
            text: text.to_string(),
            words,
        }
    }

    #[test]
    fn language_normalization_supports_aliases_and_rejects_unknown() {
        assert_eq!(normalize_language(None).unwrap(), "en-US");
        assert_eq!(normalize_language(Some("")).unwrap(), "en-US");
        assert_eq!(normalize_language(Some("en")).unwrap(), "en-US");
        assert_eq!(normalize_language(Some("ja-JP")).unwrap(), "ja");
        assert_eq!(normalize_language(Some("zh-cn")).unwrap(), "zh-Hans-CN");
        assert_eq!(
            normalize_language(Some("zh-Hant-HK")).unwrap(),
            "zh-Hant-HK"
        );
        let error = normalize_language(Some("fr-FR")).unwrap_err();
        assert!(
            error.starts_with("[OCR_LANGUAGE_UNSUPPORTED]"),
            "got: {error}"
        );
    }

    #[test]
    fn count_and_image_validation() {
        assert!(validate_count(0).is_err());
        assert!(validate_count(1).is_ok());
        // 与写盘上限一致：500 章通过，501 章拒绝（旧上限 100 会拒绝 101–500 章）。
        assert_eq!(MAX_OCR_COUNT, 500);
        assert!(validate_count(500).is_ok());
        assert!(validate_count(MAX_OCR_COUNT).is_ok());
        assert!(validate_count(501).is_err());
        assert!(validate_count(MAX_OCR_COUNT + 1).is_err());

        let root = TempDir::new("ocr-image");
        let image = root.write("menu.png", b"\x89PNG\r\n\x1a\nstub");
        assert_eq!(validate_image_path(image.to_str().unwrap()).unwrap(), image);

        assert!(
            validate_image_path("relative.png")
                .unwrap_err()
                .starts_with("[OCR_INPUT_INVALID]")
        );
        let missing = root.path().join("missing.png");
        assert!(
            validate_image_path(missing.to_str().unwrap())
                .unwrap_err()
                .starts_with("[OCR_IMAGE_NOT_FOUND]")
        );
        let unsupported = root.write("menu.webp", b"stub");
        assert!(
            validate_image_path(unsupported.to_str().unwrap())
                .unwrap_err()
                .starts_with("[OCR_IMAGE_UNSUPPORTED]")
        );
        let empty = root.write("empty.png", b"");
        assert!(
            validate_image_path(empty.to_str().unwrap())
                .unwrap_err()
                .starts_with("[OCR_IMAGE_INVALID]")
        );
    }

    #[test]
    fn canonical_image_path_strips_windows_verbatim_prefix() {
        let root = TempDir::new("ocr-canonical");
        let image = root.write("menu.png", b"stub");
        let canonical = canonical_image_path(&image).unwrap();
        assert!(canonical.is_absolute());
        #[cfg(windows)]
        assert!(
            !canonical.to_string_lossy().starts_with(r"\\?\"),
            "WinRT 不接受 \\\\?\\ 前缀：{}",
            canonical.display()
        );
    }

    #[test]
    fn label_token_parsing() {
        assert_eq!(parse_label_token("1"), Some(1));
        assert_eq!(parse_label_token("01."), Some(1));
        assert_eq!(parse_label_token("#2"), Some(2));
        assert_eq!(parse_label_token("3、"), Some(3));
        assert_eq!(parse_label_token("Chapter"), None);
        assert_eq!(parse_label_token("12a"), None);
        assert_eq!(parse_label_token(""), None);
    }

    #[test]
    fn split_label_from_text_handles_common_menu_formats() {
        assert_eq!(
            split_label_from_text("1. Opening"),
            Some((1, "Opening".to_string()))
        );
        assert_eq!(
            split_label_from_text("01  The Journey"),
            Some((1, "The Journey".to_string()))
        );
        assert_eq!(
            split_label_from_text("2、序曲"),
            Some((2, "序曲".to_string()))
        );
        assert_eq!(split_label_from_text("Chapter 1"), None);
        assert_eq!(split_label_from_text("1"), None);
    }

    #[test]
    fn number_label_with_right_side_text_is_preferred() {
        let lines = vec![
            line("1", vec![word("1", 100.0, 100.0, 20.0, 30.0)]),
            line(
                "3  City Lights",
                vec![
                    word("3", 100.0, 300.0, 20.0, 30.0),
                    word("City", 150.0, 300.0, 60.0, 30.0),
                    word("Lights", 215.0, 300.0, 80.0, 30.0),
                ],
            ),
            line(
                "1  Opening",
                vec![
                    word("1", 100.0, 100.0, 20.0, 30.0),
                    word("Opening", 150.0, 100.0, 120.0, 30.0),
                ],
            ),
            line(
                "2  The Journey",
                vec![
                    word("2", 100.0, 200.0, 20.0, 30.0),
                    word("The", 150.0, 200.0, 50.0, 30.0),
                    word("Journey", 205.0, 200.0, 100.0, 30.0),
                ],
            ),
        ];
        let candidates = select_chapter_names(&lines, 4);
        let names: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["Opening", "The Journey", "City Lights", "Chapter 4"]
        );
        assert_eq!(candidates[0].source, CandidateSource::NumberLabel);
        assert_eq!(candidates[0].label, Some(1));
        assert!(candidates[3].padded);
    }

    #[test]
    fn detached_labels_match_only_an_unambiguous_right_hand_title() {
        let row = |text: &str, x: f64, y: f64| line(text, vec![word(text, x, y, 34., 24.)]);
        let rows = vec![
            row("05", 10., 210.),
            row("01", 10., 10.),
            row("02", 10., 60.),
            row("03", 10., 110.),
            row("04", 10., 160.),
            row("End Credits", 68., 207.),
            row("Ambiguous", 62., 60.),
            row("Duplicate", 65., 61.),
            row("Too far", 300., 110.),
            row("Wrong line", 70., 177.),
            line(
                "プ ロ ロ ー グ",
                vec![
                    word("プロ", 64., 7., 55., 26.),
                    word("ローグ", 120., 8., 75., 26.),
                ],
            ),
        ];
        let slots = select_chapter_names(&rows, 5);
        assert_eq!(slots[0].name, "プロローグ");
        assert_eq!(slots[0].line_text.as_deref(), Some("プ ロ ロ ー グ"));
        assert_eq!(slots[4].name, "End Credits");
        assert!(slots[1..4].iter().all(|candidate| candidate.padded));

        let mut with_label = rows.clone();
        with_label.push(row("01. First choice", 70., 300.));
        assert_eq!(select_chapter_names(&with_label, 5)[0].name, "First choice");
    }

    #[test]
    fn numbered_slots_keep_missing_labels_padded_without_shifting() {
        // 编号 3 缺失：第 4 章必须留在 slot 3（不能因缺号被挤到 slot 2）。
        let lines = vec![
            line(
                "1  Opening",
                vec![
                    word("1", 100.0, 100.0, 20.0, 30.0),
                    word("Opening", 150.0, 100.0, 120.0, 30.0),
                ],
            ),
            line(
                "2  Journey",
                vec![
                    word("2", 100.0, 200.0, 20.0, 30.0),
                    word("Journey", 150.0, 200.0, 120.0, 30.0),
                ],
            ),
            line(
                "4  Finale",
                vec![
                    word("4", 100.0, 300.0, 20.0, 30.0),
                    word("Finale", 150.0, 300.0, 100.0, 30.0),
                ],
            ),
        ];
        let candidates = select_chapter_names(&lines, 4);
        let names: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.name.as_str())
            .collect();
        assert_eq!(names, vec!["Opening", "Journey", "Chapter 3", "Finale"]);
        assert_eq!(candidates[2].source, CandidateSource::Fallback);
        assert!(candidates[2].padded);
        assert_eq!(candidates[3].label, Some(4));
        assert!(!candidates[3].padded);
    }

    #[test]
    fn multi_page_numbered_labels_keep_earlier_slots_for_frontend_merge() {
        // Page 2 只识别到 7/8/9：前 6 个槽位保持 padded（供 Page 1 合并），
        // 不能把 7/8/9 压到 slot 0..2。
        let lines = vec![
            line(
                "7  Seven",
                vec![
                    word("7", 100.0, 100.0, 20.0, 30.0),
                    word("Seven", 150.0, 100.0, 100.0, 30.0),
                ],
            ),
            line(
                "8  Eight",
                vec![
                    word("8", 100.0, 200.0, 20.0, 30.0),
                    word("Eight", 150.0, 200.0, 100.0, 30.0),
                ],
            ),
            line(
                "9  Nine",
                vec![
                    word("9", 100.0, 300.0, 20.0, 30.0),
                    word("Nine", 150.0, 300.0, 100.0, 30.0),
                ],
            ),
        ];
        let candidates = select_chapter_names(&lines, 10);
        assert_eq!(candidates.len(), 10);
        for (index, candidate) in candidates.iter().take(6).enumerate() {
            assert_eq!(candidate.name, format!("Chapter {}", index + 1));
            assert!(candidate.padded, "Page 2 不应填充 slot {index}");
            assert_eq!(candidate.label, None);
        }
        assert_eq!(candidates[6].name, "Seven");
        assert_eq!(candidates[6].label, Some(7));
        assert_eq!(candidates[7].name, "Eight");
        assert_eq!(candidates[7].label, Some(8));
        assert_eq!(candidates[8].name, "Nine");
        assert_eq!(candidates[8].label, Some(9));
        assert_eq!(candidates[9].name, "Chapter 10");
        assert!(candidates[9].padded);
    }

    #[test]
    fn same_ocr_line_can_hold_two_numbered_chapters() {
        let lines = vec![line(
            "1 Opening 2 The Journey",
            vec![
                word("1", 100.0, 100.0, 20.0, 30.0),
                word("Opening", 150.0, 100.0, 100.0, 30.0),
                word("2", 400.0, 100.0, 20.0, 30.0),
                word("The", 450.0, 100.0, 50.0, 30.0),
                word("Journey", 505.0, 100.0, 100.0, 30.0),
            ],
        )];
        let candidates = select_chapter_names(&lines, 2);
        assert_eq!(candidates[0].name, "Opening");
        assert_eq!(candidates[1].name, "The Journey");
    }

    #[test]
    fn single_token_label_and_name_is_split_from_line_text() {
        let lines = vec![line(
            "1.Opening",
            vec![word("1.Opening", 100.0, 100.0, 150.0, 30.0)],
        )];
        let candidates = select_chapter_names(&lines, 1);
        assert_eq!(candidates[0].name, "Opening");
        assert_eq!(candidates[0].source, CandidateSource::NumberLabel);
    }

    #[test]
    fn ui_text_filter_is_exact_and_keeps_real_titles() {
        assert!(is_ui_text("Back"));
        assert!(is_ui_text("Play"));
        assert!(is_ui_text("Setup"));
        assert!(is_ui_text("Top Menu"));
        assert!(is_ui_text("Special Features"));
        assert!(!is_ui_text("Play Me"));
        assert!(!is_ui_text("The Setup"));
        assert!(!is_ui_text("Back to the Future"));

        let lines = vec![
            line("Play", vec![word("Play", 900.0, 640.0, 80.0, 30.0)]),
            line("Setup", vec![word("Setup", 1050.0, 640.0, 80.0, 30.0)]),
            line(
                "Play Me",
                vec![
                    word("Play", 100.0, 200.0, 60.0, 30.0),
                    word("Me", 165.0, 200.0, 40.0, 30.0),
                ],
            ),
        ];
        let candidates = select_chapter_names(&lines, 2);
        assert_eq!(candidates[0].name, "Play Me");
        assert!(candidates[1].padded);
    }

    #[test]
    fn fallback_selects_non_ui_lines_in_vertical_order() {
        let lines = vec![
            line("Opening", vec![word("Opening", 100.0, 300.0, 120.0, 30.0)]),
            line(
                "Special Features",
                vec![word("Special", 900.0, 700.0, 80.0, 30.0)],
            ),
            line("The Journey", vec![word("The", 100.0, 100.0, 50.0, 30.0)]),
            line("City Lights", vec![word("City", 100.0, 200.0, 60.0, 30.0)]),
        ];
        let candidates = select_chapter_names(&lines, 3);
        let names: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.name.as_str())
            .collect();
        assert_eq!(names, vec!["The Journey", "City Lights", "Opening"]);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.source == CandidateSource::OcrLine)
        );
    }

    #[test]
    fn cjk_words_are_joined_without_spaces() {
        let lines = vec![
            line(
                "1",
                vec![
                    word("1", 100.0, 100.0, 20.0, 30.0),
                    word("序", 150.0, 100.0, 30.0, 30.0),
                    word("曲", 185.0, 100.0, 30.0, 30.0),
                ],
            ),
            line(
                "2",
                vec![
                    word("2", 100.0, 200.0, 20.0, 30.0),
                    word("旅", 150.0, 200.0, 30.0, 30.0),
                    word("の", 185.0, 200.0, 30.0, 30.0),
                    word("始", 220.0, 200.0, 30.0, 30.0),
                    word("まり", 255.0, 200.0, 60.0, 30.0),
                ],
            ),
        ];
        let candidates = select_chapter_names(&lines, 2);
        assert_eq!(candidates[0].name, "序曲");
        assert_eq!(candidates[1].name, "旅の始まり");
    }

    #[test]
    fn cjk_ui_text_is_filtered_and_cjk_spaces_are_collapsed() {
        // CJK OCR 会在字间插空格：UI 过滤要去空格后精确匹配。
        assert!(is_ui_text("返 回"));
        assert!(is_ui_text("返 回主菜单"));
        assert!(is_ui_text("メイン メニュー"));
        assert!(is_ui_text("再生"));
        assert!(!is_ui_text("序 曲"));
        assert_eq!(normalize_name("序 曲"), "序曲");
        assert_eq!(normalize_name("旅 の 始 ま り"), "旅の始まり");

        let lines = vec![
            line(
                "1 序 曲",
                vec![
                    word("1", 100.0, 100.0, 20.0, 30.0),
                    word("序", 150.0, 100.0, 30.0, 30.0),
                    word("曲", 185.0, 100.0, 30.0, 30.0),
                ],
            ),
            line(
                "2 旅 程",
                vec![
                    word("2", 100.0, 200.0, 20.0, 30.0),
                    word("旅", 150.0, 200.0, 30.0, 30.0),
                    word("程", 185.0, 200.0, 30.0, 30.0),
                ],
            ),
            line(
                "返 回",
                vec![
                    word("返", 900.0, 640.0, 30.0, 30.0),
                    word("回", 935.0, 640.0, 30.0, 30.0),
                ],
            ),
        ];
        let candidates = select_chapter_names(&lines, 2);
        let names: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.name.as_str())
            .collect();
        assert_eq!(names, vec!["序曲", "旅程"]);
    }

    #[test]
    fn empty_or_garbage_lines_are_padded() {
        let lines = vec![
            line("", vec![]),
            line("123", vec![word("123", 0.0, 0.0, 10.0, 10.0)]),
            line("...", vec![word("...", 0.0, 50.0, 10.0, 10.0)]),
        ];
        let candidates = select_chapter_names(&lines, 2);
        assert!(candidates.iter().all(|candidate| candidate.padded));
        assert_eq!(candidates[0].name, "Chapter 1");
        assert_eq!(candidates[1].name, "Chapter 2");
    }

    #[test]
    fn count_zero_and_count_larger_than_lines() {
        assert!(select_chapter_names(&[], 0).is_empty());
        let lines = vec![line(
            "Opening",
            vec![word("Opening", 0.0, 0.0, 100.0, 30.0)],
        )];
        let candidates = select_chapter_names(&lines, 5);
        assert_eq!(candidates.len(), 5);
        assert_eq!(candidates[4].name, "Chapter 5");
    }

    #[test]
    fn materialize_script_writes_and_repairs_embedded_script() {
        let root = TempDir::new("ocr-script");
        let path = materialize_embedded_script(root.path()).unwrap();
        assert!(path.is_file());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            EMBEDDED_OCR_SCRIPT.as_bytes()
        );
        // 内容被破坏 → 重新落盘。
        std::fs::write(&path, b"broken").unwrap();
        let repaired = materialize_embedded_script(root.path()).unwrap();
        assert_eq!(
            std::fs::read(&repaired).unwrap(),
            EMBEDDED_OCR_SCRIPT.as_bytes()
        );
    }

    #[test]
    fn resolve_script_override_must_exist() {
        let root = TempDir::new("ocr-script-override");
        let env = OcrEnv {
            script_override: Some(root.path().join("missing.ps1")),
            ..OcrEnv::for_test(Some(root.path().to_path_buf()))
        };
        assert!(
            resolve_script(&env)
                .unwrap_err()
                .starts_with("[OCR_SCRIPT_NOT_FOUND]")
        );
    }

    struct FakeOcrRunner {
        output: Result<CommandOutput, (std::io::ErrorKind, &'static str)>,
        response: Option<String>,
        recorded_args: Mutex<Vec<String>>,
    }

    impl FakeOcrRunner {
        fn ok(response: &str) -> Self {
            Self {
                output: Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                }),
                response: Some(response.to_string()),
                recorded_args: Mutex::new(Vec::new()),
            }
        }

        fn failing(kind: std::io::ErrorKind, error: &'static str) -> Self {
            Self {
                output: Err((kind, error)),
                response: None,
                recorded_args: Mutex::new(Vec::new()),
            }
        }

        fn output_path(&self) -> Option<PathBuf> {
            let args = self.recorded_args.lock().unwrap();
            let index = args.iter().position(|arg| arg == "-OutputPath")?;
            args.get(index + 1).map(PathBuf::from)
        }
    }

    impl CommandRunner for FakeOcrRunner {
        fn run_version(
            &self,
            _exe: &Path,
            args: &[&str],
            _timeout: std::time::Duration,
        ) -> std::io::Result<CommandOutput> {
            *self.recorded_args.lock().unwrap() = args.iter().map(|arg| arg.to_string()).collect();
            if let Some(response) = self.response.as_ref() {
                let path = self.output_path().expect("args must contain -OutputPath");
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::write(&path, response).unwrap();
            }
            self.output
                .clone()
                .map_err(|(kind, message)| std::io::Error::new(kind, message))
        }
    }

    fn fake_env(root: &TempDir) -> OcrEnv {
        let powershell = root.write("powershell.exe", b"stub");
        let script = root.write("win-ocr.ps1", b"stub");
        OcrEnv {
            powershell_override: Some(powershell),
            powershell_candidates: Vec::new(),
            script_override: Some(script),
            cache_dir: Some(root.path().join("cache")),
        }
    }

    #[test]
    fn ocr_process_parses_json_and_cleans_temp_file() {
        let root = TempDir::new("ocr-run");
        let image = root.write("menu.png", b"stub");
        let env = fake_env(&root);
        let response = r#"{"ok":true,"language":"ja","width":1920,"height":1080,"lines":[{"text":"1 序曲","words":[{"text":"1","x":10.5,"y":20,"width":18,"height":24},{"text":"序曲","x":40,"y":20,"width":60,"height":24}]}]}"#;
        let runner = FakeOcrRunner::ok(response);
        let result = ocr_chapter_names(image.to_str().unwrap(), 2, Some("ja"), &env, &runner)
            .expect("ocr ok");
        assert_eq!(result.0.language, "ja");
        assert_eq!(result.0.width, 1920);
        assert_eq!(result.0.lines.len(), 1);
        assert_eq!(result.1.len(), 2);
        assert_eq!(result.1[0].name, "序曲");
        assert!(result.1[1].padded);
        // 临时 JSON 已清理。
        let args = runner.recorded_args.lock().unwrap().clone();
        let output = args
            .iter()
            .position(|arg| arg == "-OutputPath")
            .map(|index| PathBuf::from(&args[index + 1]))
            .unwrap();
        assert!(
            !output.exists(),
            "OCR 临时结果应被清理：{}",
            output.display()
        );
        // 语言标签按规范化值传入脚本。
        let language = args
            .iter()
            .position(|arg| arg == "-LanguageTag")
            .map(|index| args[index + 1].as_str())
            .unwrap();
        assert_eq!(language, "ja");
    }

    #[test]
    fn ocr_process_maps_script_error_codes() {
        let root = TempDir::new("ocr-error");
        let image = root.write("menu.png", b"stub");
        let env = fake_env(&root);
        let response = r#"{"ok":false,"code":"OCR_LANGUAGE_UNAVAILABLE","message":"not installed","available":["en-US","ja"]}"#;
        let error = ocr_chapter_names(
            image.to_str().unwrap(),
            2,
            Some("zh-Hans-CN"),
            &env,
            &FakeOcrRunner::ok(response),
        )
        .unwrap_err();
        assert!(
            error.starts_with("[OCR_LANGUAGE_UNAVAILABLE]"),
            "got: {error}"
        );
        assert!(error.contains("en-US / ja"), "got: {error}");
    }

    #[test]
    fn ocr_process_reports_missing_output_and_timeout() {
        let root = TempDir::new("ocr-missing-output");
        let image = root.write("menu.png", b"stub");
        let env = fake_env(&root);
        let runner = FakeOcrRunner {
            output: Ok(CommandOutput {
                status_code: Some(1),
                stdout: String::new(),
                stderr: "boom".to_string(),
            }),
            response: None,
            recorded_args: Mutex::new(Vec::new()),
        };
        let error = ocr_chapter_names(image.to_str().unwrap(), 1, None, &env, &runner).unwrap_err();
        assert!(error.starts_with("[OCR_PROCESS_FAILED]"), "got: {error}");
        assert!(error.contains("boom"), "got: {error}");

        for (kind, message, expected) in [
            (
                std::io::ErrorKind::TimedOut,
                "deadline elapsed",
                "[OCR_TIMEOUT]",
            ),
            (
                std::io::ErrorKind::NotFound,
                "D:/超时/powershell.exe",
                "[OCR_PROCESS_FAILED]",
            ),
        ] {
            let runner = FakeOcrRunner::failing(kind, message);
            let error =
                ocr_chapter_names(image.to_str().unwrap(), 1, None, &env, &runner).unwrap_err();
            assert!(error.starts_with(expected), "{error}");
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn ocr_validates_before_spawning_process() {
        let root = TempDir::new("ocr-prevalidate");
        let env = fake_env(&root);
        let runner = FakeOcrRunner::ok("{}");
        let error = ocr_chapter_names("relative.png", 2, None, &env, &runner).unwrap_err();
        assert!(error.starts_with("[OCR_INPUT_INVALID]"), "got: {error}");
        assert!(
            runner.recorded_args.lock().unwrap().is_empty(),
            "不应启动进程"
        );
    }

    /// 真实 Windows OCR 集成（默认 ignore；设置 `BLUSHIFT_OCR_INTEGRATION=1` 后运行）：
    /// 用本机 `en-US` 语言包识别一张合成 PNG，验证脚本接线/JSON/编码/坐标。
    #[test]
    #[ignore = "需要真实 Windows OCR 语言包与 powershell.exe；默认不随测试运行"]
    fn real_windows_ocr_integration_when_enabled() {
        if std::env::var("BLUSHIFT_OCR_INTEGRATION").ok().as_deref() != Some("1") {
            eprintln!("跳过：未设置 BLUSHIFT_OCR_INTEGRATION=1");
            return;
        }
        let root = TempDir::new("ocr-live");
        let image = root.path().join("menu.png");
        // 用 GDI+ 画一张极简菜单图（不依赖仓库二进制夹具）。
        let script = root.path().join("draw.ps1");
        std::fs::write(
            &script,
            r#"param([string]$Path)
$ErrorActionPreference = 'Stop'
try {
  Add-Type -AssemblyName System.Drawing
  $bmp = New-Object System.Drawing.Bitmap(640,360)
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.Clear([System.Drawing.Color]::FromArgb(8,10,16))
  $font = New-Object System.Drawing.Font('Segoe UI', 30)
  $g.DrawString('1 Opening', $font, [System.Drawing.Brushes]::White, 60, 60)
  $g.DrawString('2 The Journey', $font, [System.Drawing.Brushes]::White, 60, 160)
  $g.Dispose()
  $bmp.Save($Path, [System.Drawing.Imaging.ImageFormat]::Png)
  $bmp.Dispose()
  exit 0
} catch {
  [Console]::Error.WriteLine($_.Exception.ToString())
  exit 1
}
"#,
        )
        .unwrap();
        let powershell = resolve_powershell(&OcrEnv::from_process()).expect("powershell");
        let output = std::process::Command::new(&powershell)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg("-Path")
            .arg(&image)
            .output()
            .expect("run draw script");
        assert!(
            output.status.success(),
            "绘制测试图失败：stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let image_bytes = std::fs::read(&image).expect("读取测试图");
        assert!(
            image_bytes.len() > 100 && image_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "测试图不是有效 PNG（{} 字节）",
            image_bytes.len()
        );
        let env = OcrEnv {
            cache_dir: Some(root.path().join("cache")),
            ..OcrEnv::from_process()
        };
        let runner = crate::deps::smoke::SystemCommandRunner;
        let (result, candidates, warnings) =
            ocr_chapter_names(image.to_str().unwrap(), 2, Some("en-US"), &env, &runner)
                .expect("real OCR");
        eprintln!(
            "OCR lines={} size={}x{} candidates={:?} warnings={:?}",
            result.lines.len(),
            result.width,
            result.height,
            candidates,
            warnings
        );
        assert!(!result.lines.is_empty(), "真实 OCR 应识别出文本");
        assert!(candidates[0].name.contains("Opening"));
    }
}
