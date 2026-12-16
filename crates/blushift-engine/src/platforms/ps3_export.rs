//! PS3 游戏文件**导出**（解密 ISO → `PS3_GAME` 树；或已解密目录 → 复制）。
//!
//! 边界：
//! - 只读源（UDF / ISO9660 镜像或目录），只写用户指定的新目录或空目录；
//! - 输出目录非空/位于源内 → 拒绝；文件用 `create_new` 创建，**绝不覆盖**已有文件；
//! - UDF/目录中的名称逐一做路径安全校验（拒绝 `..`、分隔符、NUL、Windows 保留名等）；
//! - 只导出 `PS3_GAME/**` 与根目录 `PS3_DISC.SFB`；不复制 `PS3_UPDATE` 等非游戏内容；
//! - 按原样复制 `EBOOT.BIN`；
//! - 不写注册表、不联网。

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use super::ps3::{MAX_SFO_BYTES, PS3_SECTOR_SIZE, Ps3Sfo, normalize_title_id};
use super::ps3_image::{self, Entry, GameImage, MAX_ENTRIES};

/// 单次导出最多文件数（防御异常镜像/目录导致的无限树）。
const MAX_EXPORT_FILES: u64 = MAX_ENTRIES as u64;
/// 目录递归深度上限。
const MAX_EXPORT_DEPTH: usize = 32;
/// 复制缓冲区（1 MiB）。
const COPY_BUFFER_BYTES: usize = 1024 * 1024;
/// 导出清单文件名（写在输出目录根部，与 `PS3_GAME` 并列）。
pub const MANIFEST_FILE_NAME: &str = "ps3-export-manifest.json";

/// 导出错误（稳定错误码；不包含镜像内容/密钥）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportError {
    /// 输入/输出路径非法（不存在/非空目录/输出在源内等）。
    InvalidInput(String),
    /// 只读/写入 IO 失败。
    Io(String),
    /// 源不是受支持的 PS3 游戏镜像/目录。
    NotPs3(String),
    /// 用户取消。
    Cancelled,
    /// 源内出现不安全路径名（拒绝导出，避免路径穿越）。
    UnsafePath(String),
}

impl ExportError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "PS3_EXPORT_INVALID_INPUT",
            Self::Io(_) => "PS3_EXPORT_IO",
            Self::NotPs3(_) => "PS3_EXPORT_NOT_PS3_UDF",
            Self::Cancelled => "PS3_EXPORT_CANCELLED",
            Self::UnsafePath(_) => "PS3_EXPORT_UNSAFE_PATH",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::InvalidInput(message) | Self::Io(message) | Self::NotPs3(message) => {
                message.clone()
            }
            Self::Cancelled => {
                "已取消；已导出的文件保留在输出目录（不会删除已完成文件）。".to_string()
            }
            Self::UnsafePath(name) => {
                format!("路径不安全，已停止导出：{name:?}")
            }
        }
    }

    pub fn to_user_message(&self) -> String {
        format!("[{}] {}", self.code(), self.message())
    }
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.to_user_message())
    }
}

impl std::error::Error for ExportError {}

/// 导出进度（命令层转 Tauri 事件；不含绝对路径）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportProgress {
    pub files: u64,
    pub processed_bytes: u64,
}

/// 导出的单个文件（清单用；相对路径统一用 `/`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedFile {
    pub relative_path: String,
    pub size_bytes: u64,
}

/// 导出结果（UI 展示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportReport {
    pub source_path: String,
    pub output_dir: String,
    /// `iso` / `directory`。
    pub source_kind: String,
    pub title_id: Option<String>,
    pub files: u64,
    pub total_bytes: u64,
    pub manifest_path: String,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
}

/// 导出清单（`ps3-export-manifest.json`），含来源和文件元数据，不记录解密密钥。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportManifest {
    schema_version: u32,
    exported_at_unix: u64,
    source_path: String,
    source_kind: String,
    title_id: Option<String>,
    total_files: u64,
    total_bytes: u64,
    files: Vec<ExportedFile>,
    warnings: Vec<String>,
    disclaimer: String,
}

const DISCLAIMER: &str = "清单包含来源路径和文件名，不记录解密密钥。分享前请检查个人信息。";

