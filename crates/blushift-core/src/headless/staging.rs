//! Atomic staging layout for headless jobs.
//!
//! All products are first written to `<outputDir>/_incoming/<name>` and only renamed into the
//! final directory after success. Failures/cancellations move a non-empty staging tree to
//! `<outputDir>/_failed/<name>` (empty staging directories are deleted). Media servers never
//! see half-written files.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::{codes, session_date, time_token, timestamp_token};

/// Atomic staging directory name (media servers ignore this prefix).
pub const INCOMING_DIR_NAME: &str = "_incoming";
/// Failed/cancelled product directory name.
pub const FAILED_DIR_NAME: &str = "_failed";
/// One GiB in bytes (thresholds use binary units as documented).
pub const GIB_BYTES: u64 = 1024 * 1024 * 1024;
/// Blu-ray automatic threshold (55 GiB).
pub const AUTO_BD_BYTES: u64 = 55 * GIB_BYTES;
/// UHD Blu-ray automatic threshold (100 GiB).
pub const AUTO_UHD_BYTES: u64 = 100 * GIB_BYTES;
/// DVD automatic threshold (10 GiB).
pub const AUTO_DVD_BYTES: u64 = 10 * GIB_BYTES;
/// Audio CD automatic threshold (2 GiB).
pub const AUTO_CD_BYTES: u64 = 2 * GIB_BYTES;
/// Maximum characters in a staging / backup label.
///
/// Must match `app/src-tauri/src/headless_daemon/controller.rs`'s
/// `BACKUP_LABEL_MAX_CHARS = 48` so Windows and Linux headless jobs never drift on long
/// disc labels.
pub const MAX_STAGING_LABEL_CHARS: usize = 48;

/// Disc kind relevant to headless staging / space thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscKind {
    Cd,
    Dvd,
    BluRay,
    Uhd,
}

impl DiscKind {
    /// Stable token (`cd` / `dvd` / `bd` / `uhd`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cd => "cd",
            Self::Dvd => "dvd",
            Self::BluRay => "bd",
            Self::Uhd => "uhd",
        }
    }

    /// Human label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Cd => "Audio CD",
            Self::Dvd => "DVD",
            Self::BluRay => "Blu-ray",
            Self::Uhd => "UHD Blu-ray",
        }
    }
}

/// Minimum free space required before a daemon job may start.
///
/// - CD: 2 GiB; DVD: 10 GiB; Blu-ray: 55 GiB; UHD: 100 GiB.
pub fn auto_min_free_bytes(kind: DiscKind) -> u64 {
    match kind {
        DiscKind::Cd => AUTO_CD_BYTES,
        DiscKind::Dvd => AUTO_DVD_BYTES,
        DiscKind::BluRay => AUTO_BD_BYTES,
        DiscKind::Uhd => AUTO_UHD_BYTES,
    }
}

/// Automatic threshold, raised to 115% of a known disc size for video discs.
pub fn required_free_bytes(kind: DiscKind, known_size_bytes: Option<u64>) -> u64 {
    let auto = auto_min_free_bytes(kind);
    match (kind, known_size_bytes) {
        (DiscKind::BluRay | DiscKind::Uhd, Some(size)) => auto.max(size.saturating_mul(115) / 100),
        _ => auto,
    }
}

/// Human-readable GiB (logs / error messages).
pub fn describe_gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB_BYTES as f64)
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// Atomic staging root: `<outputDir>/_incoming`.
pub fn incoming_root(output: &Path) -> PathBuf {
    output.join(INCOMING_DIR_NAME)
}

/// Failed-product root: `<outputDir>/_failed`.
pub fn failed_root(output: &Path) -> PathBuf {
    output.join(FAILED_DIR_NAME)
}

