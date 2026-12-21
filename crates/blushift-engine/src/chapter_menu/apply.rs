//! 章节写入 MKV：生成 Matroska chapters XML，调用 **mkvpropedit** 写入。
//!
//! 工具发现顺序与 `tools --json` 和核心章节命令一致，由 `blushift_core` 统一解析。
//!
//! 发现过程只读取目录设置、文件元数据和 Windows 注册表。找不到时返回
//! `[MKVPROPEDIT_NOT_FOUND]` 并附安装提示（MKVToolNix 官方下载页）。
//!
//! # 安全/一致性
//!
//! - 先校验 MKV 路径（绝对路径/普通文件/`.mkv` 扩展/非空）与全部章节（名称非空、
//!   无控制字符、≤120 字符、时间严格递增、≤100 小时；时长可读时校验目标 MKV 范围），
//!   **校验失败不启动 mkvpropedit、不修改目标文件**；
//! - XML 先写入应用缓存临时文件，`mkvpropedit <mkv> --chapters <xml>` 成功/失败后清理；
//! - 进程输出有界、超时强杀（复用 `blushift_core::chapter::CommandRunner`，单测注入 Mock）；
//! - 失败返回 `[MKVPROPEDIT_FAILED]` + stderr 摘要；**不伪造成功**，也不在失败后回写任何
//!   自造章节（mkvpropedit 自身对 Matroska 头的写入是它的责任边界）；
//! - 语言猜测：中文 → `chi`、日文假名 → `jpn`、拉丁字母 → `eng`、混合时写多语言标签，
//!   无法判断 → `und`（任务书要求的 chi/eng 均覆盖，日文按实际写作 jpn）；
//! - chapters XML 使用 mkvpropedit 官方元素名：`ChapterDisplay` 下是 **`ChapterString` /
//!   `ChapterLanguage`**（`ChapString`/`ChapLanguage` 是 Matroska 二进制元素名，不是 XML
//!   元素名，写错会被 v103 直接拒绝）；时间格式 `HH:MM:SS.nnnnnnnnn`（纳秒精度，内部 DTO
//!   仍为整数 ns）。已用 MKVToolNix v103 真实 `mkvpropedit` + `mkvextract chapters` 回读验证。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use blushift_core::chapter::apply as core_apply;
pub use blushift_core::chapter::apply::{
    ChapterEntry, LINUX_BIN_DIRS, MKVPROPEDIT_ENV_OVERRIDE, MKVPROPEDIT_ENV_OVERRIDE_PATH,
    MKVPROPEDIT_EXE, MKVTOOLNIX_DOWNLOAD_URL, MkvpropeditLocation, MkvpropeditSource,
    tool_search_dirs, validate_chapters,
};
use blushift_core::platform::paths::{EnvMap, OsFamily, PlatformPaths};
use blushift_core::platform::tools::{self, Tool};

use crate::deps::env::ProbeEnv;
use blushift_core::chapter::CommandRunner;

use super::split::MkvOperationGuard;
use super::{cache_dir_for_env, coded, codes};
/// mkvpropedit 超时（只改 Matroska 头，正常 < 5s；大文件/慢盘留足余量）。
pub const MKVPROPEDIT_TIMEOUT: Duration = Duration::from_secs(180);
/// MKV 路径长度上限。
pub const MAX_MKV_PATH_CHARS: usize = 4096;
/// 章节起点上限（100 小时；防坏数据写进文件）。
pub const MAX_CHAPTER_START_NS: u64 = 100 * 3600 * 1_000_000_000;

/// mkvpropedit 发现环境（可注入；单测不触碰真实安装目录）。
#[derive(Debug, Clone)]
pub struct MkvpropeditEnv {
    /// 显式覆盖（设置后必须存在）。
    pub override_path: Option<PathBuf>,
    /// 桌面端选定的目录，失效时自动查找。
    pub configured_directory: Option<PathBuf>,
    /// `%ProgramFiles%` / `%ProgramFiles(x86)%`（按顺序检查 `<dir>\MKVToolNix\mkvpropedit.exe`）。
    pub program_dirs: Vec<PathBuf>,
    /// `PATH` 目录（只查文件，不执行）。
    pub path_dirs: Vec<PathBuf>,
    /// 依赖根（按顺序检查 `<root>\mkvtoolnix\mkvpropedit.exe` 与版本子目录）。
    pub deps_roots: Vec<(PathBuf, MkvpropeditSource)>,
    /// Windows 注册表中的 MKVToolNix 安装目录（最后检查）。
    pub registry_dirs: Vec<PathBuf>,
    /// 临时 chapters XML 目录（生产=应用缓存；`None`=系统临时目录，单测不碰用户缓存）。
    pub cache_dir: Option<PathBuf>,
}