/// 导出 PS3 游戏文件（ISO 或目录 → 输出目录；不覆盖、可取消）。
pub fn export_ps3(
    source: &Path,
    output_dir: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(ExportProgress),
) -> Result<ExportReport, ExportError> {
    let started = Instant::now();
    let source_metadata = std::fs::symlink_metadata(source).map_err(|error| {
        ExportError::InvalidInput(format!(
            "导出源不存在或不可访问（{}）：{error}",
            source.display()
        ))
    })?;
    if is_link(&source_metadata) {
        return Err(ExportError::UnsafePath(source.display().to_string()));
    }
    let source_kind = if source_metadata.is_dir() {
        "directory"
    } else if source_metadata.is_file() {
        "iso"
    } else {
        return Err(ExportError::InvalidInput(
            "导出源必须是解密后的 PS3 ISO 文件或游戏目录".to_string(),
        ));
    };

    prepare_output_dir(source, output_dir, source_kind == "directory")?;

    let mut context = ExportContext {
        output_root: output_dir.to_path_buf(),
        files: Vec::new(),
        warnings: Vec::new(),
        total_bytes: 0,
        cancel,
        progress,
        last_emit: Instant::now(),
    };

    context.check_cancel()?;
    let title_id = if source_kind == "directory" {
        export_from_directory(source, &mut context)?
    } else {
        export_from_iso(source, &mut context)?
    };
    context.check_cancel()?;
    if !context.has_ps3_game_param_sfo() {
        return Err(ExportError::NotPs3(
            "导出结果中缺少 PS3_GAME/PARAM.SFO：源可能不是受支持的 PS3 游戏镜像/目录".to_string(),
        ));
    }

    let manifest_path = context.output_root.join(MANIFEST_FILE_NAME);
    let manifest = ExportManifest {
        schema_version: 1,
        exported_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0),
        source_path: source.display().to_string(),
        source_kind: source_kind.to_string(),
        title_id: title_id.clone(),
        total_files: context.files.len() as u64,
        total_bytes: context.total_bytes,
        files: context.files.clone(),
        warnings: context.warnings.clone(),
        disclaimer: DISCLAIMER.to_string(),
    };
    let mut json = serde_json::to_string_pretty(&manifest)
        .map_err(|error| ExportError::Io(format!("导出清单序列化失败：{error}")))?;
    json.push('\n');
    File::create_new(&manifest_path)
        .and_then(|mut file| file.write_all(json.as_bytes()))
        .map_err(|error| ExportError::Io(format!("写入导出清单失败：{error}")))?;

    Ok(ExportReport {
        source_path: source.display().to_string(),
        output_dir: output_dir.display().to_string(),
        source_kind: source_kind.to_string(),
        title_id,
        files: context.files.len() as u64,
        total_bytes: context.total_bytes,
        manifest_path: manifest_path.display().to_string(),
        warnings: context.warnings,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// 校验/准备输出目录：必须为空（或不存在）；不能位于源目录内。
fn prepare_output_dir(
    source: &Path,
    output_dir: &Path,
    source_is_directory: bool,
) -> Result<(), ExportError> {
    if !output_dir.is_absolute()
        || !super::local_path_syntax(output_dir)
        || output_dir
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return Err(ExportError::InvalidInput(
            "导出目录必须是本机绝对路径，不能包含 ..".to_string(),
        ));
    }
    // 先检查已有的父目录，拒绝在只读源中创建任何子目录。
    let read_error = |error| ExportError::Io(format!("读取输出目录失败：{error}"));
    let mut existing = output_dir;
    let metadata = loop {
        match existing.symlink_metadata() {
            Ok(metadata) => break metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or_else(|| read_error(error))?;
            }
            Err(error) => return Err(read_error(error)),
        }
    };
    if is_link(&metadata) {
        return Err(ExportError::UnsafePath(existing.display().to_string()));
    }
    if !metadata.is_dir() {
        return Err(ExportError::InvalidInput("导出路径不是目录".to_string()));
    }
    if source_is_directory
        && existing.canonicalize().map_err(read_error)?.starts_with(
            source
                .canonicalize()
                .map_err(|error| ExportError::Io(format!("解析源目录失败：{error}")))?,
        )
    {
        return Err(ExportError::InvalidInput(
            "导出目录不能位于来源目录内".to_string(),
        ));
    }
    if existing != output_dir {
        std::fs::create_dir_all(output_dir)
            .map_err(|error| ExportError::Io(format!("创建输出目录失败：{error}")))?;
        if is_link(&output_dir.symlink_metadata().map_err(read_error)?) {
            return Err(ExportError::UnsafePath(output_dir.display().to_string()));
        }
    }
    if std::fs::read_dir(output_dir)
        .map_err(read_error)?
        .next()
        .is_some()
    {
        return Err(ExportError::InvalidInput(
            "请选择空目录或新建目录，避免覆盖已有文件".to_string(),
        ));
    }
    Ok(())
}