fn sanitize_text(raw: &str, fallback: &str, max_chars: usize) -> String {
    let mut cleaned = String::new();
    let mut last_was_space = false;
    for ch in raw.trim().chars() {
        let invalid =
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
        let replacement = if invalid { '_' } else { ch };
        if replacement.is_whitespace() {
            if !last_was_space && !cleaned.is_empty() {
                cleaned.push(' ');
                last_was_space = true;
            }
        } else {
            cleaned.push(replacement);
            last_was_space = false;
        }
    }
    let cleaned = cleaned
        .trim_matches(|ch: char| ch == ' ' || ch == '.')
        .to_string();
    if cleaned.is_empty() {
        return fallback.to_string();
    }
    let limited: String = cleaned.chars().take(max_chars).collect();
    let limited = limited.trim().to_string();
    if limited.is_empty() {
        return fallback.to_string();
    }
    // Windows 设备保留名（`CON`/`NUL`/`COM1`…）即使带扩展名也不能作为文件名；
    // 与 app/src-tauri（headless_daemon::controller）保持一致：前缀 `_`。
    if is_windows_reserved_device_name(&limited) {
        return format!("_{limited}");
    }
    limited
}

/// Windows 保留设备名判定（大小写不敏感；只比较点号前的主名，`CON.txt` 同样命中）。
///
/// 与 `app/src-tauri/src/headless_daemon/controller.rs::is_reserved_windows_name`
/// 保持同一规则，保证 GUI/headless 输出目录名跨平台一致。
fn is_windows_reserved_device_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim()
        .to_ascii_uppercase();
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = base.as_bytes();
    bytes.len() == 4
        && (base.starts_with("COM") || base.starts_with("LPT"))
        && matches!(bytes[3], b'1'..=b'9')
}

/// Volume label → filesystem-safe name (CJK/Latin/digits kept; invalid chars become `_`;
/// capped at [`MAX_STAGING_LABEL_CHARS`] characters).
pub fn sanitize_label(raw: Option<&str>, kind: DiscKind) -> String {
    let fallback = match kind {
        DiscKind::Dvd => "DVD",
        DiscKind::BluRay => "BD",
        DiscKind::Uhd => "UHD",
        DiscKind::Cd => "CD",
    };
    match raw {
        Some(raw) => sanitize_text(raw, fallback, MAX_STAGING_LABEL_CHARS),
        None => fallback.to_string(),
    }
}

/// MusicBrainz album name → filesystem-safe directory name (capped at 120 chars).
pub fn sanitize_album(raw: &str) -> String {
    sanitize_text(raw, "CD", 120)
}

/// Backup/MKV directory base name: `<label>_<YYYYMMDD-HHMMSS>`.
pub fn backup_destination_name(label: Option<&str>, kind: DiscKind, unix_seconds: i64) -> String {
    format!(
        "{}_{}",
        sanitize_label(label, kind),
        timestamp_token(unix_seconds)
    )
}

/// Same-name conflict fallback: append `_2`…`_100`; returns the first non-existing candidate.
pub fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string());
    for index in 2..=100u32 {
        let candidate = parent.join(format!("{name}_{index}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    path.to_path_buf()
}

/// Video staging + final paths: `<label>_<YYYYMMDD-HHMMSS>`.
///
/// The name is checked against `_incoming`, the final directory and the `.reserve` marker so
/// concurrent jobs cannot pick the same staging directory.
pub fn video_destination_paths(
    output: &Path,
    label: Option<&str>,
    kind: DiscKind,
    unix_seconds: i64,
) -> (PathBuf, PathBuf) {
    let base = backup_destination_name(label, kind, unix_seconds);
    let incoming = incoming_root(output);
    for index in 1..=100u32 {
        let name = if index == 1 {
            base.clone()
        } else {
            format!("{base}_{index}")
        };
        let staging = incoming.join(&name);
        let destination = output.join(&name);
        if !staging.exists() && !destination.exists() && !reservation_marker(&staging).exists() {
            return (staging, destination);
        }
    }
    // Extreme case: fall back to a second-resolution unique suffix.
    let fallback = format!("{base}_{unix_seconds}");
    (incoming.join(&fallback), output.join(&fallback))
}

/// Concurrency-safe reservation marker: `_incoming/.<name>.reserve` (`create_new`).
fn reservation_marker(staging: &Path) -> PathBuf {
    let name = staging
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "job".to_string());
    staging
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".{name}.reserve"))
}

fn create_reservation(marker: &Path) -> std::io::Result<()> {
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)?;
    let _ = writeln!(file, "{}", std::process::id());
    Ok(())
}