impl MkvpropeditEnv {
    /// 生产环境（包含 Windows 安装程序的注册表候选目录）。
    pub fn from_process() -> Self {
        let probe = ProbeEnv::from_process();
        let env = EnvMap::from_process();
        let paths = PlatformPaths::resolve(OsFamily::current(), &env, &probe.exe_dir);
        let snapshot = core_apply::MkvpropeditEnv::from_platform_paths(&paths, &env);
        Self {
            registry_dirs: if cfg!(all(windows, not(test))) && snapshot.override_path.is_none() {
                tools::windows_registry_install_dirs(Tool::MkvPropEdit)
            } else {
                Vec::new()
            },
            override_path: snapshot.override_path,
            configured_directory: snapshot.configured_directory,
            program_dirs: snapshot.program_dirs,
            path_dirs: snapshot.path_dirs,
            deps_roots: snapshot.deps_roots,
            cache_dir: cache_dir_for_env(&probe),
        }
    }

    /// 测试/注入用环境（不读真实环境变量；临时 XML 走系统临时目录）。
    #[cfg(test)]
    pub fn for_test(program_dirs: Vec<PathBuf>, path_dirs: Vec<PathBuf>) -> Self {
        Self {
            override_path: None,
            configured_directory: None,
            program_dirs,
            path_dirs,
            deps_roots: Vec::new(),
            registry_dirs: Vec::new(),
            cache_dir: None,
        }
    }
}

/// 定位 mkvpropedit；找不到返回结构化错误（含安装提示）。
pub fn resolve_mkvpropedit(env: &MkvpropeditEnv) -> Result<MkvpropeditLocation, String> {
    let location = core_apply::resolve_mkvpropedit(&core_apply::MkvpropeditEnv {
        override_path: env.override_path.clone(),
        configured_directory: env.configured_directory.clone(),
        program_dirs: env.program_dirs.clone(),
        path_dirs: env.path_dirs.clone(),
        deps_roots: env.deps_roots.clone(),
        registry_dirs: env.registry_dirs.clone(),
        cache_dir: env.cache_dir.clone(),
    })?;
    super::tool_directory::verify_managed(&location.path, &env.deps_roots)?;
    Ok(location)
}

// ─── 输入校验 ────────────────────────────────────────────────────────────────

/// 校验 MKV 路径：绝对路径、存在、普通文件、`.mkv` 扩展、非空。
pub fn validate_mkv_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(coded(
            codes::MKV_INPUT_INVALID,
            "MKV 路径为空：请选择要写入章节的 .mkv 文件",
        ));
    }
    if trimmed.chars().count() > MAX_MKV_PATH_CHARS {
        return Err(coded(
            codes::MKV_INPUT_INVALID,
            format!("MKV 路径过长（上限 {MAX_MKV_PATH_CHARS} 字符）"),
        ));
    }
    if trimmed
        .chars()
        .any(|ch| ch == '\0' || (ch.is_control() && ch != '\t'))
    {
        return Err(coded(
            codes::MKV_INPUT_INVALID,
            "MKV 路径包含控制字符/NUL：已拒绝",
        ));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(coded(
            codes::MKV_INPUT_INVALID,
            format!("MKV 路径必须是绝对路径：{trimmed:?}"),
        ));
    }
    let metadata = std::fs::metadata(&path).map_err(|error| {
        coded(
            codes::MKV_NOT_FOUND,
            format!("MKV 不存在或不可读（{}）：{error}", path.display()),
        )
    })?;
    if !metadata.is_file() {
        return Err(coded(
            codes::MKV_INPUT_INVALID,
            format!("MKV 路径不是普通文件：{}", path.display()),
        ));
    }
    let is_mkv = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mkv"));
    if !is_mkv {
        return Err(coded(
            codes::MKV_UNSUPPORTED,
            format!("只支持 .mkv 文件：{}", path.display()),
        ));
    }
    if metadata.len() == 0 {
        return Err(coded(
            codes::MKV_INPUT_INVALID,
            format!("MKV 文件为空：{}", path.display()),
        ));
    }
    Ok(path)
}

// ─── XML ────────────────────────────────────────────────────────────────────

/// XML 转义（`& < > " '`；控制字符已在 [`validate_chapters`] 拒绝）。
pub fn escape_xml(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn is_kana(character: char) -> bool {
    matches!(character as u32, 0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9D)
}

fn is_cjk_ideograph(character: char) -> bool {
    matches!(character as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3005..=0x3007
    )
}

fn has_latin_letter(text: &str) -> bool {
    text.chars()
        .any(|character| character.is_ascii_alphabetic())
}

/// 按章节名猜语言标签（MKV/ISO 639-2：`chi`/`eng`/`jpn`/`und`）。
///
/// 混合语言（中文名含英文副标题、日文名含英文）会返回多个标签（同一条 `ChapString`
/// 标记为多语言），供播放器按语言选择。
pub fn guess_chapter_languages(name: &str) -> Vec<&'static str> {
    let has_kana = name.chars().any(is_kana);
    let has_cjk = name.chars().any(is_cjk_ideograph);
    let has_latin = has_latin_letter(name);
    match (has_kana, has_cjk, has_latin) {
        (true, _, true) => vec!["jpn", "eng"],
        (true, _, false) => vec!["jpn"],
        (false, true, true) => vec!["chi", "eng"],
        (false, true, false) => vec!["chi"],
        (false, false, true) => vec!["eng"],
        _ => vec!["und"],
    }
}