struct ExportContext<'a> {
    output_root: PathBuf,
    files: Vec<ExportedFile>,
    warnings: Vec<String>,
    total_bytes: u64,
    cancel: &'a AtomicBool,
    progress: &'a mut dyn FnMut(ExportProgress),
    last_emit: Instant,
}

impl ExportContext<'_> {
    fn check_cancel(&self) -> Result<(), ExportError> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(ExportError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn has_ps3_game_param_sfo(&self) -> bool {
        self.files.iter().any(|file| {
            file.relative_path
                .eq_ignore_ascii_case("PS3_GAME/PARAM.SFO")
        })
    }

    fn register_file(&mut self, relative: String, size_bytes: u64) {
        self.files.push(ExportedFile {
            relative_path: relative,
            size_bytes,
        });
        self.total_bytes = self.total_bytes.saturating_add(size_bytes);
    }

    fn emit_progress(&mut self, force: bool) {
        if force || self.last_emit.elapsed().as_millis() >= 200 {
            self.last_emit = Instant::now();
            (self.progress)(ExportProgress {
                files: self.files.len() as u64,
                processed_bytes: self.total_bytes,
            });
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 目录源导出
// ─────────────────────────────────────────────────────────────────────────────

fn export_from_directory(
    source: &Path,
    context: &mut ExportContext<'_>,
) -> Result<Option<String>, ExportError> {
    let (game_dir, root) = locate_game_directory(source)?;
    let sfo = validate_local_game(&game_dir)?;
    if let Some(title) = sfo.title {
        context.warnings.push(format!("PARAM.SFO TITLE：{title}"));
    }
    copy_local_tree(&game_dir, Path::new("PS3_GAME"), context, 0)?;
    // 根目录 SFB 一并导出（如存在）；不复制 PS3_UPDATE / PS3_CONTENT 等。
    let sfb = root.join("PS3_DISC.SFB");
    match sfb.symlink_metadata() {
        Ok(_) => copy_local_file(&sfb, Path::new("PS3_DISC.SFB"), context)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ExportError::Io(format!(
                "读取 PS3_DISC.SFB 信息失败：{error}"
            )));
        }
    }
    context.emit_progress(true);
    Ok(sfo.title_id)
}

fn locate_game_directory(source: &Path) -> Result<(PathBuf, PathBuf), ExportError> {
    let nested = source.join("PS3_GAME");
    if nested
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir() && !is_link(&metadata))
    {
        return Ok((nested, source.to_path_buf()));
    }
    let is_game_folder = source
        .file_name()
        .map(|name| name.eq_ignore_ascii_case("PS3_GAME"))
        .unwrap_or(false);
    if is_game_folder && source.join("PARAM.SFO").is_file() {
        let root = source
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| source.to_path_buf());
        return Ok((source.to_path_buf(), root));
    }
    if directory_title(source).is_some() && source.join("PARAM.SFO").is_file() {
        return Ok((source.to_path_buf(), source.to_path_buf()));
    }
    Err(ExportError::NotPs3(
        "请指定光盘根目录、PS3_GAME 或以 TITLE_ID 命名的安装目录".to_string(),
    ))
}

fn directory_title(path: &Path) -> Option<String> {
    normalize_title_id(path.file_name()?.to_str()?)
}