/// Real task: concurrency-safely reserve a video staging name.
///
/// Returns `(staging, destination, reservation_marker)`; the caller must remove the marker
/// after the job is finalized/quarantined.
pub fn reserve_video_paths(
    output: &Path,
    label: Option<&str>,
    kind: DiscKind,
    unix_seconds: i64,
) -> std::io::Result<(PathBuf, PathBuf, PathBuf)> {
    let base = backup_destination_name(label, kind, unix_seconds);
    let incoming = incoming_root(output);
    std::fs::create_dir_all(&incoming)?;
    for index in 1..=100u32 {
        let name = if index == 1 {
            base.clone()
        } else {
            format!("{base}_{index}")
        };
        let staging = incoming.join(&name);
        let destination = output.join(&name);
        let marker = reservation_marker(&staging);
        match create_reservation(&marker) {
            Ok(()) => {
                if staging.exists() || destination.exists() {
                    let _ = std::fs::remove_file(&marker);
                    continue;
                }
                return Ok((staging, destination, marker));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("无法为 {base} 找到可用的 staging 名称（_2.._100 都被占用）"),
    ))
}

/// Real task: concurrency-safely reserve a CD staging name.
pub fn reserve_cd_staging(output: &Path, unix_seconds: i64) -> std::io::Result<(PathBuf, PathBuf)> {
    let incoming = incoming_root(output);
    std::fs::create_dir_all(&incoming)?;
    let base = format!("CD_{}", timestamp_token(unix_seconds).replace('-', "_"));
    for index in 1..=100u32 {
        let name = if index == 1 {
            base.clone()
        } else {
            format!("{base}_{index}")
        };
        let staging = incoming.join(&name);
        let marker = reservation_marker(&staging);
        match create_reservation(&marker) {
            Ok(()) => {
                if staging.exists() {
                    let _ = std::fs::remove_file(&marker);
                    continue;
                }
                return Ok((staging, marker));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("无法为 {base} 找到可用的 staging 名称（_2.._100 都被占用）"),
    ))
}

/// Audio CD final directory: `<outputDir>/CD/<YYYY-MM-DD>/<albumOrCdName>`.
pub fn cd_destination_path(output: &Path, unix_seconds: i64, album: Option<&str>) -> PathBuf {
    let date = session_date(unix_seconds);
    let name = match album {
        Some(album) if !album.trim().is_empty() => sanitize_album(album),
        _ => format!("CD_{}", time_token(unix_seconds)),
    };
    output.join("CD").join(date).join(name)
}

/// `fs::rename` atomic move; on cross-device (`EXDEV`) fall back to recursive copy + delete.
///
/// Returns `true` when the copy fallback was used (the caller should record a warning).
pub fn move_path(src: &Path, dst: &Path) -> std::io::Result<bool> {
    if !src.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("源路径不存在：{}", src.display()),
        ));
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(false),
        Err(rename_error) => {
            if dst.exists() {
                return Err(rename_error);
            }
            if let Err(copy_error) = copy_path(src, dst) {
                // Remove an incomplete final tree so the media library is never polluted.
                if dst.is_dir() {
                    let _ = std::fs::remove_dir_all(dst);
                } else {
                    let _ = std::fs::remove_file(dst);
                }
                return Err(copy_error);
            }
            let removed = if src.is_dir() {
                std::fs::remove_dir_all(src)
            } else {
                std::fs::remove_file(src)
            };
            removed?;
            Ok(true)
        }
    }
}

fn copy_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_path(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst).map(|_| ())
    }
}

/// Atomic rename into the final directory (serialised uniqueness check).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizedMove {
    pub destination: PathBuf,
    /// `true` = cross-device copy + delete fallback.
    pub copied_fallback: bool,
}

fn path_lock() -> std::sync::MutexGuard<'static, ()> {
    static PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    PATH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Promote staging to `desired` (adds `_2`…`_100` on conflict).
pub fn finalize_staging(desired: &Path, staging: &Path) -> std::io::Result<FinalizedMove> {
    let _guard = path_lock();
    let destination = unique_path(desired);
    let copied_fallback = move_path(staging, &destination)?;
    Ok(FinalizedMove {
        destination,
        copied_fallback,
    })
}