/// 纳秒 → Matroska chapters XML 时间（`HH:MM:SS.nnnnnnnnn`，纳秒精度）。
pub fn format_chapter_time_ns(start_ns: u64) -> String {
    let total_seconds = start_ns / 1_000_000_000;
    let nanos = start_ns % 1_000_000_000;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}.{nanos:09}")
}

/// 生成 mkvpropedit 可用的 chapters XML。
///
/// Matroska chapter XML 的时间格式是 `HH:MM:SS.nnnnnnnnn`（纳秒精度；小时可省略）；
/// 内部/命令 DTO 仍保持整数纳秒，避免浮点/字符串解析歧义。
pub fn build_chapters_xml(chapters: &[ChapterEntry]) -> Result<String, String> {
    let chapters = validate_chapters(chapters)?;
    let mut xml = String::with_capacity(256 + chapters.len() * 320);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<!DOCTYPE Chapters SYSTEM \"matroskachapters.dtd\">\n");
    xml.push_str("<Chapters>\n");
    xml.push_str("  <EditionEntry>\n");
    xml.push_str("    <EditionFlagDefault>1</EditionFlagDefault>\n");
    for chapter in &chapters {
        let languages = guess_chapter_languages(&chapter.name);
        xml.push_str("    <ChapterAtom>\n");
        xml.push_str(&format!(
            "      <ChapterTimeStart>{}</ChapterTimeStart>\n",
            format_chapter_time_ns(chapter.start_ns)
        ));
        xml.push_str("      <ChapterDisplay>\n");
        xml.push_str(&format!(
            "        <ChapterString>{}</ChapterString>\n",
            escape_xml(&chapter.name)
        ));
        for language in languages {
            xml.push_str(&format!(
                "        <ChapterLanguage>{language}</ChapterLanguage>\n"
            ));
        }
        xml.push_str("      </ChapterDisplay>\n");
        xml.push_str("    </ChapterAtom>\n");
    }
    xml.push_str("  </EditionEntry>\n");
    xml.push_str("</Chapters>\n");
    Ok(xml)
}

// ─── 写入 ────────────────────────────────────────────────────────────────────

/// 写入结果（命令层转 DTO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterApplyOutcome {
    pub mkv_path: PathBuf,
    pub tool_path: PathBuf,
    pub tool_source: MkvpropeditSource,
    pub chapters_written: usize,
    pub xml_bytes: usize,
    pub first_start_ns: u64,
    pub last_start_ns: u64,
    pub tool_stdout_excerpt: String,
}

/// 临时 XML 清理守卫。
struct TempXmlGuard {
    path: PathBuf,
}

impl Drop for TempXmlGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn write_temp_xml(dir: &Path, xml: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|error| {
        coded(
            codes::CHAPTER_IO_FAILED,
            format!("创建章节 XML 临时目录失败（{}）：{error}", dir.display()),
        )
    })?;
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let path = dir.join(format!(
        "chapters-{}-{}.xml",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, xml.as_bytes()).map_err(|error| {
        coded(
            codes::CHAPTER_IO_FAILED,
            format!("写入章节 XML 失败（{}）：{error}", path.display()),
        )
    })?;
    Ok(path)
}

fn output_excerpt(output: &blushift_core::chapter::CommandOutput) -> String {
    let mut text = output.combined();
    text = text.trim().to_string();
    const LIMIT: usize = 2000;
    if text.chars().count() > LIMIT {
        text = text.chars().take(LIMIT).collect::<String>() + "…（截断）";
    }
    if text.is_empty() {
        "（无输出）".to_string()
    } else {
        text
    }
}