fn copy_local_tree(
    source_dir: &Path,
    relative_dir: &Path,
    context: &mut ExportContext<'_>,
    depth: usize,
) -> Result<(), ExportError> {
    if depth > MAX_EXPORT_DEPTH {
        return Err(ExportError::InvalidInput(format!(
            "目录层级超过 {MAX_EXPORT_DEPTH} 层上限"
        )));
    }
    let mut entries: Vec<std::fs::DirEntry> = std::fs::read_dir(source_dir)
        .map_err(|error| ExportError::Io(format!("读取目录失败：{error}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| ExportError::Io(format!("读取目录项失败：{error}")))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        context.check_cancel()?;
        if context.files.len() as u64 >= MAX_EXPORT_FILES {
            return Err(ExportError::InvalidInput(format!(
                "文件数超过 {MAX_EXPORT_FILES} 上限（异常目录？）"
            )));
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| ExportError::UnsafePath("名称编码无效".into()))?;
        let safe_name = sanitize_entry_name(&name).map_err(ExportError::UnsafePath)?;
        let relative = relative_dir.join(&safe_name);
        let metadata = std::fs::symlink_metadata(entry.path())
            .map_err(|error| ExportError::Io(format!("读取目录项元数据失败：{error}")))?;
        if is_link(&metadata) {
            return Err(ExportError::UnsafePath(relative.display().to_string()));
        }
        if metadata.is_dir() {
            let target = context.output_root.join(&relative);
            std::fs::create_dir_all(&target)
                .map_err(|error| ExportError::Io(format!("创建导出目录失败：{error}")))?;
            copy_local_tree(&entry.path(), &relative, context, depth + 1)?;
        } else if metadata.is_file() {
            copy_local_file(&entry.path(), &relative, context)?;
        } else {
            return Err(ExportError::UnsafePath(relative.display().to_string()));
        }
    }
    Ok(())
}

fn copy_local_file(
    source: &Path,
    relative: &Path,
    context: &mut ExportContext<'_>,
) -> Result<(), ExportError> {
    let (mut reader, size) = open_regular_file(source)?;
    copy_file(&mut reader, size, relative, context)
}

fn is_link(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn open_regular_file(path: &Path) -> Result<(File, u64), ExportError> {
    let metadata = path
        .symlink_metadata()
        .map_err(|error| ExportError::NotPs3(format!("读取源文件信息失败：{error}")))?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(ExportError::UnsafePath(path.display().to_string()));
    }
    let file =
        File::open(path).map_err(|error| ExportError::Io(format!("打开源文件失败：{error}")))?;
    Ok((file, metadata.len()))
}

fn validate_local_game(game: &Path) -> Result<Ps3Sfo, ExportError> {
    let (mut file, size) = open_regular_file(&game.join("PARAM.SFO"))?;
    if !(20..=MAX_SFO_BYTES).contains(&size) {
        return Err(ExportError::NotPs3("PARAM.SFO 文件大小无效".into()));
    }
    let mut bytes = vec![0; size as usize];
    file.read_exact(&mut bytes)
        .map_err(|error| ExportError::Io(format!("读取 PARAM.SFO 失败：{error}")))?;
    let sfo = ps3_image::validate_sfo(&bytes, directory_title(game).as_deref())
        .map_err(ExportError::NotPs3)?;
    let usrdir = game.join("USRDIR");
    if !usrdir
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir() && !is_link(&metadata))
    {
        return Err(ExportError::NotPs3("缺少普通 USRDIR 目录".into()));
    }
    let (mut file, size) = open_regular_file(&usrdir.join("EBOOT.BIN"))?;
    let mut header = vec![0; size.min(64) as usize];
    file.read_exact(&mut header)
        .map_err(|error| ExportError::Io(format!("读取 EBOOT.BIN 失败：{error}")))?;
    ps3_image::validate_boot(&header, size).map_err(ExportError::NotPs3)?;
    Ok(sfo)
}

fn export_from_iso(
    source: &Path,
    context: &mut ExportContext<'_>,
) -> Result<Option<String>, ExportError> {
    let image = GameImage::verified(source).map_err(ExportError::NotPs3)?;
    if let Some(title) = &image.sfo.title {
        context.warnings.push(format!("PARAM.SFO TITLE：{title}"));
    }
    let mut visited = HashSet::from([image.root_id]);
    let mut remaining = MAX_ENTRIES;
    copy_image_tree(
        &image,
        &image.game,
        Path::new("PS3_GAME"),
        context,
        &mut visited,
        &mut remaining,
        0,
    )?;
    if let Some(sfb) = &image.sfb {
        copy_image_file(&image, sfb, Path::new("PS3_DISC.SFB"), context)?;
    }
    context.emit_progress(true);
    Ok(image.sfo.title_id)
}

fn copy_image_tree(
    image: &GameImage,
    dir: &Entry,
    relative_dir: &Path,
    context: &mut ExportContext<'_>,
    visited: &mut HashSet<u64>,
    remaining: &mut usize,
    depth: usize,
) -> Result<(), ExportError> {
    context.check_cancel()?;
    if depth > MAX_EXPORT_DEPTH || !visited.insert(dir.id()) {
        return Err(ExportError::InvalidInput(
            "镜像目录层级超限或存在循环引用".into(),
        ));
    }
    let entries = image.children(dir, *remaining).map_err(ExportError::Io)?;
    *remaining -= entries.len();
    std::fs::create_dir(context.output_root.join(relative_dir))
        .map_err(|error| ExportError::Io(format!("创建导出目录失败：{error}")))?;
    for entry in entries {
        context.check_cancel()?;
        let name = sanitize_entry_name(&entry.name).map_err(ExportError::UnsafePath)?;
        let relative = relative_dir.join(name);
        if entry.directory {
            copy_image_tree(
                image,
                &entry,
                &relative,
                context,
                visited,
                remaining,
                depth + 1,
            )?;
        } else {
            copy_image_file(image, &entry, &relative, context)?;
        }
    }
    Ok(())
}

fn copy_image_file(
    image: &GameImage,
    entry: &Entry,
    relative: &Path,
    context: &mut ExportContext<'_>,
) -> Result<(), ExportError> {
    let mut file = image.open(entry).map_err(ExportError::Io)?;
    let size = file.size;
    if size > image.size.saturating_sub(context.total_bytes) {
        return Err(ExportError::InvalidInput(
            "导出总量超过镜像大小，拒绝重复引用的数据".into(),
        ));
    }
    copy_file(&mut file, size, relative, context)
}

fn copy_file(
    reader: &mut dyn Read,
    size: u64,
    relative: &Path,
    context: &mut ExportContext<'_>,
) -> Result<(), ExportError> {
    context.check_cancel()?;
    if context.files.len() as u64 >= MAX_EXPORT_FILES {
        return Err(ExportError::InvalidInput("导出文件数超限".into()));
    }
    let target = context.output_root.join(relative);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| ExportError::Io(format!("创建导出目录失败：{error}")))?;
    }
    let mut writer = File::create_new(&target)
        .map_err(|error| ExportError::Io(format!("创建导出文件失败（不覆盖已有文件）：{error}")))?;
    copy_stream(reader, &mut writer, size, context)?;
    context.register_file(path_to_manifest_string(relative), size);
    context.emit_progress(false);
    Ok(())
}