/// Remove an empty staging directory (non-empty / missing paths are untouched).
pub fn remove_dir_if_empty(path: &Path) {
    if let Ok(mut entries) = std::fs::read_dir(path) {
        if entries.next().is_none() {
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// Failure/cancel: move a non-empty staging tree to `<outputDir>/_failed/<name>`; delete an
/// empty directory. Returns the moved path (`None` when there was nothing to keep).
pub fn quarantine_staging(output: &Path, staging: &Path) -> std::io::Result<Option<PathBuf>> {
    if !staging.exists() {
        return Ok(None);
    }
    if staging.is_dir() {
        match std::fs::read_dir(staging) {
            Ok(mut entries) => {
                if entries.next().is_none() {
                    let _ = std::fs::remove_dir(staging);
                    return Ok(None);
                }
            }
            Err(_) => return Ok(None),
        }
    }
    let name = staging
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "failed-job".to_string());
    let _guard = path_lock();
    let target = unique_path(&failed_root(output).join(name));
    move_path(staging, &target)?;
    Ok(Some(target))
}

/// Remove a reservation marker (best effort).
pub fn release_reservation(marker: &Path) {
    let _ = std::fs::remove_file(marker);
}

/// Error code / message helper for callers that need a stable staging failure code.
pub fn staging_move_failed(path: &Path, message: impl std::fmt::Display) -> String {
    super::coded(
        codes::HEADLESS_STAGING_MOVE_FAILED,
        format!(
            "产物已生成但移动到最终目录失败（{}）：{message}",
            path.display()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::temp_root;

    #[test]
    fn auto_thresholds_match_disc_kinds() {
        assert_eq!(AUTO_CD_BYTES, 2 * GIB_BYTES);
        assert_eq!(AUTO_DVD_BYTES, 10 * GIB_BYTES);
        assert_eq!(AUTO_BD_BYTES, 55 * GIB_BYTES);
        assert_eq!(AUTO_UHD_BYTES, 100 * GIB_BYTES);
        assert_eq!(auto_min_free_bytes(DiscKind::Uhd), 100 * GIB_BYTES);
        assert_eq!(auto_min_free_bytes(DiscKind::BluRay), 55 * GIB_BYTES);
        assert_eq!(auto_min_free_bytes(DiscKind::Dvd), 10 * GIB_BYTES);
        assert_eq!(auto_min_free_bytes(DiscKind::Cd), 2 * GIB_BYTES);
        assert_eq!(
            required_free_bytes(DiscKind::BluRay, Some(200 * GIB_BYTES)),
            230 * GIB_BYTES
        );
        assert_eq!(
            required_free_bytes(DiscKind::Uhd, Some(10 * GIB_BYTES)),
            100 * GIB_BYTES
        );
        assert!(describe_gib(AUTO_UHD_BYTES).starts_with("100.0"));
    }

    #[test]
    fn label_sanitization_is_safe_and_bounded() {
        assert_eq!(
            sanitize_label(Some("My/Movie: Disc?"), DiscKind::BluRay),
            "My_Movie_ Disc_"
        );
        assert_eq!(sanitize_label(Some("  ...  "), DiscKind::Dvd), "DVD");
        assert_eq!(sanitize_label(None, DiscKind::Cd), "CD");
        let long = "a".repeat(200);
        assert_eq!(
            sanitize_label(Some(&long), DiscKind::Uhd).chars().count(),
            MAX_STAGING_LABEL_CHARS
        );
        assert_eq!(MAX_STAGING_LABEL_CHARS, 48);
        assert_eq!(
            backup_destination_name(Some(&long), DiscKind::Uhd, 0)
                .chars()
                .count(),
            MAX_STAGING_LABEL_CHARS + 1 + 15
        );
        assert_eq!(sanitize_album("  Album  "), "Album");
        assert_eq!(sanitize_album(""), "CD");
    }

    #[test]
    fn windows_reserved_device_names_are_prefixed_for_cross_platform_parity() {
        // 与 app/src-tauri/headless_daemon/controller.rs 同一规则：前缀 `_`。
        for (raw, expected) in [
            ("CON", "_CON"),
            ("con", "_con"),
            ("NUL", "_NUL"),
            ("PRN", "_PRN"),
            ("AUX", "_AUX"),
            ("COM1", "_COM1"),
            ("LPT9", "_LPT9"),
            ("CON.txt", "_CON.txt"),
            ("NUL.2026", "_NUL.2026"),
            ("com1.mkv", "_com1.mkv"),
            ("CON .txt", "_CON .txt"),
        ] {
            assert_eq!(
                sanitize_label(Some(raw), DiscKind::Dvd),
                expected,
                "reserved name {raw:?}"
            );
        }
        // 非保留名（组合名 / 超范围编号）必须保持原样，不能误加前缀。
        for raw in ["CONSOLE", "COM10", "LPT0", "NULA", "CON_", "MY_CON"] {
            assert_eq!(sanitize_label(Some(raw), DiscKind::Dvd), raw);
        }
        // 清洗后为空时仍使用兜底名，不会被误判为保留名。
        assert_eq!(sanitize_label(Some("  ...  "), DiscKind::Dvd), "DVD");
    }

    #[test]
    fn unique_path_uses_2_to_100_suffixes() {
        let root = temp_root("staging-unique");
        std::fs::create_dir_all(&root).expect("root");
        let base = root.join("Show_20260101-000000");
        assert_eq!(unique_path(&base), base);
        std::fs::create_dir_all(&base).expect("base");
        assert_eq!(unique_path(&base), root.join("Show_20260101-000000_2"));
        std::fs::create_dir_all(root.join("Show_20260101-000000_2")).expect("base2");
        assert_eq!(unique_path(&base), root.join("Show_20260101-000000_3"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn video_destination_paths_check_incoming_final_and_reservations() {
        let root = temp_root("staging-video");
        std::fs::create_dir_all(incoming_root(&root)).expect("incoming");
        let first = video_destination_paths(&root, Some("Disc"), DiscKind::BluRay, 0);
        assert!(first.0.starts_with(incoming_root(&root)));
        assert_eq!(first.1, root.join("Disc_19700101-000000"));
        // An existing staging dir forces `_2`.
        std::fs::create_dir_all(&first.0).expect("staging");
        let second = video_destination_paths(&root, Some("Disc"), DiscKind::BluRay, 0);
        assert_eq!(second.1, root.join("Disc_19700101-000000_2"));
        // A reservation marker is also respected.
        std::fs::create_dir_all(&second.0).expect("staging2");
        let (staging, _, marker) =
            reserve_video_paths(&root, Some("Disc"), DiscKind::BluRay, 0).expect("reserve");
        assert_eq!(
            staging,
            root.join("_incoming").join("Disc_19700101-000000_3")
        );
        assert!(marker.is_file());
        release_reservation(&marker);
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn quarantine_moves_non_empty_and_deletes_empty() {
        let root = temp_root("staging-quarantine");
        std::fs::create_dir_all(incoming_root(&root)).expect("incoming");
        let staging = incoming_root(&root).join("failed_job");
        std::fs::create_dir_all(&staging).expect("staging");
        std::fs::write(staging.join("partial.mkv"), b"partial").expect("partial");
        let moved = quarantine_staging(&root, &staging)
            .expect("quarantine")
            .expect("moved");
        assert!(moved.starts_with(failed_root(&root)));
        assert!(moved.join("partial.mkv").is_file());
        assert!(!staging.exists());

        let empty = incoming_root(&root).join("empty_job");
        std::fs::create_dir_all(&empty).expect("empty");
        assert_eq!(quarantine_staging(&root, &empty).expect("empty"), None);
        assert!(!empty.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finalize_staging_avoids_existing_destination() {
        let root = temp_root("staging-finalize");
        std::fs::create_dir_all(&root).expect("root");
        let staging = incoming_root(&root).join("job");
        std::fs::create_dir_all(&staging).expect("staging");
        std::fs::write(staging.join("a.mkv"), b"a").expect("a");
        let desired = root.join("Finished");
        std::fs::create_dir_all(&desired).expect("existing final");
        let outcome = finalize_staging(&desired, &staging).expect("finalize");
        assert_eq!(outcome.destination, root.join("Finished_2"));
        assert!(outcome.destination.join("a.mkv").is_file());
        assert!(!staging.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn move_path_requires_source() {
        let root = temp_root("staging-move");
        std::fs::create_dir_all(&root).expect("root");
        let error = move_path(&root.join("missing"), &root.join("dst")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cd_destination_layout_is_date_partitioned() {
        let root = temp_root("staging-cd");
        let path = cd_destination_path(&root, 0, Some("Album"));
        assert!(path.starts_with(root.join("CD").join("1970-01-01")));
        assert!(path.ends_with("Album"));
        let unnamed = cd_destination_path(&root, 3_661, None);
        assert!(unnamed.ends_with("CD_010101"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