/// 校验 → 生成 XML → 调 mkvpropedit 写入。
///
/// `env`：发现环境；`runner`：进程执行器（生产 [`blushift_core::chapter::SystemCommandRunner`]，单测 Mock）。
pub fn apply_chapters(
    mkv_path_raw: &str,
    chapters: &[ChapterEntry],
    env: &MkvpropeditEnv,
    runner: &dyn CommandRunner,
) -> Result<ChapterApplyOutcome, String> {
    // 1) 全部输入校验先于任何进程/文件写入（失败不改目标文件）。
    let mkv_path = validate_mkv_path(mkv_path_raw)?;
    let _mkv_guard = MkvOperationGuard::try_acquire(&mkv_path)?;
    let normalized = core_apply::validate_chapters_for_mkv(&mkv_path, chapters)?;
    let xml = build_chapters_xml(&normalized)?;
    let tool = resolve_mkvpropedit(env)?;

    // 2) 临时 XML（落在应用缓存/系统临时目录，失败清理）。
    let xml_path = write_temp_xml(
        &env.cache_dir.clone().unwrap_or_else(std::env::temp_dir),
        &xml,
    )?;
    let _guard = TempXmlGuard {
        path: xml_path.clone(),
    };

    let mkv_text = mkv_path.to_str().ok_or_else(|| {
        coded(
            codes::MKV_INPUT_INVALID,
            format!(
                "MKV 路径不是有效 UTF-8，无法传给 mkvpropedit：{}",
                mkv_path.display()
            ),
        )
    })?;
    let xml_text = xml_path.to_str().ok_or_else(|| {
        coded(
            codes::CHAPTER_IO_FAILED,
            format!("章节 XML 路径不是有效 UTF-8：{}", xml_path.display()),
        )
    })?;
    let args = [mkv_text, "--chapters", xml_text];

    // 3) 执行；失败返回 mkvpropedit 原始输出摘要。
    let output = runner
        .run(&tool.path, &args, MKVPROPEDIT_TIMEOUT)
        .map_err(|error| {
            let code = if error.kind() == std::io::ErrorKind::TimedOut {
                codes::MKVPROPEDIT_TIMEOUT
            } else {
                codes::MKVPROPEDIT_FAILED
            };
            coded(
                code,
                format!("运行 mkvpropedit 失败（{}）：{error}", tool.path.display()),
            )
        })?;
    if output.status_code != Some(0) {
        return Err(coded(
            codes::MKVPROPEDIT_FAILED,
            format!(
                "mkvpropedit 写入章节失败（退出码 {:?}）：{}；目标文件未由本命令主动改动，请检查文件是否只读/被占用",
                output.status_code,
                output_excerpt(&output)
            ),
        ));
    }
    let first_start_ns = normalized
        .first()
        .map(|chapter| chapter.start_ns)
        .unwrap_or(0);
    let last_start_ns = normalized
        .last()
        .map(|chapter| chapter.start_ns)
        .unwrap_or(0);
    Ok(ChapterApplyOutcome {
        mkv_path,
        tool_path: tool.path,
        tool_source: tool.source,
        chapters_written: normalized.len(),
        xml_bytes: xml.len(),
        first_start_ns,
        last_start_ns,
        tool_stdout_excerpt: output_excerpt(&output),
    })
}

