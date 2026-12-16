//! Write chapters into an MKV: build Matroska chapters XML and invoke **mkvpropedit**.
//!
//! Discovery uses the MKVToolNix lookup in [`crate::platform::tools`]. On Unix the executable
//! bit (`mode & 0o111`) is required. All input is validated before the tool starts, so a
//! failed validation never touches the target file. Temporary XML is cleaned up on every
//! path (success, failure, timeout).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::platform::paths::{EnvMap, OsFamily, PlatformPaths};
use crate::platform::tools::{self, Tool, ToolEnv, ToolSource};

pub use crate::platform::tools::{
    MkvToolNixSource as MkvpropeditSource, MKVPROPEDIT_ENV_OVERRIDE,
    MKVTOOLNIX_UNIX_BIN_DIRS as LINUX_BIN_DIRS,
};

use super::split::{read_mkv_duration_ns, EOF_TOLERANCE_NS};
use super::{coded, codes, CommandOutput, CommandRunner, MAX_CHAPTERS, MAX_CHAPTER_NAME_CHARS};

/// mkvpropedit executable name (Windows).
#[cfg(windows)]
pub const MKVPROPEDIT_EXE: &str = "mkvpropedit.exe";
/// mkvpropedit executable name (Linux distribution package).
#[cfg(not(windows))]
pub const MKVPROPEDIT_EXE: &str = "mkvpropedit";
/// Alternate spelling for the explicit override.
pub const MKVPROPEDIT_ENV_OVERRIDE_PATH: &str = Tool::MkvPropEdit.env_override();
/// mkvpropedit timeout (only the Matroska header is edited; normal runs are < 5 s).
pub const MKVPROPEDIT_TIMEOUT: Duration = Duration::from_secs(180);
/// MKV path length limit.
pub const MAX_MKV_PATH_CHARS: usize = 4096;
/// Chapter start upper limit (100 hours; protects against corrupt data).
pub const MAX_CHAPTER_START_NS: u64 = 100 * 3600 * 1_000_000_000;
/// Install hint URL.
pub const MKVTOOLNIX_DOWNLOAD_URL: &str = "https://mkvtoolnix.download/";

/// One chapter to write (name + nanosecond timestamp; time comes from [`super::mpls`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterEntry {
    pub name: String,
    pub start_ns: u64,
}

/// A located mkvpropedit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MkvpropeditLocation {
    pub path: PathBuf,
    pub source: MkvpropeditSource,
}

/// mkvpropedit discovery environment (injectable; unit tests never touch real installs).
#[derive(Debug, Clone)]
pub struct MkvpropeditEnv {
    /// Explicit override (must exist).
    pub override_path: Option<PathBuf>,
    /// Desktop preference, revalidated as a pair at lookup.
    pub configured_directory: Option<PathBuf>,
    /// `%ProgramFiles%` / `%ProgramFiles(x86)%` (checked in order).
    pub program_dirs: Vec<PathBuf>,
    /// `PATH` dirs (file existence only, no execution).
    pub path_dirs: Vec<PathBuf>,
    /// Dependency roots (checked for `mkvtoolnix[/<version>]/mkvpropedit`).
    pub deps_roots: Vec<(PathBuf, MkvpropeditSource)>,
    /// MKVToolNix installer directories from the Windows registry (last fallback).
    pub registry_dirs: Vec<PathBuf>,
    /// Temporary chapters XML dir (`None` = system temp; tests avoid user caches).
    pub cache_dir: Option<PathBuf>,
}

impl MkvpropeditEnv {
    /// Production environment (includes Windows installer registry candidates).
    pub fn from_process() -> Self {
        let paths = PlatformPaths::from_process();
        let env = EnvMap::from_process();
        let mut snapshot = Self::from_platform_paths(&paths, &env);
        if snapshot.override_path.is_none() {
            snapshot.registry_dirs = tools::windows_registry_install_dirs(Tool::MkvPropEdit);
        }
        snapshot
    }