fn copy_stream(
    reader: &mut dyn Read,
    writer: &mut File,
    size: u64,
    context: &mut ExportContext<'_>,
) -> Result<(), ExportError> {
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    let mut remaining = size;
    while remaining > 0 {
        context.check_cancel()?;
        let want = usize::try_from(remaining.min(buffer.len() as u64))
            .map_err(|_| ExportError::InvalidInput("文件尺寸异常".to_string()))?;
        reader
            .read_exact(&mut buffer[..want])
            .map_err(|error| ExportError::Io(format!("读取源文件失败：{error}")))?;
        writer
            .write_all(&buffer[..want])
            .map_err(|error| ExportError::Io(format!("写入导出文件失败：{error}")))?;
        remaining -= want as u64;
    }
    writer
        .flush()
        .map_err(|error| ExportError::Io(format!("刷新导出文件失败：{error}")))
}

// ─────────────────────────────────────────────────────────────────────────────
// 路径安全 / 清单辅助
// ─────────────────────────────────────────────────────────────────────────────

/// 校验单个文件名/目录名（UDF 名称与本地名称都当不可信输入）。
///
/// 拒绝：空名、`.`/`..`、路径分隔符、NUL、控制字符、Windows 保留字符
/// `<>:"|?*`、结尾点/空格、Windows 设备保留名（CON/PRN/AUX/NUL/COM1..9/LPT1..9）。
pub fn sanitize_entry_name(name: &str) -> Result<String, String> {
    if name.is_empty() {
        return Err("空名称".to_string());
    }
    if name == "." || name == ".." {
        return Err("名称不能是 . 或 ..".to_string());
    }
    if name.contains(['/', '\\', '\0']) {
        return Err("名称含路径分隔符或 NUL".to_string());
    }
    if name.chars().any(|character| character.is_control()) {
        return Err("名称含控制字符".to_string());
    }
    if name.chars().any(|character| "<>:\"|?*".contains(character)) {
        return Err("名称含 Windows 保留字符 <>:\"|?*".to_string());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("名称以点/空格结尾".to_string());
    }
    if name.chars().count() > 255 {
        return Err("名称超过 255 个字符".to_string());
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&stem.as_str())
        || matches!(
            stem.as_str(),
            "CONIN$" | "CONOUT$" | "COM¹" | "COM²" | "COM³" | "LPT¹" | "LPT²" | "LPT³"
        )
    {
        return Err("名称是 Windows 设备保留名".to_string());
    }
    Ok(name.to_string())
}

