//! Desktop/WebUI adapter. The shared core owns the plan, media processing, progress,
//! staging and publication. Only application-wide MKV reservations and managed tool
//! integrity belong to this adapter.

use super::{apply, coded};
use crate::deps::CancelToken;
use blushift_core::chapter::split as core_split;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;

pub use core_split::{
    EOF_TOLERANCE_NS, MAX_SPLIT_RANGES_PER_SEGMENT, MAX_SPLIT_SEGMENTS, MKV_SPLIT_PROGRESS_EVENT,
    MKVMERGE_ENV_OVERRIDE, MKVMERGE_ENV_OVERRIDE_PATH, MKVMERGE_EXE, MKVMERGE_TIMEOUT,
    MkvSplitOutputFileDto, MkvSplitPlan, MkvSplitProgressDto, MkvSplitRequestDto,
    MkvSplitResultDto, MkvmergeEnv, MkvmergeLocation, MkvmergeSource, PlannedSplitRange,
    PlannedSplitSegment, SplitRangeInputDto, SplitSegmentInputDto, parse_mkvmerge_progress,
    validate_and_build_plan,
};

pub(super) fn for_propedit(env: &apply::MkvpropeditEnv) -> MkvmergeEnv {
    MkvmergeEnv::from_propedit_env(&blushift_core::chapter::apply::MkvpropeditEnv {
        override_path: env.override_path.clone(),
        configured_directory: env.configured_directory.clone(),
        program_dirs: env.program_dirs.clone(),
        path_dirs: env.path_dirs.clone(),
        deps_roots: env.deps_roots.clone(),
        registry_dirs: env.registry_dirs.clone(),
        cache_dir: env.cache_dir.clone(),
    })
}

pub fn resolve_mkvmerge(env: &MkvmergeEnv) -> Result<MkvmergeLocation, String> {
    let location = core_split::resolve_mkvmerge(env)?;
    super::tool_directory::verify_managed(&location.path, &env.deps_roots)?;
    Ok(location)
}

/// Windows 路径比较用的规范化文本（小写、统一 `\`、去 `\\?\` 前缀、去尾部分隔符）。
#[cfg(windows)]
fn normalize_path_for_compare(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(text.as_str());
    stripped.trim_end_matches('\\').to_lowercase()
}

/// POSIX 路径比较用的规范化文本：**保留大小写**（Linux 文件系统区分大小写），只去掉结尾 `/`
/// （根目录 `/` 保留）。
///
/// 不能沿用 Windows 的 `to_lowercase()`：`/home/me/A.mkv` 与 `/home/me/a.mkv` 在 Linux 上是
/// 两个不同文件，误判相同会把合法的输出文件名当成「覆盖源文件」拒绝。
#[cfg(not(windows))]
fn normalize_path_for_compare(path: &Path) -> String {
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum MkvFileKey {
    Path(String),
    Identity(u64, u128),
}

const MKV_BUSY: &str = "MKV_BUSY";
static ACTIVE_MKV_FILES: Mutex<BTreeSet<MkvFileKey>> = Mutex::new(BTreeSet::new());

/// Reserve MKV paths for one engine operation without holding the mutex during file I/O.
pub(super) struct MkvOperationGuard(BTreeSet<MkvFileKey>);

impl MkvOperationGuard {
    pub(super) fn try_acquire(path: &Path) -> Result<Self, String> {
        let mut guard = Self(BTreeSet::new());
        guard.reserve([path])?;
        Ok(guard)
    }

    fn reserve<'a>(&mut self, paths: impl IntoIterator<Item = &'a Path>) -> Result<(), String> {
        let paths: Vec<_> = paths
            .into_iter()
            .map(|path| (path, mkv_file_keys(path)))
            .collect();
        let mut active = ACTIVE_MKV_FILES
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for (path, keys) in &paths {
            if keys
                .iter()
                .any(|key| active.contains(key) && !self.0.contains(key))
            {
                return Err(coded(
                    MKV_BUSY,
                    format!(
                        "MKV 正在写入章节或分割（{}）。请等待当前任务完成后重试。",
                        path.display()
                    ),
                ));
            }
        }
        self.0.extend(paths.into_iter().flat_map(|(_, keys)| keys));
        active.extend(self.0.iter().cloned());
        Ok(())
    }
}

impl Drop for MkvOperationGuard {
    fn drop(&mut self) {
        let mut active = ACTIVE_MKV_FILES
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for key in &self.0 {
            active.remove(key);
        }
    }
}