    /// Build from an existing [`PlatformPaths`] + env snapshot without reading the registry.
    pub fn from_platform_paths(paths: &PlatformPaths, env: &EnvMap) -> Self {
        let search = ToolEnv::from_platform_paths(paths, env).mkvtoolnix_search(Tool::MkvPropEdit);
        Self {
            override_path: search.override_path,
            configured_directory: search.configured_directory,
            program_dirs: search.program_dirs,
            path_dirs: search.path_dirs,
            deps_roots: search.deps_roots,
            registry_dirs: Vec::new(),
            cache_dir: paths.cache_dir.clone(),
        }
    }

    /// Test / injection environment (no real env vars; XML goes to the system temp dir).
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

/// Tool search dirs: absolute `PATH` entries (order preserved); optionally append the Linux
/// system bin dirs. Relative PATH entries are skipped (they drift with the CWD and are a
/// hijack risk).
pub fn tool_search_dirs(path_dirs: &[PathBuf], include_linux_bin_dirs: bool) -> Vec<PathBuf> {
    tools::mkvtoolnix_path_dirs(path_dirs, include_linux_bin_dirs)
}

/// Locate mkvpropedit; returns a structured error with install hints when missing.
pub fn resolve_mkvpropedit(env: &MkvpropeditEnv) -> Result<MkvpropeditLocation, String> {
    if let Some((path, source, _)) = tools::find_mkvtoolnix(
        (Tool::MkvPropEdit, OsFamily::current()),
        env.override_path.as_deref(),
        env.configured_directory.as_deref(),
        &env.program_dirs,
        &env.path_dirs,
        &env.deps_roots,
        || tools::find_in_path(&[MKVPROPEDIT_EXE], &env.registry_dirs),
    ) {
        return Ok(MkvpropeditLocation { path, source });
    }
    if let Some(override_path) = env.override_path.as_ref() {
        return Err(coded(
            codes::MKVPROPEDIT_NOT_FOUND,
            format!(
                "{MKVPROPEDIT_ENV_OVERRIDE} / {MKVPROPEDIT_ENV_OVERRIDE_PATH}={} 不存在、不是文件或（Unix）没有执行位：配置错误时不静默回退",
                override_path.display()
            ),
        ));
    }
    let mut searched: Vec<String> = Vec::new();
    for program_dir in &env.program_dirs {
        searched.push(
            program_dir
                .join("MKVToolNix")
                .join(MKVPROPEDIT_EXE)
                .display()
                .to_string(),
        );
    }
    searched.push(format!("PATH 中的 {MKVPROPEDIT_EXE}"));
    if env.os_is_unix_like() {
        for raw in LINUX_BIN_DIRS {
            searched.push(
                PathBuf::from(raw)
                    .join(MKVPROPEDIT_EXE)
                    .display()
                    .to_string(),
            );
        }
    }
    for (deps_root, _) in &env.deps_roots {
        searched.push(
            deps_root
                .join("mkvtoolnix")
                .join(MKVPROPEDIT_EXE)
                .display()
                .to_string(),
        );
    }
    if !env.registry_dirs.is_empty() {
        searched.push(ToolSource::Registry.label().to_string());
    }
    #[cfg(windows)]
    let deps_hint = "或把 mkvpropedit.exe 放到 deps\\mkvtoolnix\\ 后重试";
    #[cfg(not(windows))]
    let deps_hint =
        "或把 mkvpropedit 放到 deps/mkvtoolnix/ 后重试（Debian/Ubuntu: `sudo apt install mkvtoolnix`）";
    Err(coded(
        codes::MKVPROPEDIT_NOT_FOUND,
        format!(
            "未找到 {MKVPROPEDIT_EXE}（已查：{}）。请安装 MKVToolNix（{MKVTOOLNIX_DOWNLOAD_URL}），{deps_hint}",
            searched.join("；")
        ),
    ))
}

impl MkvpropeditEnv {
    /// Whether the host environment is Unix-like (used only for hint text).
    fn os_is_unix_like(&self) -> bool {
        cfg!(not(windows))
            || self
                .path_dirs
                .iter()
                .any(|dir| dir.to_string_lossy().replace('\\', "/").starts_with('/'))
    }
}

// ---------------------------------------------------------------------------
// Input validation
// ---------------------------------------------------------------------------

/// Validate the MKV path: absolute, existing regular file, `.mkv`, non-empty.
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

/// Validate and normalise chapters: non-empty names, no control characters, ≤120 chars,
/// strictly increasing timestamps, ≤100 hours. Returns trimmed names.
pub fn validate_chapters(chapters: &[ChapterEntry]) -> Result<Vec<ChapterEntry>, String> {
    if chapters.is_empty() {
        return Err(coded(codes::CHAPTERS_EMPTY, "章节为空：至少需要一个章节"));
    }
    if chapters.len() > MAX_CHAPTERS {
        return Err(coded(
            codes::CHAPTER_TOO_MANY,
            format!("章节数量超限：{}（最多 {MAX_CHAPTERS}）", chapters.len()),
        ));
    }
    let mut normalized = Vec::with_capacity(chapters.len());
    let mut previous_start: Option<u64> = None;
    for (index, chapter) in chapters.iter().enumerate() {
        let name = chapter.name.trim();
        if name.is_empty() {
            return Err(coded(
                codes::CHAPTER_NAME_INVALID,
                format!("第 {} 章名称为空", index + 1),
            ));
        }
        if name.chars().count() > MAX_CHAPTER_NAME_CHARS {
            return Err(coded(
                codes::CHAPTER_NAME_INVALID,
                format!(
                    "第 {} 章名称过长（{} 字符，上限 {MAX_CHAPTER_NAME_CHARS}）",
                    index + 1,
                    name.chars().count()
                ),
            ));
        }
        if name
            .chars()
            .any(|character| character.is_control() || character == '\u{fffd}')
        {
            return Err(coded(
                codes::CHAPTER_NAME_INVALID,
                format!("第 {} 章名称包含控制字符/乱码替换符", index + 1),
            ));
        }
        if chapter.start_ns > MAX_CHAPTER_START_NS {
            return Err(coded(
                codes::CHAPTER_TIME_INVALID,
                format!(
                    "第 {} 章时间超出上限（{} ns，上限 {MAX_CHAPTER_START_NS} ns）",
                    index + 1,
                    chapter.start_ns
                ),
            ));
        }
        if let Some(previous) = previous_start {
            if chapter.start_ns <= previous {
                return Err(coded(
                    codes::CHAPTER_TIME_INVALID,
                    format!(
                        "第 {} 章时间未严格递增（{} ns ≤ 上一章 {} ns）",
                        index + 1,
                        chapter.start_ns,
                        previous
                    ),
                ));
            }
        }
        previous_start = Some(chapter.start_ns);
        normalized.push(ChapterEntry {
            name: name.to_string(),
            start_ns: chapter.start_ns,
        });
    }
    Ok(normalized)
}

/// Validate chapters for an existing MKV. Small differences at EOF are allowed for terminal
/// playlist marks, and an unreadable or missing duration leaves the timestamp bounds unchanged.
pub fn validate_chapters_for_mkv(
    mkv_path: &Path,
    chapters: &[ChapterEntry],
) -> Result<Vec<ChapterEntry>, String> {
    let normalized = validate_chapters(chapters)?;
    let (Some(duration_ns), Some(last)) = (read_mkv_duration_ns(mkv_path), normalized.last())
    else {
        return Ok(normalized);
    };
    if last.start_ns > duration_ns.saturating_add(EOF_TOLERANCE_NS) {
        return Err(coded(
            codes::CHAPTER_TIME_INVALID,
            format!(
                "第 {} 章时间 {} 超过目标 MKV 时长 {}。请核对章节来源和所选 MKV。",
                normalized.len(),
                format_chapter_time_ns(last.start_ns),
                format_chapter_time_ns(duration_ns),
            ),
        ));
    }
    Ok(normalized)
}

// ---------------------------------------------------------------------------
// XML
// ---------------------------------------------------------------------------

/// XML escape (`& < > " '`; control characters are already rejected).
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

/// Guess the language tag(s) for a chapter name (`chi`/`eng`/`jpn`/`und`).
///
/// Mixed-language names (Chinese with an English subtitle) return multiple tags.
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

/// Nanoseconds → Matroska chapters XML time (`HH:MM:SS.nnnnnnnnn`, nanosecond precision).
pub fn format_chapter_time_ns(start_ns: u64) -> String {
    let total_seconds = start_ns / 1_000_000_000;
    let nanos = start_ns % 1_000_000_000;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}.{nanos:09}")
}