fn path_to_manifest_string(relative: &Path) -> String {
    relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => Some(value.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// 供命令层复用：校验源是受支持的 PS3 导出源（不写盘）。
pub fn precheck_export_source(source: &Path) -> Result<&'static str, ExportError> {
    let metadata = std::fs::symlink_metadata(source).map_err(|error| {
        ExportError::InvalidInput(format!(
            "导出源不存在或不可访问（{}）：{error}",
            source.display()
        ))
    })?;
    if is_link(&metadata) {
        return Err(ExportError::UnsafePath(source.display().to_string()));
    }
    if metadata.is_dir() {
        let (game, _) = locate_game_directory(source)?;
        validate_local_game(&game)?;
        return Ok("directory");
    }
    if metadata.is_file() {
        if metadata.len() < 2 * u64::from(PS3_SECTOR_SIZE) {
            return Err(ExportError::NotPs3("文件太小，不是 PS3 ISO".to_string()));
        }
        super::ps3_decrypt::validate_decrypted_iso(source).map_err(|summary| {
            ExportError::NotPs3(format!(
                "ISO 校验失败（需要已解密且含 PS3_GAME/PARAM.SFO 的镜像）：{summary}"
            ))
        })?;
        return Ok("iso");
    }
    Err(ExportError::InvalidInput(
        "导出源必须是文件或目录".to_string(),
    ))
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试使用合成 UDF ISO 和临时目录。
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platforms::test_fixtures::build_synthetic_ps3_udf_iso;
    use crate::platforms::test_support::TempDir;

    fn decrypt_fixture(temp: &TempDir) -> PathBuf {
        let fixture = build_synthetic_ps3_udf_iso();
        let input = temp.path().join("game.iso");
        std::fs::write(&input, &fixture.image).expect("写入合成 ISO");
        let key_path = temp.path().join("disc.dkey");
        std::fs::write(&key_path, fixture.key).expect("写入合成密钥");
        let key = crate::platforms::crypto::load_disc_key(&key_path).expect("合成密钥应可解析");
        let output = temp.path().join("game.dec.iso");
        let cancel = AtomicBool::new(false);
        let mut progress = |_progress: crate::platforms::ps3_decrypt::DecryptProgress| {};
        crate::platforms::ps3_decrypt::decrypt_iso(
            &input,
            &output,
            &key,
            true,
            &cancel,
            &mut progress,
        )
        .expect("fixture 解密应成功");
        output
    }

    #[test]
    fn desktop_decrypt_and_export_creates_the_missing_subfolder_once() {
        let temp = TempDir::new("ps3-desktop-export");
        let decrypted = decrypt_fixture(&temp);
        let output = temp.path().join("exported");
        let runtime = crate::runtime::EngineRuntime::new();
        let run = |path: &Path, confirmed| {
            crate::platforms::ps3_export_game(
                &runtime,
                "desktop-export".into(),
                decrypted.display().to_string(),
                path.display().to_string(),
                confirmed,
            )
        };
        assert!(
            run(&output, false)
                .unwrap_err()
                .starts_with("[PS3_LEGAL_CONFIRM_REQUIRED]")
        );
        assert!(!output.exists());
        let report = run(&output, true).expect("桌面端自动创建 exported 子目录");
        assert_eq!(report.title_id.as_deref(), Some("BCES-01584"));
        let sfo = output.join("PS3_GAME/PARAM.SFO");
        assert_eq!(
            std::fs::read(&sfo).unwrap(),
            build_synthetic_ps3_udf_iso().param_sfo
        );
        std::fs::write(&sfo, b"keep").unwrap();
        assert!(
            run(&output, true)
                .unwrap_err()
                .starts_with("[PS3_EXPORT_INVALID_INPUT]")
        );
        assert_eq!(std::fs::read(&sfo).unwrap(), b"keep");
        let empty = temp.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(run(&empty, true).is_ok());
        assert!(empty.join(MANIFEST_FILE_NAME).is_file());
    }

    #[test]
    fn desktop_export_prechecks_the_source_before_creating_directories() {
        let temp = TempDir::new("ps3-desktop-invalid");
        let output = temp.path().join("new/exported");
        let source = temp.path().join("invalid.iso");
        std::fs::write(&source, b"invalid").unwrap();
        let result = crate::platforms::ps3_export_game(
            &crate::runtime::EngineRuntime::new(),
            "invalid-export".into(),
            source.display().to_string(),
            output.display().to_string(),
            true,
        );
        assert!(result.unwrap_err().starts_with("[PS3_EXPORT_NOT_PS3_UDF]"));
        assert!(!temp.path().join("new").exists());
    }

    #[test]
    fn decrypt_then_export_iso_copies_game_tree_and_manifest() {
        let temp = TempDir::new("ps3-export-iso");
        let decrypted = decrypt_fixture(&temp);
        let output_dir = temp.path().join("exported");
        let cancel = AtomicBool::new(false);
        let progress_calls = std::cell::Cell::new(0u32);
        let mut progress = |_progress: ExportProgress| progress_calls.set(progress_calls.get() + 1);
        let report =
            export_ps3(&decrypted, &output_dir, &cancel, &mut progress).expect("解密 ISO 应可导出");
        assert!(progress_calls.get() > 0, "应有进度回调");
        assert_eq!(report.source_kind, "iso");
        assert_eq!(report.title_id.as_deref(), Some("BCES-01584"));
        assert!(report.files >= 4, "至少 PARAM.SFO/ICON0/EBOOT/SFB");

        let fixture = build_synthetic_ps3_udf_iso();
        assert_eq!(
            std::fs::read(output_dir.join("PS3_GAME").join("PARAM.SFO"))
                .expect("读取导出的 PARAM.SFO"),
            fixture.param_sfo
        );
        assert_eq!(
            std::fs::read(output_dir.join("PS3_GAME").join("ICON0.PNG")).expect("读取导出的 ICON0"),
            fixture.icon0,
            "ICON0 数据跨越加密扇区，解密后必须逐字节一致"
        );
        assert_eq!(
            std::fs::read(output_dir.join("PS3_GAME").join("USRDIR").join("EBOOT.BIN"))
                .expect("读取导出的 EBOOT"),
            fixture.eboot
        );
        assert!(output_dir.join("PS3_DISC.SFB").is_file());

        let manifest_path = output_dir.join(MANIFEST_FILE_NAME);
        assert!(manifest_path.is_file(), "应写导出清单");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).expect("读取清单"))
                .expect("清单应是合法 JSON");
        assert_eq!(manifest["schemaVersion"], 1);
        assert_eq!(manifest["titleId"], "BCES-01584");
        assert_eq!(manifest["disclaimer"], DISCLAIMER);
        assert!(manifest.get("key").is_none());
        assert!(manifest.get("keyPath").is_none());
        assert!(manifest["totalFiles"].as_u64().unwrap_or(0) >= 4);
        let entries = manifest["files"].as_array().expect("files 数组");
        assert!(entries.iter().any(|entry| {
            entry["relativePath"]
                .as_str()
                .unwrap_or("")
                .eq_ignore_ascii_case("PS3_GAME/PARAM.SFO")
        }));
        assert!(
            manifest["files"]
                .as_array()
                .map(|files| {
                    !files.iter().any(|entry| {
                        entry["relativePath"]
                            .as_str()
                            .unwrap_or("")
                            .contains("EBOOT.ELF")
                    })
                })
                .unwrap_or(true),
            "不得凭空生成 EBOOT.ELF（未脱壳）"
        );

        // 输出目录非空 → 第二次导出必须拒绝，保证「不覆盖」。
        let error = export_ps3(&decrypted, &output_dir, &cancel, &mut progress)
            .expect_err("非空输出目录必须拒绝");
        assert_eq!(error.code(), "PS3_EXPORT_INVALID_INPUT");
    }

    #[test]
    fn export_from_directory_copies_ps3_game_tree() {
        let temp = TempDir::new("ps3-export-dir");
        let fixture = build_synthetic_ps3_udf_iso();
        let source_root = temp.path().join("disc");
        let game = source_root.join("PS3_GAME");
        std::fs::create_dir_all(game.join("USRDIR")).expect("创建合成目录树");
        std::fs::write(game.join("PARAM.SFO"), &fixture.param_sfo).expect("写入 SFO");
        std::fs::write(game.join("ICON0.PNG"), &fixture.icon0).expect("写入 ICON0");
        std::fs::write(game.join("USRDIR").join("EBOOT.BIN"), &fixture.eboot).expect("写入 EBOOT");
        std::fs::write(source_root.join("PS3_DISC.SFB"), b".SFB").expect("写入 SFB");
        let output_dir = temp.path().join("out");
        let cancel = AtomicBool::new(false);
        let mut progress = |_progress: ExportProgress| {};
        let report =
            export_ps3(&source_root, &output_dir, &cancel, &mut progress).expect("目录应可导出");
        assert_eq!(report.source_kind, "directory");
        assert_eq!(report.files, 4);
        assert_eq!(
            std::fs::read(output_dir.join("PS3_GAME").join("PARAM.SFO")).expect("读取导出的 SFO"),
            fixture.param_sfo
        );
        assert!(
            output_dir
                .join("PS3_GAME")
                .join("USRDIR")
                .join("EBOOT.BIN")
                .is_file()
        );
        assert!(output_dir.join(MANIFEST_FILE_NAME).is_file());
    }

    #[test]
    fn export_rejects_non_ps3_source_and_recursive_output() {
        let temp = TempDir::new("ps3-export-reject");
        let random = temp.path().join("random.iso");
        std::fs::write(&random, vec![0u8; 8 * 2048]).expect("写入非 PS3 文件");
        let output_dir = temp.path().join("out");
        let cancel = AtomicBool::new(false);
        let mut progress = |_progress: ExportProgress| {};
        let error = export_ps3(&random, &output_dir, &cancel, &mut progress)
            .expect_err("非 PS3 文件必须拒绝");
        assert_eq!(error.code(), "PS3_EXPORT_NOT_PS3_UDF");

        let source_root = temp.path().join("disc2");
        std::fs::create_dir_all(source_root.join("PS3_GAME")).expect("创建源目录");
        std::fs::write(source_root.join("PS3_GAME").join("PARAM.SFO"), b"\0PSF")
            .expect("写入占位 SFO");
        let nested_output = source_root.join("out-inside");
        let error = export_ps3(&source_root, &nested_output, &cancel, &mut progress)
            .expect_err("输出目录位于源内必须拒绝");
        assert_eq!(error.code(), "PS3_EXPORT_INVALID_INPUT");
        assert!(!nested_output.exists(), "拒绝递归导出时不应修改来源目录");
        let traversal = temp.path().join("new/../escaped");
        assert!(prepare_output_dir(&source_root, &traversal, true).is_err());
        assert!(!temp.path().join("new").exists());
        #[cfg(unix)]
        {
            let alias = temp.path().join("alias");
            std::os::unix::fs::symlink(&source_root, &alias).unwrap();
            assert!(prepare_output_dir(&source_root, &alias.join("new/exported"), true).is_err());
            assert!(!source_root.join("new").exists());
        }
    }

    #[test]
    fn export_cancel_stops_without_leaving_manifest() {
        let temp = TempDir::new("ps3-export-cancel");
        let source_root = temp.path().join("disc");
        let game = source_root.join("PS3_GAME");
        std::fs::create_dir_all(&game).expect("创建源目录");
        std::fs::write(game.join("PARAM.SFO"), b"\0PSF").expect("写入占位 SFO");
        let output_dir = temp.path().join("out");
        let cancel = AtomicBool::new(true);
        let mut progress = |_progress: ExportProgress| {};
        let error = export_ps3(&source_root, &output_dir, &cancel, &mut progress)
            .expect_err("取消应返回错误");
        assert_eq!(error.code(), "PS3_EXPORT_CANCELLED");
        assert!(
            !output_dir.join(MANIFEST_FILE_NAME).exists(),
            "取消时不应写清单"
        );
    }

    #[test]
    fn sanitize_entry_name_rejects_path_traversal_and_windows_reserved_names() {
        assert_eq!(
            sanitize_entry_name("PARAM.SFO"),
            Ok("PARAM.SFO".to_string())
        );
        assert!(sanitize_entry_name("..").is_err());
        assert!(sanitize_entry_name(".").is_err());
        assert!(sanitize_entry_name("A/B").is_err());
        assert!(sanitize_entry_name("A\\B").is_err());
        assert!(sanitize_entry_name("A\0B").is_err());
        assert!(sanitize_entry_name("CON").is_err());
        assert!(sanitize_entry_name("con.txt").is_err());
        assert!(sanitize_entry_name("LPT9").is_err());
        assert!(sanitize_entry_name("COM¹.dat").is_err());
        assert!(sanitize_entry_name("con .txt").is_err());
        assert!(sanitize_entry_name("name.").is_err());
        assert!(sanitize_entry_name("name ").is_err());
        assert!(sanitize_entry_name("bad:name").is_err());
    }
}