// ─── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chapter_menu::MAX_CHAPTERS;
    use blushift_core::chapter::{CommandOutput, SystemCommandRunner};
    use crate::deps::test_support::TempDir;
    use std::sync::Mutex;

    fn chapter(name: &str, start_ns: u64) -> ChapterEntry {
        ChapterEntry {
            name: name.to_string(),
            start_ns,
        }
    }

    /// 测试夹具：Unix 上给假 mkvpropedit 加可执行位（core 的可执行检查要求 `0o111`）。
    fn make_executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(path).expect("metadata").permissions();
            permissions.set_mode(permissions.mode() | 0o755);
            std::fs::set_permissions(path, permissions).expect("chmod");
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
    }

    #[test]
    fn xml_generation_uses_ns_time_display_and_languages() {
        let xml = build_chapters_xml(&[
            chapter("Opening", 0),
            chapter("第二段", 60_000_000_000),
            chapter("旅の始まり", 120_500_000_000),
        ])
        .expect("xml");
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(xml.contains("<ChapterTimeStart>00:00:00.000000000</ChapterTimeStart>"));
        assert!(xml.contains("<ChapterTimeStart>00:01:00.000000000</ChapterTimeStart>"));
        assert!(xml.contains("<ChapterTimeStart>00:02:00.500000000</ChapterTimeStart>"));
        assert!(xml.contains("<ChapterString>Opening</ChapterString>"));
        assert!(xml.contains("<ChapterLanguage>eng</ChapterLanguage>"));
        assert!(xml.contains("<ChapterString>第二段</ChapterString>"));
        assert!(xml.contains("<ChapterLanguage>chi</ChapterLanguage>"));
        assert!(xml.contains("<ChapterString>旅の始まり</ChapterString>"));
        assert!(xml.contains("<ChapterLanguage>jpn</ChapterLanguage>"));
        // 三条 ChapterAtom + 一个 EditionEntry。
        assert_eq!(xml.matches("<ChapterAtom>").count(), 3);
        assert_eq!(xml.matches("<EditionEntry>").count(), 1);
    }

    #[test]
    fn chapter_time_formatting_is_zero_padded_nanoseconds() {
        assert_eq!(format_chapter_time_ns(0), "00:00:00.000000000");
        assert_eq!(format_chapter_time_ns(1), "00:00:00.000000001");
        assert_eq!(format_chapter_time_ns(999_999_999), "00:00:00.999999999");
        assert_eq!(format_chapter_time_ns(1_000_000_000), "00:00:01.000000000");
        assert_eq!(
            format_chapter_time_ns(3_661_000_000_001),
            "01:01:01.000000001"
        );
    }

    #[test]
    fn mixed_language_names_get_multiple_language_tags() {
        assert_eq!(guess_chapter_languages("序曲 Overture"), vec!["chi", "eng"]);
        assert_eq!(
            guess_chapter_languages("旅の始まり Prologue"),
            vec!["jpn", "eng"]
        );
        assert_eq!(guess_chapter_languages("123"), vec!["und"]);
        assert_eq!(guess_chapter_languages("Opening"), vec!["eng"]);
    }

    #[test]
    fn xml_escaping() {
        assert_eq!(
            escape_xml(r#"A&B <C> "D" 'E'"#),
            "A&amp;B &lt;C&gt; &quot;D&quot; &apos;E&apos;"
        );
        let xml = build_chapters_xml(&[chapter("A & B <live>", 0)]).unwrap();
        assert!(xml.contains("A &amp; B &lt;live&gt;"));
        assert!(!xml.contains("A & B <live>"));
    }

    #[test]
    fn chapter_validation_rejects_bad_inputs() {
        assert!(
            validate_chapters(&[])
                .unwrap_err()
                .starts_with("[CHAPTERS_EMPTY]")
        );

        let too_many: Vec<ChapterEntry> = (0..MAX_CHAPTERS + 1)
            .map(|index| chapter("Chapter", index as u64))
            .collect();
        assert!(
            validate_chapters(&too_many)
                .unwrap_err()
                .starts_with("[CHAPTER_TOO_MANY]")
        );

        assert!(
            validate_chapters(&[chapter("  ", 0)])
                .unwrap_err()
                .starts_with("[CHAPTER_NAME_INVALID]")
        );
        assert!(
            validate_chapters(&[chapter("bad\nname", 0)])
                .unwrap_err()
                .starts_with("[CHAPTER_NAME_INVALID]")
        );
        assert!(
            validate_chapters(&[chapter("x", 0), chapter("y", 0)])
                .unwrap_err()
                .starts_with("[CHAPTER_TIME_INVALID]")
        );
        assert!(
            validate_chapters(&[chapter("x", MAX_CHAPTER_START_NS + 1)])
                .unwrap_err()
                .starts_with("[CHAPTER_TIME_INVALID]")
        );

        // 名称 trim 后写回。
        let normalized = validate_chapters(&[chapter("  Opening  ", 0)]).unwrap();
        assert_eq!(normalized[0].name, "Opening");
    }

    #[test]
    fn mkv_path_validation() {
        let root = TempDir::new("apply-mkv");
        let mkv = root.write("movie.mkv", b"matroska-stub");
        assert_eq!(validate_mkv_path(mkv.to_str().unwrap()).unwrap(), mkv);

        assert!(
            validate_mkv_path("relative.mkv")
                .unwrap_err()
                .starts_with("[MKV_INPUT_INVALID]")
        );
        let missing = root.path().join("missing.mkv");
        assert!(
            validate_mkv_path(missing.to_str().unwrap())
                .unwrap_err()
                .starts_with("[MKV_NOT_FOUND]")
        );
        let wrong_extension = root.write("movie.mp4", b"stub");
        assert!(
            validate_mkv_path(wrong_extension.to_str().unwrap())
                .unwrap_err()
                .starts_with("[MKV_UNSUPPORTED]")
        );
        let empty = root.write("empty.mkv", b"");
        assert!(
            validate_mkv_path(empty.to_str().unwrap())
                .unwrap_err()
                .starts_with("[MKV_INPUT_INVALID]")
        );
    }

    #[test]
    fn mkvpropedit_discovery_respects_priority_and_reports_install_hint() {
        let root = TempDir::new("apply-discovery");
        let program_files = root.mkdir("programfiles");
        let tool = root.write(
            &format!("programfiles/MKVToolNix/{MKVPROPEDIT_EXE}"),
            b"stub",
        );
        make_executable(&tool);
        let path_dir = root.mkdir("bin");
        let path_tool = root.write(&format!("bin/{MKVPROPEDIT_EXE}"), b"stub");
        make_executable(&path_tool);
        let deps_root = root.path().join("deps");
        let deps_tool = root.write(&format!("deps/mkvtoolnix/90.0/{MKVPROPEDIT_EXE}"), b"stub");
        make_executable(&deps_tool);
        let registry_tool = root.write(&format!("registry/{MKVPROPEDIT_EXE}"), b"stub");
        make_executable(&registry_tool);
        let mut env = MkvpropeditEnv::for_test(vec![program_files], vec![path_dir]);
        env.deps_roots.push((deps_root, MkvpropeditSource::AppDeps));
        env.registry_dirs.push(root.path().join("registry"));

        let location = resolve_mkvpropedit(&env).unwrap();
        assert_eq!(location.path, tool);
        assert_eq!(location.source, MkvpropeditSource::ProgramFiles);

        env.program_dirs.clear();
        let location = resolve_mkvpropedit(&env).unwrap();
        assert_eq!(location.path, path_tool);
        assert_eq!(location.source, MkvpropeditSource::Path);

        env.path_dirs.clear();
        let location = resolve_mkvpropedit(&env).unwrap();
        assert_eq!(location.path, deps_tool);
        assert_eq!(location.source, MkvpropeditSource::AppDeps);

        env.deps_roots.clear();
        let location = resolve_mkvpropedit(&env).unwrap();
        assert_eq!(location.path, registry_tool);
        assert_eq!(location.source, MkvpropeditSource::Registry);

        // 找不到 → 明确 NOT_FOUND + 安装提示。
        let empty = MkvpropeditEnv::for_test(vec![], vec![]);
        let error = resolve_mkvpropedit(&empty).unwrap_err();
        assert!(error.starts_with("[MKVPROPEDIT_NOT_FOUND]"), "got: {error}");
        assert!(error.contains(MKVTOOLNIX_DOWNLOAD_URL), "got: {error}");

        // 显式覆盖不存在：不静默回退到 PATH。
        let mut override_env = MkvpropeditEnv::for_test(vec![], vec![root.path().join("bin")]);
        override_env.override_path = Some(root.path().join("missing").join(MKVPROPEDIT_EXE));
        let error = resolve_mkvpropedit(&override_env).unwrap_err();
        assert!(error.starts_with("[MKVPROPEDIT_NOT_FOUND]"), "got: {error}");
        assert!(error.contains(MKVPROPEDIT_ENV_OVERRIDE), "got: {error}");
    }

    #[test]
    fn tool_search_dirs_skip_relative_paths_and_append_linux_bins() {
        let root = TempDir::new("apply-search-dirs");
        let absolute = root.mkdir("bin");
        assert_eq!(
            tool_search_dirs(&[absolute.clone(), PathBuf::from("relative")], true),
            vec![
                absolute,
                PathBuf::from("/usr/local/bin"),
                PathBuf::from("/usr/bin"),
            ],
            "绝对 PATH 目录保持顺序；相对目录跳过；Linux 系统 bin 追加在后"
        );
        // Windows 生产路径：只保留绝对 PATH 目录（与改造前完全一致）。
        let windows_like = tool_search_dirs(&[root.path().join("bin")], false);
        assert_eq!(windows_like, vec![root.path().join("bin")]);
        assert!(tool_search_dirs(&[PathBuf::from("relative")], false).is_empty());
    }

    struct FakeRunner {
        output: Result<CommandOutput, std::io::ErrorKind>,
        args: Mutex<Vec<String>>,
        xml_snapshot: Mutex<Option<String>>,
    }

    impl FakeRunner {
        fn ok() -> Self {
            Self {
                output: Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: "The file was updated successfully.".to_string(),
                    stderr: String::new(),
                }),
                args: Mutex::new(Vec::new()),
                xml_snapshot: Mutex::new(None),
            }
        }

        fn failing(status_code: Option<i32>, stderr: &str) -> Self {
            Self {
                output: Ok(CommandOutput {
                    status_code,
                    stdout: String::new(),
                    stderr: stderr.to_string(),
                }),
                args: Mutex::new(Vec::new()),
                xml_snapshot: Mutex::new(None),
            }
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            _exe: &Path,
            args: &[&str],
            _timeout: Duration,
        ) -> std::io::Result<CommandOutput> {
            *self.args.lock().unwrap() = args.iter().map(|arg| arg.to_string()).collect();
            // 记录 XML 内容（mkvpropedit 调用时临时文件必须已存在）。
            if args.len() == 3 && args[1] == "--chapters" {
                *self.xml_snapshot.lock().unwrap() = std::fs::read_to_string(args[2]).ok();
            }
            self.output.clone().map_err(Into::into)
        }
    }

    /// 构造一个「已找到 mkvpropedit」的可注入环境：假 exe + 临时 MKV。
    fn apply_fixture(root: &TempDir) -> (MkvpropeditEnv, String) {
        let tool_dir = root.mkdir("programfiles/MKVToolNix");
        let tool = tool_dir.join(MKVPROPEDIT_EXE);
        std::fs::write(&tool, b"stub").unwrap();
        make_executable(&tool);
        let mkv = root.write("movie.mkv", b"matroska-stub");
        let env = MkvpropeditEnv::for_test(vec![root.path().join("programfiles")], Vec::new());
        (env, mkv.to_string_lossy().into_owned())
    }

    #[test]
    fn apply_passes_expected_arguments_and_cleans_xml() {
        let root = TempDir::new("apply-run");
        let (env, mkv) = apply_fixture(&root);
        let runner = FakeRunner::ok();
        let outcome = apply_chapters(
            &mkv,
            &[chapter("Opening", 0), chapter("Ending", 60_000_000_000)],
            &env,
            &runner,
        )
        .expect("apply");
        let args = runner.args.lock().unwrap().clone();
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], mkv);
        assert_eq!(args[1], "--chapters");
        let xml_path = PathBuf::from(&args[2]);
        assert!(xml_path.is_absolute());
        assert!(!xml_path.exists(), "临时 XML 应在调用后被清理");
        let xml = runner
            .xml_snapshot
            .lock()
            .unwrap()
            .clone()
            .expect("xml snapshot");
        assert!(xml.contains("<ChapterTimeStart>00:00:00.000000000</ChapterTimeStart>"));
        assert!(xml.contains("Opening"));
        assert_eq!(outcome.chapters_written, 2);
        assert_eq!(outcome.tool_source, MkvpropeditSource::ProgramFiles);
        assert!(outcome.xml_bytes > 0);
    }

    #[test]
    fn apply_reports_mkvpropedit_failure_without_success() {
        let root = TempDir::new("apply-fail");
        let (env, mkv) = apply_fixture(&root);
        let error = apply_chapters(
            &mkv,
            &[chapter("Opening", 0)],
            &env,
            &FakeRunner::failing(Some(2), "Error: File is read-only."),
        )
        .unwrap_err();
        assert!(error.starts_with("[MKVPROPEDIT_FAILED]"), "got: {error}");
        assert!(error.contains("read-only"), "got: {error}");
    }

    #[test]
    fn apply_timeout_is_mapped_and_xml_cleaned() {
        let root = TempDir::new("apply-timeout");
        let (env, mkv) = apply_fixture(&root);
        let runner = FakeRunner {
            output: Err(std::io::ErrorKind::TimedOut),
            args: Mutex::new(Vec::new()),
            xml_snapshot: Mutex::new(None),
        };
        let error = apply_chapters(&mkv, &[chapter("Opening", 0)], &env, &runner).unwrap_err();
        assert!(error.starts_with("[MKVPROPEDIT_TIMEOUT]"), "got: {error}");
        assert!(!Path::new(&runner.args.lock().unwrap()[2]).exists());
    }

    #[test]
    fn apply_validates_before_spawning_or_writing() {
        let root = TempDir::new("apply-prevalidate");
        let (env, mkv) = apply_fixture(&root);
        let runner = FakeRunner::ok();
        let error = apply_chapters(
            &mkv,
            &[chapter("Opening", 10), chapter("Bad", 10)],
            &env,
            &runner,
        )
        .unwrap_err();
        assert!(error.starts_with("[CHAPTER_TIME_INVALID]"), "got: {error}");
        assert!(
            runner.args.lock().unwrap().is_empty(),
            "不应启动 mkvpropedit"
        );
    }

    #[test]
    fn apply_rejects_a_timestamp_far_beyond_the_target_duration() {
        let root = TempDir::new("apply-duration");
        let (mut env, mkv) = apply_fixture(&root);
        let cache = root.path().join("cache");
        env.cache_dir = Some(cache.clone());
        let mut header = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\
                           \x18\x53\x80\x67\xff\x15\x49\xa9\x66\x87\x44\x89\x84"
            .to_vec();
        header.extend_from_slice(&60_000.0f32.to_be_bytes());
        std::fs::write(&mkv, &header).unwrap();
        let runner = FakeRunner::ok();

        let error = apply_chapters(
            &mkv,
            &[chapter("Opening", 0), chapter("Later", 300_000_000_000)],
            &env,
            &runner,
        )
        .unwrap_err();
        assert!(error.starts_with("[CHAPTER_TIME_INVALID]"), "got: {error}");
        assert!(error.contains("00:05:00.000000000"));
        assert!(error.contains("00:01:00.000000000"));
        assert!(runner.args.lock().unwrap().is_empty());
        assert!(!cache.exists());
        assert_eq!(std::fs::read(&mkv).unwrap(), header);
    }

    #[test]
    fn apply_rejects_a_reserved_mkv_and_can_retry_after_release() {
        let root = TempDir::new("apply-busy");
        let (env, mkv) = apply_fixture(&root);
        let runner = FakeRunner::ok();
        let chapters = [chapter("Opening", 0)];
        let guard = MkvOperationGuard::try_acquire(Path::new(&mkv)).unwrap();

        let error = apply_chapters(&mkv, &chapters, &env, &runner).unwrap_err();
        assert!(error.starts_with("[MKV_BUSY]"), "got: {error}");
        assert!(runner.args.lock().unwrap().is_empty());

        drop(guard);
        assert!(apply_chapters(&mkv, &chapters, &env, &runner).is_ok());
    }

    /// 真实 mkvpropedit 集成（默认 ignore；设置 `BLUSHIFT_MKVPROPEDIT_INTEGRATION=1`）：
    /// 用 mkvmerge 生成 Matroska 文件，写入章节后用 mkvextract 回读名称与时间。
    #[test]
    #[ignore = "需要已安装 MKVToolNix（mkvmerge、mkvpropedit 和 mkvextract）；默认不随测试运行"]
    fn real_mkvpropedit_roundtrip_when_enabled() {
        if std::env::var("BLUSHIFT_MKVPROPEDIT_INTEGRATION")
            .ok()
            .as_deref()
            != Some("1")
        {
            eprintln!("跳过：未设置 BLUSHIFT_MKVPROPEDIT_INTEGRATION=1");
            return;
        }
        let env = MkvpropeditEnv::from_process();
        let tool = match resolve_mkvpropedit(&env) {
            Ok(tool) => tool,
            Err(error) => {
                eprintln!("跳过：{error}");
                return;
            }
        };
        let mkvmerge = tool
            .path
            .with_file_name(blushift_core::chapter::split::MKVMERGE_EXE);
        assert!(
            mkvmerge.is_file(),
            "同目录应存在 mkvmerge：{}",
            mkvmerge.display()
        );
        let root = TempDir::new("apply-live");
        // 测试进程可能被沙箱限制写入用户缓存：临时 XML 固定放测试临时目录。
        let mut env = env;
        env.cache_dir = Some(root.path().to_path_buf());
        // 最小 PCM WAV（44 B 头 + 1 秒 8 kHz 8-bit 静音），仅用于生成合法 Matroska。
        let samples = vec![0u8; 8000];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + samples.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&8000u32.to_le_bytes());
        wav.extend_from_slice(&8000u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&8u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        wav.extend_from_slice(&samples);
        let wav_path = root.write("silence.wav", &wav);
        let mkv_path = root.path().join("chapters-test.mkv");
        let runner = SystemCommandRunner;
        let merge = runner
            .run(
                &mkvmerge,
                &[
                    "-o",
                    mkv_path.to_str().unwrap(),
                    "--no-date",
                    wav_path.to_str().unwrap(),
                ],
                Duration::from_secs(60),
            )
            .expect("mkvmerge spawn");
        assert_eq!(
            merge.status_code,
            Some(0),
            "mkvmerge 失败：{}",
            merge.combined()
        );

        let outcome = apply_chapters(
            mkv_path.to_str().unwrap(),
            &[
                chapter("Opening", 0),
                chapter("第二段", 400_000_000),
                chapter("旅の始まり", 800_000_000),
            ],
            &env,
            &runner,
        )
        .expect("apply chapters");
        eprintln!("apply outcome: {outcome:?}");

        // 用 mkvextract chapters 回读（mkvmerge -J 只给章节数量，不给名称）。
        let mkvextract = tool
            .path
            .with_file_name(format!("mkvextract{}", std::env::consts::EXE_SUFFIX));
        assert!(
            mkvextract.is_file(),
            "同目录应存在 mkvextract：{}",
            mkvextract.display()
        );
        let extracted = runner
            .run(
                &mkvextract,
                &[mkv_path.to_str().unwrap(), "chapters"],
                Duration::from_secs(60),
            )
            .expect("mkvextract chapters");
        assert_eq!(
            extracted.status_code,
            Some(0),
            "mkvextract chapters 失败：{}",
            extracted.combined()
        );
        let xml = &extracted.stdout;
        assert_eq!(xml.matches("<ChapterAtom>").count(), 3);
        assert!(
            xml.contains("<ChapterTimeStart>00:00:00.000000000</ChapterTimeStart>"),
            "章节时间未写入/格式不符：{xml}"
        );
        assert!(
            xml.contains("<ChapterTimeStart>00:00:00.400000000</ChapterTimeStart>"),
            "章节时间未写入/格式不符：{xml}"
        );
        assert!(
            xml.contains("<ChapterString>Opening</ChapterString>"),
            "got: {xml}"
        );
        assert!(
            xml.contains("<ChapterString>第二段</ChapterString>"),
            "got: {xml}"
        );
        assert!(
            xml.contains("<ChapterString>旅の始まり</ChapterString>"),
            "got: {xml}"
        );
        assert!(
            xml.contains("<ChapterLanguage>chi</ChapterLanguage>"),
            "got: {xml}"
        );
        assert!(
            xml.contains("<ChapterLanguage>jpn</ChapterLanguage>"),
            "got: {xml}"
        );
    }
}