/// Generate a chapters XML document accepted by mkvpropedit.
///
/// The XML element names are the official ones (`ChapterDisplay` → `ChapterString` /
/// `ChapterLanguage`), and the time format is `HH:MM:SS.nnnnnnnnn`.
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

// ---------------------------------------------------------------------------
// Apply
// ---------------------------------------------------------------------------

/// Apply result (converted to a DTO by the command layer).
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

/// Temporary XML cleanup guard.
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

fn output_excerpt(output: &CommandOutput) -> String {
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

/// Validate → generate XML → invoke mkvpropedit.
///
/// `runner` is injectable so tests never launch a real process.
pub fn apply_chapters(
    mkv_path_raw: &str,
    chapters: &[ChapterEntry],
    env: &MkvpropeditEnv,
    runner: &dyn CommandRunner,
) -> Result<ChapterApplyOutcome, String> {
    // 1) All validation happens before any process/file write.
    let mkv_path = validate_mkv_path(mkv_path_raw)?;
    let normalized = validate_chapters_for_mkv(&mkv_path, chapters)?;
    let xml = build_chapters_xml(&normalized)?;
    let tool = resolve_mkvpropedit(env)?;

    // 2) Temporary XML (application cache / system temp; removed on every path).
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

    // 3) Execute; failures include the original tool output excerpt.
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chapter::SystemCommandRunner;
    use crate::platform::test_support::temp_root;
    use std::sync::Mutex;

    fn chapter(name: &str, start_ns: u64) -> ChapterEntry {
        ChapterEntry {
            name: name.to_string(),
            start_ns,
        }
    }

    fn touch_mkv(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(path, b"matroska-stub").expect("mkv");
    }

    fn touch_tool(path: &Path) {
        touch_mkv(path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod tool");
        }
    }

    struct MockRunner {
        response: Result<CommandOutput, std::io::ErrorKind>,
        calls: Mutex<Vec<String>>,
    }

    impl MockRunner {
        fn ok() -> Self {
            Self {
                response: Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: "Done".to_string(),
                    stderr: String::new(),
                }),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn failed(code: i32) -> Self {
            Self {
                response: Ok(CommandOutput {
                    status_code: Some(code),
                    stdout: String::new(),
                    stderr: "boom".to_string(),
                }),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for MockRunner {
        fn run(
            &self,
            program: &Path,
            args: &[&str],
            _timeout: Duration,
        ) -> std::io::Result<CommandOutput> {
            self.calls.lock().expect("lock").push(format!(
                "{} {}",
                program.display(),
                args.join(" ")
            ));
            self.response.clone().map_err(Into::into)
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
        assert!(xml.contains("<ChapterLanguage>eng</ChapterLanguage>"));
        assert!(xml.contains("<ChapterLanguage>chi</ChapterLanguage>"));
        assert!(xml.contains("<ChapterLanguage>jpn</ChapterLanguage>"));
        assert!(xml.contains("<ChapterString>第二段</ChapterString>"));
        assert_eq!(
            format_chapter_time_ns(3_661_000_000_001),
            "01:01:01.000000001"
        );
    }

    #[test]
    fn xml_escapes_markup_characters() {
        assert_eq!(
            escape_xml("A&B <C> \"D\" 'E'"),
            "A&amp;B &lt;C&gt; &quot;D&quot; &apos;E&apos;"
        );
        let xml = build_chapters_xml(&[chapter("A&B <C>", 0)]).expect("xml");
        assert!(xml.contains("A&amp;B &lt;C&gt;"));
    }

    #[test]
    fn chapter_validation_rejects_bad_input() {
        assert!(validate_chapters(&[]).is_err());
        assert!(validate_chapters(&[chapter("  ", 0)]).is_err());
        assert!(validate_chapters(&[chapter("A\nB", 0)]).is_err());
        assert!(validate_chapters(&[chapter("A", 1), chapter("B", 1)]).is_err());
        assert!(validate_chapters(&[chapter("A", 2), chapter("B", 1)]).is_err());
        assert!(validate_chapters(&[chapter("A", MAX_CHAPTER_START_NS + 1)]).is_err());
        let too_long = "x".repeat(MAX_CHAPTER_NAME_CHARS + 1);
        assert!(validate_chapters(&[chapter(&too_long, 0)]).is_err());
        let normalized = validate_chapters(&[chapter("  A  ", 0), chapter("B", 1)]).expect("ok");
        assert_eq!(normalized[0].name, "A");
        assert_eq!(normalized[1].start_ns, 1);
    }

    #[test]
    fn language_guessing_covers_chi_eng_jpn_und() {
        assert_eq!(guess_chapter_languages("第一幕"), vec!["chi"]);
        assert_eq!(guess_chapter_languages("Opening"), vec!["eng"]);
        assert_eq!(guess_chapter_languages("旅の始まり"), vec!["jpn"]);
        assert_eq!(guess_chapter_languages("123"), vec!["und"]);
        assert_eq!(guess_chapter_languages("序章 Prologue"), vec!["chi", "eng"]);
    }

    #[test]
    fn resolve_prefers_override_and_requires_executable_bit_on_unix() {
        let root = temp_root("apply-resolve");
        let tool = root.join("mkvpropedit");
        touch_tool(&tool);
        let mut env = MkvpropeditEnv::for_test(vec![], vec![]);
        env.override_path = Some(tool.clone());
        let location = resolve_mkvpropedit(&env).expect("override");
        assert_eq!(location.path, tool);
        assert_eq!(location.source, MkvpropeditSource::EnvOverride);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let plain = root.join("plain-tool");
            std::fs::write(&plain, b"stub").expect("write");
            std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644))
                .expect("chmod");
            let mut env = MkvpropeditEnv::for_test(vec![], vec![]);
            env.override_path = Some(plain);
            let error = resolve_mkvpropedit(&env).unwrap_err();
            assert!(error.starts_with("[MKVPROPEDIT_NOT_FOUND]"), "got: {error}");
            assert!(error.contains("执行位"));
        }

        // PATH fallback.
        let bin = root.join("bin");
        touch_tool(&bin.join(MKVPROPEDIT_EXE));
        let env = MkvpropeditEnv::for_test(vec![root.join("missing-programs")], vec![bin]);
        let location = resolve_mkvpropedit(&env).expect("path");
        assert_eq!(location.source, MkvpropeditSource::Path);

        // deps layout with version child.
        let deps = root.join("deps");
        touch_tool(&deps.join("mkvtoolnix").join("90.0").join(MKVPROPEDIT_EXE));
        let mut env = MkvpropeditEnv::for_test(vec![], vec![]);
        env.deps_roots = vec![(deps, MkvpropeditSource::AppDeps)];
        let location = resolve_mkvpropedit(&env).expect("deps");
        assert_eq!(location.source, MkvpropeditSource::AppDeps);

        let missing = MkvpropeditEnv::for_test(vec![], vec![]);
        let error = resolve_mkvpropedit(&missing).unwrap_err();
        assert!(error.starts_with("[MKVPROPEDIT_NOT_FOUND]"), "got: {error}");
        assert!(error.contains(MKVTOOLNIX_DOWNLOAD_URL));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_chapters_invokes_registry_mkvpropedit_with_temp_xml() {
        let root = temp_root("apply-run");
        let mkv = root.join("movie.mkv");
        touch_mkv(&mkv);
        let registry_dir = root.join("Custom MKVToolNix");
        let tool = registry_dir.join(MKVPROPEDIT_EXE);
        touch_tool(&tool);
        let mut env = MkvpropeditEnv::for_test(vec![], vec![]);
        env.registry_dirs.push(registry_dir);
        env.cache_dir = Some(root.join("cache"));
        let runner = MockRunner::ok();
        let outcome = apply_chapters(
            &mkv.display().to_string(),
            &[chapter("Opening", 0), chapter("Part 2", 60_000_000_000)],
            &env,
            &runner,
        )
        .expect("apply");
        assert_eq!(outcome.chapters_written, 2);
        assert_eq!(outcome.first_start_ns, 0);
        assert_eq!(outcome.last_start_ns, 60_000_000_000);
        assert_eq!(outcome.tool_path, tool);
        assert_eq!(outcome.tool_source, MkvpropeditSource::Registry);
        assert!(outcome.tool_stdout_excerpt.contains("Done"));
        let calls = runner.calls.lock().expect("calls");
        assert_eq!(calls.len(), 1);
        assert!(calls[0].starts_with(&tool.display().to_string()));
        assert!(calls[0].contains("--chapters"));
        // Temporary XML is removed after a successful run.
        let cache_entries = std::fs::read_dir(root.join("cache"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(cache_entries, 0, "temp XML must be cleaned up");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_process_failure_uses_the_error_kind_and_removes_the_xml() {
        let root = temp_root("apply-timeout");
        let mkv = root.join("movie.mkv");
        touch_mkv(&mkv);
        let tool = root.join(MKVPROPEDIT_EXE);
        touch_tool(&tool);
        let mut env = MkvpropeditEnv::for_test(vec![], vec![]);
        env.override_path = Some(tool);
        env.cache_dir = Some(root.join("cache"));
        for (kind, expected) in [
            (std::io::ErrorKind::TimedOut, "[MKVPROPEDIT_TIMEOUT]"),
            (std::io::ErrorKind::PermissionDenied, "[MKVPROPEDIT_FAILED]"),
        ] {
            let runner = MockRunner {
                response: Err(kind),
                ..MockRunner::ok()
            };
            let error = apply_chapters(
                &mkv.display().to_string(),
                &[chapter("OP", 0)],
                &env,
                &runner,
            )
            .unwrap_err();
            assert!(error.starts_with(expected), "{error}");
            assert_eq!(runner.calls.lock().unwrap().len(), 1);
            assert_eq!(std::fs::read_dir(root.join("cache")).unwrap().count(), 0);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn apply_chapters_fails_without_touching_target_on_bad_input() {
        let root = temp_root("apply-bad");
        let mkv = root.join("movie.mkv");
        touch_mkv(&mkv);
        let tool = root.join("mkvpropedit");
        touch_tool(&tool);
        let mut env = MkvpropeditEnv::for_test(vec![], vec![]);
        env.override_path = Some(tool);
        let runner = MockRunner::ok();
        let error = apply_chapters(
            &mkv.display().to_string(),
            &[chapter("A", 1), chapter("B", 1)],
            &env,
            &runner,
        )
        .unwrap_err();
        assert!(error.starts_with("[CHAPTER_TIME_INVALID]"), "got: {error}");
        assert!(runner.calls.lock().expect("calls").is_empty());
        assert_eq!(std::fs::read(&mkv).expect("mkv"), b"matroska-stub");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_chapters_reports_tool_failure() {
        let root = temp_root("apply-fail");
        let mkv = root.join("movie.mkv");
        touch_mkv(&mkv);
        let tool = root.join("mkvpropedit");
        touch_tool(&tool);
        let mut env = MkvpropeditEnv::for_test(vec![], vec![]);
        env.override_path = Some(tool);
        env.cache_dir = Some(root.join("cache"));
        let error = apply_chapters(
            &mkv.display().to_string(),
            &[chapter("A", 0)],
            &env,
            &MockRunner::failed(2),
        )
        .unwrap_err();
        assert!(error.starts_with("[MKVPROPEDIT_FAILED]"), "got: {error}");
        assert!(error.contains("boom"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_mkv_path_rejects_relative_and_missing() {
        assert!(validate_mkv_path("relative.mkv").is_err());
        assert!(validate_mkv_path("").is_err());
        let root = temp_root("apply-mkv");
        let mkv = root.join("movie.mkv");
        touch_mkv(&mkv);
        assert!(validate_mkv_path(&mkv.display().to_string()).is_ok());
        assert!(validate_mkv_path(&root.display().to_string()).is_err());
        let txt = root.join("movie.txt");
        std::fs::write(&txt, b"x").expect("txt");
        assert!(validate_mkv_path(&txt.display().to_string())
            .unwrap_err()
            .starts_with("[MKV_UNSUPPORTED]"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn system_runner_is_available_to_production_callers() {
        // A compile-level check that the production runner implements the trait.
        let _runner: &dyn CommandRunner = &SystemCommandRunner;
    }
}