fn mkv_file_keys(path: &Path) -> Vec<MkvFileKey> {
    let mut keys = vec![MkvFileKey::Path(normalize_path_for_compare(path))];
    // The directory entry stays reserved when a split creates or replaces it.
    if let Some((parent, name)) = path
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(path.file_name())
    {
        keys.push(MkvFileKey::Path(normalize_path_for_compare(
            &parent.join(name),
        )));
    }
    if let Ok(canonical) = path.canonicalize() {
        keys.push(MkvFileKey::Path(normalize_path_for_compare(&canonical)));
    }
    keys.extend(mkv_file_identity(path));
    keys
}

#[cfg(unix)]
fn mkv_file_identity(path: &Path) -> Option<MkvFileKey> {
    use std::os::unix::fs::MetadataExt;

    let metadata = path.metadata().ok()?;
    Some(MkvFileKey::Identity(
        metadata.dev(),
        u128::from(metadata.ino()),
    ))
}

#[cfg(windows)]
fn mkv_file_identity(path: &Path) -> Option<MkvFileKey> {
    use std::ffi::c_void;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, RawHandle};

    #[repr(C)]
    struct FileIdInfo {
        volume_serial_number: u64,
        file_id: [u8; 16],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: RawHandle,
            class: i32,
            info: *mut c_void,
            size: u32,
        ) -> i32;
    }

    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_ID_INFO_CLASS: i32 = 18;
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)
        .ok()?;
    let mut info = FileIdInfo {
        volume_serial_number: 0,
        file_id: [0; 16],
    };
    // SAFETY: the open handle and writable FILE_ID_INFO buffer live through this call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ID_INFO_CLASS,
            (&mut info as *mut FileIdInfo).cast(),
            std::mem::size_of::<FileIdInfo>() as u32,
        )
    };
    (ok != 0 && info.file_id != [0; 16]).then_some(MkvFileKey::Identity(
        info.volume_serial_number,
        u128::from_le_bytes(info.file_id),
    ))
}

#[cfg(not(any(unix, windows)))]
fn mkv_file_identity(_path: &Path) -> Option<MkvFileKey> {
    None
}

pub fn run_mkv_split(
    request: &MkvSplitRequestDto,
    env: &MkvmergeEnv,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(MkvSplitProgressDto),
) -> Result<MkvSplitResultDto, String> {
    let source = apply::validate_mkv_path(&request.source_mkv)?;
    let mut guard = MkvOperationGuard::try_acquire(&source)?;
    core_split::run_mkv_split_guarded(request, env, cancel.flag(), progress, |plan, tool| {
        super::tool_directory::verify_managed(&tool.path, &env.deps_roots)?;
        guard.reserve(plan.segments.iter().map(|s| s.target_path.as_path()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chapter_menu::apply::MAX_CHAPTER_START_NS;
    use crate::deps::smoke::{CommandRunner, SystemCommandRunner};
    use crate::deps::test_support::TempDir;
    use std::time::Duration;

    fn ns(seconds: u64) -> u64 {
        seconds * 1_000_000_000
    }

    /// 测试夹具：Unix 上给假 mkvmerge 加可执行位（core 的可执行检查要求 `0o111`）。
    #[allow(dead_code)]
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

    fn range(start_s: u64, end_s: Option<u64>) -> SplitRangeInputDto {
        SplitRangeInputDto {
            start_ns: ns(start_s),
            end_ns: end_s.map(ns),
        }
    }

    fn segment(file_name: &str, ranges: Vec<SplitRangeInputDto>) -> SplitSegmentInputDto {
        SplitSegmentInputDto {
            file_name: file_name.to_string(),
            ranges,
        }
    }

    /// 源 MKV 在 `<root>/source.mkv`，输出目录 `<root>/out`。
    fn fixture(root: &TempDir, segments: Vec<SplitSegmentInputDto>) -> MkvSplitRequestDto {
        let source = root.write("source.mkv", b"matroska-stub");
        let output = root.mkdir("out");
        MkvSplitRequestDto {
            source_mkv: source.to_string_lossy().into_owned(),
            output_dir: output.to_string_lossy().into_owned(),
            segments,
            total_duration_ns: None,
            true_hd_preroll: false,
            overwrite: false,
        }
    }

    fn write_mkv_duration_ms(root: &TempDir, duration_ms: f32) {
        // EBML DocType, unknown-size Segment, and Info with a float Duration.
        let mut header = vec![0x1a, 0x45, 0xdf, 0xa3, 0x8b, 0x42, 0x82, 0x88];
        header.extend_from_slice(b"matroska");
        header.extend_from_slice(&[
            0x18, 0x53, 0x80, 0x67, 0xff, 0x15, 0x49, 0xa9, 0x66, 0x87, 0x44, 0x89, 0x84,
        ]);
        header.extend_from_slice(&duration_ms.to_be_bytes());
        root.write("source.mkv", &header);
    }

    // ── 进度解析 ──────────────────────────────────────────────────────────

    #[test]
    fn path_normalization_matches_platform_case_semantics() {
        #[cfg(windows)]
        {
            assert_eq!(
                normalize_path_for_compare(Path::new(r"C:\Media\Movie.MKV")),
                r"c:\media\movie.mkv"
            );
            assert_eq!(
                normalize_path_for_compare(Path::new(r"\\?\C:\Media\")),
                r"c:\media"
            );
            assert_eq!(
                normalize_path_for_compare(Path::new("C:/Media")),
                r"c:\media"
            );
        }
        #[cfg(not(windows))]
        {
            // POSIX 区分大小写：不能把 A.mkv 与 a.mkv 当成同一文件。
            assert_eq!(
                normalize_path_for_compare(Path::new("/home/me/Movie.MKV")),
                "/home/me/Movie.MKV"
            );
            assert_eq!(
                normalize_path_for_compare(Path::new("/home/me/")),
                "/home/me"
            );
            assert_eq!(normalize_path_for_compare(Path::new("/")), "/");
            assert_ne!(
                normalize_path_for_compare(Path::new("/home/me/a.mkv")),
                normalize_path_for_compare(Path::new("/home/me/A.mkv"))
            );
        }
    }

    #[test]
    fn progress_parser_handles_english_chinese_and_carriage_returns() {
        assert_eq!(parse_mkvmerge_progress("Progress: 42%"), Some(42));
        assert_eq!(parse_mkvmerge_progress("Progress: 0%"), Some(0));
        assert_eq!(parse_mkvmerge_progress("Progress: 100%"), Some(100));
        assert_eq!(parse_mkvmerge_progress("进度: 7%"), Some(7));
        assert_eq!(parse_mkvmerge_progress("进度：7%"), Some(7));
        assert_eq!(parse_mkvmerge_progress("\rProgress: 100%"), Some(100));
        assert_eq!(
            parse_mkvmerge_progress("Progress: 5%\rProgress: 42%\r"),
            Some(42)
        );
        // 夹紧上限，绝不返回 > 100。
        assert_eq!(parse_mkvmerge_progress("Progress: 150%"), Some(100));
        assert_eq!(parse_mkvmerge_progress("Progress: 99999999999%"), Some(100));
        // 非进度行 / 缺 % / 缺数字 → None。
        assert_eq!(
            parse_mkvmerge_progress("Multiplexing took 2 seconds."),
            None
        );
        assert_eq!(parse_mkvmerge_progress("Progress: 42"), None);
        assert_eq!(parse_mkvmerge_progress("Progress: %"), None);
        assert_eq!(parse_mkvmerge_progress(""), None);
        assert_eq!(parse_mkvmerge_progress("进度 42%"), None);
    }

    // ── 工具发现 ──────────────────────────────────────────────────────────

    #[test]
    fn mkvmerge_discovery_respects_priority_and_reports_install_hint() {
        let root = TempDir::new("split-discovery");
        let program_files = root.mkdir("programfiles");
        let tool = root.write(&format!("programfiles/MKVToolNix/{MKVMERGE_EXE}"), b"stub");
        make_executable(&tool);
        let path_dir = root.mkdir("bin");
        let path_tool = root.write(&format!("bin/{MKVMERGE_EXE}"), b"stub");
        make_executable(&path_tool);
        let deps_root = root.path().join("deps");
        let deps_tool = root.write(&format!("deps/mkvtoolnix/90.0/{MKVMERGE_EXE}"), b"stub");
        make_executable(&deps_tool);
        let registry_tool = root.write(&format!("registry/{MKVMERGE_EXE}"), b"stub");
        make_executable(&registry_tool);
        let mut env = MkvmergeEnv::for_test(vec![program_files], vec![path_dir]);
        env.deps_roots.push((deps_root, MkvmergeSource::AppDeps));
        env.registry_dirs.push(root.path().join("registry"));

        let location = resolve_mkvmerge(&env).unwrap();
        assert_eq!(location.path, tool);
        assert_eq!(location.source, MkvmergeSource::ProgramFiles);

        env.program_dirs.clear();
        let location = resolve_mkvmerge(&env).unwrap();
        assert_eq!(location.path, path_tool);
        assert_eq!(location.source, MkvmergeSource::Path);

        env.path_dirs.clear();
        let location = resolve_mkvmerge(&env).unwrap();
        assert_eq!(location.path, deps_tool);
        assert_eq!(location.source, MkvmergeSource::AppDeps);

        env.deps_roots.clear();
        let location = resolve_mkvmerge(&env).unwrap();
        assert_eq!(location.path, registry_tool);
        assert_eq!(location.source, MkvmergeSource::Registry);

        // 找不到 → 明确 NOT_FOUND + 安装提示。
        let empty = MkvmergeEnv::for_test(vec![], vec![]);
        let error = resolve_mkvmerge(&empty).unwrap_err();
        assert!(error.starts_with("[MKVMERGE_NOT_FOUND]"), "got: {error}");
        assert!(
            error.contains(apply::MKVTOOLNIX_DOWNLOAD_URL),
            "got: {error}"
        );

        // 显式覆盖不存在：不静默回退到 PATH。
        let mut override_env = MkvmergeEnv::for_test(vec![], vec![root.path().join("bin")]);
        override_env.override_path = Some(root.path().join("missing").join(MKVMERGE_EXE));
        let error = resolve_mkvmerge(&override_env).unwrap_err();
        assert!(error.starts_with("[MKVMERGE_NOT_FOUND]"), "got: {error}");
        assert!(error.contains(MKVMERGE_ENV_OVERRIDE), "got: {error}");
    }

    #[test]
    fn mkvmerge_env_derived_from_propedit_env_maps_sibling_exe() {
        let root = TempDir::new("split-derived-env");
        let mut propedit_env = apply::MkvpropeditEnv::for_test(vec![], vec![]);
        propedit_env.override_path = Some(
            root.path()
                .join(format!("MKVToolNix/{}", apply::MKVPROPEDIT_EXE)),
        );
        let merge_env = for_propedit(&propedit_env);
        assert_eq!(
            merge_env.override_path,
            Some(root.path().join(format!("MKVToolNix/{MKVMERGE_EXE}")))
        );
    }

    // ── 计划构建 ──────────────────────────────────────────────────────────

    #[test]
    fn plan_builds_open_start_and_multi_segment_parts_spec() {
        let root = TempDir::new("split-plan-parts");
        let request = fixture(
            &root,
            vec![
                segment(
                    "Frieren - E01.mkv",
                    vec![range(0, Some(10)), range(20, Some(30))],
                ),
                segment("Frieren - E02.mkv", vec![range(40, Some(50))]),
            ],
        );
        let plan = validate_and_build_plan(&request).expect("plan");
        assert_eq!(plan.segments.len(), 2);
        assert_eq!(plan.segments[0].ranges.len(), 2);
        assert_eq!(
            plan.parts_spec,
            "-00:00:10.000000000,+00:00:20.000000000-00:00:30.000000000,\
             00:00:40.000000000-00:00:50.000000000"
        );
        assert_eq!(plan.segments[0].start_ns(), 0);
        assert_eq!(plan.segments[0].end_ns(), Some(ns(30)));
        assert_eq!(plan.segments[1].start_ns(), ns(40));
        assert_eq!(
            plan.segments[0].target_path,
            plan.output_dir.join("Frieren - E01.mkv")
        );
    }

    #[test]
    fn plan_coalesces_contiguous_ranges_and_promotes_eof_end() {
        let root = TempDir::new("split-plan-coalesce");
        let mut request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10)), range(10, Some(20))]),
                segment("E02.mkv", vec![range(30, Some(60))]),
            ],
        );
        write_mkv_duration_ms(&root, 60_300.0);
        request.total_duration_ns = Some(ns(120));
        let plan = validate_and_build_plan(&request).expect("plan");
        // 同段相邻连续范围合并为一个。
        assert_eq!(plan.segments[0].ranges.len(), 1);
        assert_eq!(
            plan.segments[0].ranges[0],
            PlannedSplitRange {
                start_ns: 0,
                end_ns: Some(ns(20)),
            }
        );
        // 最后一段终点距源 MKV 时长 0.3s，按开放式结尾处理。
        assert_eq!(plan.parts_spec, "-00:00:20.000000000,00:00:30.000000000-");
    }

    #[test]
    fn plan_keeps_explicit_end_when_only_playlist_is_near_eof() {
        let root = TempDir::new("split-plan-explicit-end");
        let mut request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(30, Some(60))]),
            ],
        );
        write_mkv_duration_ms(&root, 120_000.0);
        request.total_duration_ns = Some(ns(60));
        let plan = validate_and_build_plan(&request).expect("plan");
        assert_eq!(
            plan.parts_spec,
            "-00:00:10.000000000,00:00:30.000000000-00:01:00.000000000"
        );
    }

    #[test]
    fn plan_treats_open_end_range_as_final_and_adjacent_boundary_is_allowed() {
        let root = TempDir::new("split-plan-open-end");
        let request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(10, None)]),
            ],
        );
        let plan = validate_and_build_plan(&request).expect("plan");
        assert_eq!(plan.segments[1].end_ns(), None);
        assert_eq!(plan.parts_spec, "-00:00:10.000000000,00:00:10.000000000-");
    }

    #[test]
    fn plan_rejects_noop_full_file_single_segment() {
        let root = TempDir::new("split-plan-noop");
        let request = fixture(&root, vec![segment("whole.mkv", vec![range(0, None)])]);
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_NOOP]"), "got: {error}");

        // 与源 MKV 时长相差 0.5s 以内的终点会按整文件复制处理。
        let near_total = fixture(&root, vec![segment("whole2.mkv", vec![range(0, Some(60))])]);
        write_mkv_duration_ms(&root, 60_200.0);
        let error = validate_and_build_plan(&near_total).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_NOOP]"), "got: {error}");

        // 终点远离总时长 → 是真正的裁剪，允许。
        let mut trimmed = fixture(&root, vec![segment("trim.mkv", vec![range(0, Some(10))])]);
        trimmed.total_duration_ns = Some(ns(120));
        assert!(validate_and_build_plan(&trimmed).is_ok());
    }

    #[test]
    fn plan_rejects_overlapping_or_out_of_order_ranges() {
        let root = TempDir::new("split-plan-order");
        let overlap = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(5, Some(15))]),
            ],
        );
        let error = validate_and_build_plan(&overlap).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("重叠"), "got: {error}");

        let after_open_end = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, None)]),
                segment("E02.mkv", vec![range(10, Some(20))]),
            ],
        );
        let error = validate_and_build_plan(&after_open_end).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("开放式"), "got: {error}");

        let zero_length = fixture(&root, vec![segment("E01.mkv", vec![range(10, Some(10))])]);
        assert!(
            validate_and_build_plan(&zero_length)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        let beyond_limit = fixture(
            &root,
            vec![segment(
                "E01.mkv",
                vec![SplitRangeInputDto {
                    start_ns: MAX_CHAPTER_START_NS + 1,
                    end_ns: None,
                }],
            )],
        );
        assert!(
            validate_and_build_plan(&beyond_limit)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );
    }

    #[test]
    fn plan_bounds_start_and_end_using_source_duration() {
        let root = TempDir::new("split-plan-beyond-duration");
        let mut request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(60, None)]),
            ],
        );
        write_mkv_duration_ms(&root, 60_000.0);
        request.total_duration_ns = Some(ns(100));
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("第 2 段第 1 个范围起点 00:01:00.000000000"));
        assert!(error.contains("源 MKV 时长 00:01:00.000000000"));

        request.total_duration_ns = Some(ns(60));
        request.segments = vec![segment("E03.mkv", vec![range(0, Some(5000))])];
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_INPUT_INVALID]"));
        assert!(error.contains("第 1 段第 1 个范围终点 01:23:20.000000000"));

        request.total_duration_ns = Some(ns(30));
        request.segments = vec![segment("E04.mkv", vec![range(59, None)])];
        let plan = validate_and_build_plan(&request).expect("open-ended final segment");
        assert_eq!(plan.source_duration_ns, Some(ns(60)));
        assert_eq!(plan.segments[0].end_ns(), None);
        assert_eq!(plan.parts_spec, "00:00:59.000000000-");

        root.write("source.mkv", b"matroska-stub");
        let plan = validate_and_build_plan(&request).expect("unknown source duration");
        assert_eq!(plan.source_duration_ns, None);
        assert_eq!(plan.parts_spec, "00:00:59.000000000-");
    }

    #[test]
    fn plan_rejects_invalid_file_names_and_duplicates() {
        let root = TempDir::new("split-plan-names");
        let request = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(10))])]);

        for bad_name in [
            "",
            "   ",
            "E01",
            "E01.mkv\\E02.mkv",
            "E01/E02.mkv",
            "E01?.mkv",
            "E01*.mkv",
            "E01:2.mkv",
            "E01\".mkv",
            "E01<.mkv",
            "E01>.mkv",
            "E01|.mkv",
            ".",
            "..",
            "E01.mkv.",
            "E01\n.mkv",
        ] {
            let mut candidate = request.clone();
            candidate.segments[0].file_name = bad_name.to_string();
            let error = validate_and_build_plan(&candidate).unwrap_err();
            assert!(
                error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
                "bad name {bad_name:?} got: {error}"
            );
        }

        // > 200 字符。
        let mut long_name = request.clone();
        long_name.segments[0].file_name = format!("{}.mkv", "a".repeat(197));
        assert!(
            validate_and_build_plan(&long_name)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 大小写不敏感重复。
        let mut duplicate = request.clone();
        duplicate
            .segments
            .push(segment("e01.MKV", vec![range(10, Some(20))]));
        let error = validate_and_build_plan(&duplicate).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("重复"), "got: {error}");

        // trim 后合法名称按 trim 后的名字落盘。
        let mut padded = request.clone();
        padded.segments[0].file_name = "  E01.mkv  ".to_string();
        let plan = validate_and_build_plan(&padded).expect("trimmed name");
        assert_eq!(plan.segments[0].file_name, "E01.mkv");
    }

    #[test]
    fn plan_never_targets_the_source_mkv() {
        let root = TempDir::new("split-plan-source");
        let output_dir = root.mkdir("out");
        let source = root.write("out/Movie.mkv", b"matroska-stub");
        let request = MkvSplitRequestDto {
            source_mkv: source.to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            segments: vec![segment("Movie.mkv", vec![range(0, Some(10))])],
            total_duration_ns: None,
            true_hd_preroll: false,
            overwrite: false,
        };
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("源文件"), "got: {error}");
    }

    #[test]
    fn plan_rejects_existing_targets_without_overwrite() {
        let root = TempDir::new("split-plan-exists");
        let request = fixture(
            &root,
            vec![
                segment("E01.mkv", vec![range(0, Some(10))]),
                segment("E02.mkv", vec![range(10, Some(20))]),
            ],
        );
        root.write("out/E01.mkv", b"old");
        root.write("out/E02.mkv", b"old");
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_EXISTS]"), "got: {error}");
        assert!(error.contains("E01.mkv"), "got: {error}");
        assert!(error.contains("E02.mkv"), "got: {error}");

        let mut overwrite = request.clone();
        overwrite.overwrite = true;
        assert!(validate_and_build_plan(&overwrite).is_ok());
    }

    #[test]
    fn plan_validates_output_dir_and_counts() {
        let root = TempDir::new("split-plan-counts");
        let base = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(10))])]);

        for bad_dir in [
            "",
            "   ",
            "relative\\out",
            "C:\\temp\\bad\0dir",
            "-C:\\temp\\out",
        ] {
            let mut candidate = base.clone();
            candidate.output_dir = bad_dir.to_string();
            let error = validate_and_build_plan(&candidate).unwrap_err();
            assert!(
                error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
                "bad dir {bad_dir:?} got: {error}"
            );
        }
        // 已存在但不是目录。
        let file_as_dir = root.write("out-file", b"x");
        let mut candidate = base.clone();
        candidate.output_dir = file_as_dir.to_string_lossy().into_owned();
        assert!(
            validate_and_build_plan(&candidate)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 0 段。
        let mut empty = base.clone();
        empty.segments.clear();
        assert!(
            validate_and_build_plan(&empty)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 超过 MAX_SPLIT_SEGMENTS。
        let mut too_many = base.clone();
        too_many.segments = (0..=MAX_SPLIT_SEGMENTS)
            .map(|index| {
                segment(
                    &format!("seg-{index}.mkv"),
                    vec![range(index as u64 * 2, Some(index as u64 * 2 + 1))],
                )
            })
            .collect();
        assert!(
            validate_and_build_plan(&too_many)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 分段无范围。
        let mut no_ranges = base.clone();
        no_ranges.segments[0].ranges.clear();
        assert!(
            validate_and_build_plan(&no_ranges)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 单段范围数 > 64。
        let mut too_many_ranges = base.clone();
        too_many_ranges.segments = vec![segment(
            "E01.mkv",
            (0..=MAX_SPLIT_RANGES_PER_SEGMENT)
                .map(|index| range(index as u64 * 2, Some(index as u64 * 2 + 1)))
                .collect(),
        )];
        assert!(
            validate_and_build_plan(&too_many_ranges)
                .unwrap_err()
                .starts_with("[MKV_SPLIT_INPUT_INVALID]")
        );

        // 64 个范围允许（用 `+` 合并进同一文件）。
        let mut max_ranges = too_many_ranges;
        max_ranges.segments[0].ranges.pop();
        let plan = validate_and_build_plan(&max_ranges).expect("64 ranges");
        assert_eq!(plan.segments[0].ranges.len(), 64);
        assert_eq!(plan.parts_spec.matches('+').count(), 63);
    }

    #[test]
    fn plan_rejects_parts_spec_over_command_line_budget() {
        let root = TempDir::new("split-plan-spec-budget");
        let mut request = fixture(&root, vec![segment("E00.mkv", vec![range(0, Some(1))])]);
        // 200 段 × 3 个范围 ≈ 23k 字符（> 20k 预算）。
        let mut segments = Vec::new();
        for segment_index in 0..MAX_SPLIT_SEGMENTS {
            let ranges = (0..3)
                .map(|range_index| {
                    let index = segment_index * 3 + range_index;
                    range(index as u64 * 2, Some(index as u64 * 2 + 1))
                })
                .collect();
            segments.push(segment(&format!("E{segment_index:03}.mkv"), ranges));
        }
        request.segments = segments;
        let error = validate_and_build_plan(&request).unwrap_err();
        assert!(
            error.starts_with("[MKV_SPLIT_INPUT_INVALID]"),
            "got: {error}"
        );
        assert!(error.contains("parts 参数长度"), "got: {error}");
    }

    #[test]
    fn plan_reports_missing_or_relative_source_with_existing_codes() {
        let root = TempDir::new("split-plan-source-errors");
        let request = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(10))])]);

        let mut missing = request.clone();
        missing.source_mkv = root
            .path()
            .join("missing.mkv")
            .to_string_lossy()
            .into_owned();
        assert!(
            validate_and_build_plan(&missing)
                .unwrap_err()
                .starts_with("[MKV_NOT_FOUND]")
        );

        let mut relative = request;
        relative.source_mkv = "relative/source.mkv".to_string();
        assert!(
            validate_and_build_plan(&relative)
                .unwrap_err()
                .starts_with("[MKV_INPUT_INVALID]")
        );
    }

    #[test]
    fn split_rejects_reserved_source_or_overwrite_target() {
        let root = TempDir::new("split-busy");
        let mut request = fixture(&root, vec![segment("E01.mkv", vec![range(0, Some(10))])]);
        request.overwrite = true;
        let source = Path::new(&request.source_mkv);
        let output = root.write("out/E01.mkv", b"existing MKV");
        let tool = root.write(MKVMERGE_EXE, b"stub");
        make_executable(&tool);
        let mut env = MkvmergeEnv::for_test(vec![], vec![]);
        env.override_path = Some(tool);
        let cancel = CancelToken::new();

        for busy in [source, output.as_path()] {
            let _guard = MkvOperationGuard::try_acquire(busy).unwrap();
            let error = run_mkv_split(&request, &env, &cancel, &mut |_| {}).unwrap_err();
            assert!(error.starts_with("[MKV_BUSY]"), "got: {error}");
        }

        assert!(MkvOperationGuard::try_acquire(source).is_ok());
        assert_eq!(std::fs::read(&output).unwrap(), b"existing MKV");
        assert_eq!(std::fs::read_dir(&request.output_dir).unwrap().count(), 1);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn mkv_reservation_conflicts_with_hard_links() {
        let root = TempDir::new("mkv-busy-alias");
        let source = root.write("source.mkv", b"matroska-stub");
        let alias = root.path().join("alias.mkv");
        std::fs::hard_link(&source, &alias).unwrap();
        let _guard = MkvOperationGuard::try_acquire(&source).unwrap();

        let conflict = MkvOperationGuard::try_acquire(&alias);
        assert!(matches!(conflict, Err(error) if error.starts_with("[MKV_BUSY]")));
        let unrelated = root.write("unrelated.mkv", b"matroska-stub");
        assert!(MkvOperationGuard::try_acquire(&unrelated).is_ok());
    }

    // ── 真实 mkvmerge 集成（默认 ignore） ─────────────────────────────────

    /// 真实 mkvmerge 分割（默认 ignore；设置 `BLUSHIFT_MKVSPLIT_INTEGRATION=1`）。
    ///
    /// 用最小 WAV 造一个 3 秒 Matroska，验证：
    /// - 两段输出按 `part-001/002.mkv` 生成并 rename 到目标；
    /// - 单段输出走 `part.mkv` 回退（mkvmerge 单输出不加 `-001` 后缀）；
    /// - 开放式结尾可正常切到 EOF；进度事件覆盖 splitting/done；staging 已清理。
    #[test]
    #[ignore = "需要已安装 MKVToolNix（mkvmerge）；默认不随测试运行"]
    fn real_mkvmerge_split_roundtrip_when_enabled() {
        if std::env::var("BLUSHIFT_MKVSPLIT_INTEGRATION")
            .ok()
            .as_deref()
            != Some("1")
        {
            eprintln!("跳过：未设置 BLUSHIFT_MKVSPLIT_INTEGRATION=1");
            return;
        }
        let env = MkvmergeEnv::from_process();
        let tool = match resolve_mkvmerge(&env) {
            Ok(tool) => tool,
            Err(error) => {
                eprintln!("跳过：{error}");
                return;
            }
        };
        let root = TempDir::new("split-live");
        // 3 秒 8 kHz 8-bit mono PCM WAV（仅用于生成合法 Matroska）。
        let samples = vec![0u8; 24_000];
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
        let source = root.path().join("source.mkv");
        let runner = SystemCommandRunner;
        let mut merge_args: Vec<&str> = Vec::new();
        if blushift_core::chapter::split::MKVMERGE_USES_UI_LANGUAGE_EN {
            merge_args.extend(["--ui-language", "en"]);
        }
        merge_args.extend([
            "-o",
            source.to_str().unwrap(),
            "--no-date",
            wav_path.to_str().unwrap(),
        ]);
        let merge = runner
            .run_version(&tool.path, &merge_args, Duration::from_secs(60))
            .expect("mkvmerge spawn");
        assert_eq!(
            merge.status_code,
            Some(0),
            "mkvmerge 造源失败：{}",
            merge.combined()
        );

        let output_dir = root.mkdir("out");
        let request = MkvSplitRequestDto {
            source_mkv: source.to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            segments: vec![
                segment("E01.mkv", vec![range(0, Some(1))]),
                segment("E02.mkv", vec![range(2, None)]),
            ],
            total_duration_ns: Some(ns(3)),
            true_hd_preroll: false,
            overwrite: false,
        };
        let mut events: Vec<MkvSplitProgressDto> = Vec::new();
        let result = run_mkv_split(&request, &env, &CancelToken::new(), &mut |event| {
            events.push(event);
        })
        .expect("run split");
        assert_eq!(result.outputs.len(), 2, "{result:?}");
        assert_eq!(result.parts_spec, "-00:00:01.000000000,00:00:02.000000000-");
        for output in &result.outputs {
            let path = output_dir.join(&output.file_name);
            assert!(path.is_file(), "缺少输出：{}", path.display());
            assert!(output.size_bytes > 0);
            assert_eq!(path.metadata().unwrap().len(), output.size_bytes);
            assert!(output.measured_duration_ns.is_some());
            assert_eq!(
                output.measured_duration_ns,
                core_split::read_mkv_duration_ns(&path)
            );
        }
        assert_eq!(result.outputs[0].start_ns, 0);
        assert_eq!(result.outputs[0].end_ns, Some(ns(1)));
        assert_eq!(result.outputs[0].duration_ns, Some(ns(1)));
        assert_eq!(result.outputs[1].end_ns, None);
        let source_ns = core_split::read_mkv_duration_ns(&source).expect("源 MKV 时长");
        assert!(source_ns.abs_diff(ns(3)) <= 1_000_000, "{source_ns}");
        assert_eq!(result.outputs[1].duration_ns, Some(source_ns - ns(2)));
        assert!(events.iter().any(|event| event.phase == "splitting"));
        assert!(events.last().is_some_and(|event| event.phase == "done"));
        // staging 已清理，只剩两个输出。
        let leftovers: Vec<String> = std::fs::read_dir(&output_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers.len(), 2, "staging 未清理：{leftovers:?}");
        assert!(
            leftovers
                .iter()
                .all(|name| !name.starts_with(".blushift-split-")),
            "staging 未清理：{leftovers:?}"
        );

        // 单段单输出：mkvmerge 不产生 `-001` 后缀，必须回退到 `part.mkv`。
        let single_request = MkvSplitRequestDto {
            source_mkv: source.to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            segments: vec![segment("E03.mkv", vec![range(0, Some(1))])],
            total_duration_ns: Some(ns(3)),
            true_hd_preroll: false,
            overwrite: false,
        };
        let single = run_mkv_split(&single_request, &env, &CancelToken::new(), &mut |_event| {})
            .expect("single split");
        assert_eq!(single.outputs.len(), 1);
        assert!(output_dir.join("E03.mkv").is_file());
    }
}
