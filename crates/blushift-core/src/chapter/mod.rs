//! Chapter tooling: MPLS parsing (timestamp source of truth), Matroska chapter XML +
//! `mkvpropedit` writes, and lossless MPLS-timeline splitting with `mkvmerge`.
//!
//! The module is host-agnostic:
//! - ISO reading goes through [`mpls::IsoPlaylistProvider`]; [`udf_iso`] provides a built-in
//!   pure-Rust UDF 1.02–2.60 reader for `.iso` images, while hosts may still inject their own.
//! - Split cancellation uses `&AtomicBool` instead of a host-specific cancel token.

pub mod apply;
pub mod mpls;
pub mod split;
pub mod udf_iso;

pub use apply::ChapterEntry;
pub use split::{
    MkvSplitOutputFileDto, MkvSplitPlan, MkvSplitProgressDto, MkvSplitRequestDto, MkvSplitResultDto,
};

use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Maximum chapter count accepted by `chapter_apply`.
pub const MAX_CHAPTERS: usize = 500;
/// Maximum characters in one chapter name.
pub const MAX_CHAPTER_NAME_CHARS: usize = 120;
/// Maximum captured stdout/stderr bytes from a tool invocation.
const MAX_COMMAND_CAPTURE_BYTES: u64 = 256 * 1024;

/// Stable error codes shared by the chapter APIs (prefix `[CODE] message`).
pub mod codes {
    pub const MPLS_SOURCE_INVALID: &str = "MPLS_SOURCE_INVALID";
    pub const MPLS_SOURCE_NOT_FOUND: &str = "MPLS_SOURCE_NOT_FOUND";
    pub const MPLS_SOURCE_UNSUPPORTED: &str = "MPLS_SOURCE_UNSUPPORTED";
    pub const MPLS_ISO_READ_FAILED: &str = "MPLS_ISO_READ_FAILED";
    pub const MPLS_PLAYLIST_NOT_FOUND: &str = "MPLS_PLAYLIST_NOT_FOUND";
    pub const MPLS_PLAYLIST_ID_INVALID: &str = "MPLS_PLAYLIST_ID_INVALID";
    pub const MPLS_PLAYLIST_ID_MISMATCH: &str = "MPLS_PLAYLIST_ID_MISMATCH";
    pub const MPLS_NO_PLAYLISTS: &str = "MPLS_NO_PLAYLISTS";
    pub const MPLS_TOO_LARGE: &str = "MPLS_TOO_LARGE";
    pub const MPLS_IO_FAILED: &str = "MPLS_IO_FAILED";
    pub const MPLS_TRUNCATED: &str = "MPLS_TRUNCATED";
    pub const MPLS_BAD_MAGIC: &str = "MPLS_BAD_MAGIC";
    pub const MPLS_BAD_VERSION: &str = "MPLS_BAD_VERSION";
    pub const MPLS_BAD_OFFSET: &str = "MPLS_BAD_OFFSET";
    pub const MPLS_TOO_MANY_MARKS: &str = "MPLS_TOO_MANY_MARKS";
    pub const MPLS_TOO_MANY_PLAYITEMS: &str = "MPLS_TOO_MANY_PLAYITEMS";

    pub const MKV_INPUT_INVALID: &str = "MKV_INPUT_INVALID";
    pub const MKV_NOT_FOUND: &str = "MKV_NOT_FOUND";
    pub const MKV_UNSUPPORTED: &str = "MKV_UNSUPPORTED";
    pub const CHAPTERS_EMPTY: &str = "CHAPTERS_EMPTY";
    pub const CHAPTER_TOO_MANY: &str = "CHAPTER_TOO_MANY";
    pub const CHAPTER_NAME_INVALID: &str = "CHAPTER_NAME_INVALID";
    pub const CHAPTER_TIME_INVALID: &str = "CHAPTER_TIME_INVALID";
    pub const CHAPTER_IO_FAILED: &str = "CHAPTER_IO_FAILED";
    pub const MKVPROPEDIT_NOT_FOUND: &str = "MKVPROPEDIT_NOT_FOUND";
    pub const MKVPROPEDIT_FAILED: &str = "MKVPROPEDIT_FAILED";
    pub const MKVPROPEDIT_TIMEOUT: &str = "MKVPROPEDIT_TIMEOUT";

    pub const MKVMERGE_NOT_FOUND: &str = "MKVMERGE_NOT_FOUND";
    pub const MKVMERGE_FAILED: &str = "MKVMERGE_FAILED";
    pub const MKVEXTRACT_NOT_FOUND: &str = "MKVEXTRACT_NOT_FOUND";
    pub const FLAC_NOT_FOUND: &str = "FLAC_NOT_FOUND";
    pub const MKV_SPLIT_TIMELINE_FAILED: &str = "MKV_SPLIT_TIMELINE_FAILED";
    pub const MKV_SPLIT_AUDIO_FAILED: &str = "MKV_SPLIT_AUDIO_FAILED";
    pub const MKV_SPLIT_TRUEHD_FAILED: &str = "MKV_SPLIT_TRUEHD_FAILED";
    pub const MKV_SPLIT_SUBTITLE_FAILED: &str = "MKV_SPLIT_SUBTITLE_FAILED";
    pub const MKV_SPLIT_VERIFY_FAILED: &str = "MKV_SPLIT_VERIFY_FAILED";
    pub const MKV_SPLIT_UNSUPPORTED_TRACK: &str = "MKV_SPLIT_UNSUPPORTED_TRACK";
    pub const MKV_SPLIT_INPUT_INVALID: &str = "MKV_SPLIT_INPUT_INVALID";
    pub const MKV_SPLIT_NOOP: &str = "MKV_SPLIT_NOOP";
    pub const MKV_SPLIT_EXISTS: &str = "MKV_SPLIT_EXISTS";
    pub const MKV_SPLIT_RUNNING: &str = "MKV_SPLIT_RUNNING";
    pub const MKV_SPLIT_CANCELLED: &str = "MKV_SPLIT_CANCELLED";
    pub const MKV_SPLIT_OUTPUT_MISSING: &str = "MKV_SPLIT_OUTPUT_MISSING";
}

/// Prefix a message with its stable `[CODE]` marker.
pub fn coded(code: &str, message: impl Into<String>) -> String {
    format!("[{code}] {}", message.into())
}

// ---------------------------------------------------------------------------
// DTOs (camelCase; compatible with existing frontend command contracts)
// ---------------------------------------------------------------------------

/// One chapter timestamp returned by `chapter_scan` (nanoseconds, relative to playlist start).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterMarkDto {
    pub index: usize,
    pub start_ns: u64,
    pub duration_ns: u64,
}

/// PlayItem diagnostics (single main track / multi-segment validation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayItemDto {
    pub index: usize,
    pub clip_id: String,
    pub start_ns: u64,
    pub in_ns: u64,
    pub out_ns: u64,
    pub duration_ns: u64,
    pub connection_condition: u8,
    pub is_multi_angle: bool,
}

/// Playlist candidate summary used for automatic selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistCandidateDto {
    pub playlist_id: String,
    pub file_name: String,
    pub total_duration_ns: u64,
    pub playitem_count: usize,
    pub chapter_count: usize,
}

/// `chapter_scan` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterScanDto {
    /// Source echoed back for UI comparison.
    pub source: String,
    /// Actual playlist location: absolute path on disk, or
    /// `iso:<image>::BDMV/PLAYLIST/<id>.mpls` for images.
    pub playlist_path: String,
    /// Whether the playlist came from an ISO image.
    pub iso: bool,
    pub playlist_id: Option<String>,
    pub playlist_version: String,
    pub auto_selected: bool,
    pub playlists_scanned: usize,
    pub playitem_count: usize,
    pub multi_segment: bool,
    pub seamless_connection: bool,
    pub total_duration_ns: u64,
    pub playitems: Vec<PlayItemDto>,
    pub chapters: Vec<ChapterMarkDto>,
    /// One name per Matroska mark, with an empty string for an unnamed chapter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub embedded_names: Vec<String>,
    /// Zero-based MKVToolNix IDs. Omitted when a bounded track table was unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flac_track_ids: Option<Vec<usize>>,
    /// A_TRUEHD tracks. The codec ID alone does not confirm Atmos metadata.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub true_hd_track_ids: Vec<usize>,
    /// Candidate tracks only. Actual overlap is determined at export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_track_ids: Option<Vec<usize>>,
    /// Total mark count (including link points / filtered marks).
    pub marks_total: usize,
    /// Filtered / out-of-range mark count.
    pub marks_ignored: usize,
    /// Auto-selection candidates (sorted by duration descending; empty when explicit).
    pub candidates: Vec<PlaylistCandidateDto>,
    pub warnings: Vec<String>,
    /// Timestamp source marker: `"mpls"` or `"mkv"`.
    pub timestamp_source: &'static str,
}

/// On an MKV with no chapters the names array is explicitly empty. Keep
/// omitting it on MPLS timelines in CLI, desktop and WebUI responses.
#[derive(Debug, Serialize)]
pub struct ChapterScanResponse {
    #[serde(flatten)]
    scan: ChapterScanDto,
    #[serde(rename = "embeddedNames", skip_serializing_if = "Option::is_none")]
    empty_embedded_names: Option<[String; 0]>,
}

impl From<ChapterScanDto> for ChapterScanResponse {
    fn from(scan: ChapterScanDto) -> Self {
        let empty_embedded_names =
            (scan.timestamp_source == "mkv" && scan.embedded_names.is_empty()).then_some([]);
        Self {
            scan,
            empty_embedded_names,
        }
    }
}

/// `chapter_apply` input entry (UI merges scan timestamps with OCR names).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterInputDto {
    pub name: String,
    pub start_ns: u64,
}

/// `chapter_apply` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterApplyDto {
    pub mkv_path: String,
    pub tool_path: String,
    pub tool_source: String,
    pub chapters_written: usize,
    pub xml_bytes: usize,
    pub first_start_ns: u64,
    pub last_start_ns: u64,
    pub stdout_excerpt: String,
    pub message: String,
}

/// Convert a [`mpls::ScanResult`] into the public DTO.
pub fn scan_dto_from_result(result: mpls::ScanResult) -> ChapterScanDto {
    let playlist = result.playlist;
    let playlist_version = playlist.version.clone();
    let multi_segment = playlist.is_multi_segment();
    let seamless_connection = playlist.has_seamless_connection();
    ChapterScanDto {
        source: result.source,
        playlist_path: result.playlist_path,
        iso: result.iso,
        playlist_id: result.playlist_id,
        playlist_version,
        auto_selected: result.auto_selected,
        playlists_scanned: result.playlists_scanned,
        playitem_count: playlist.playitems.len(),
        multi_segment,
        seamless_connection,
        total_duration_ns: playlist.total_duration_ns,
        playitems: playlist
            .playitems
            .iter()
            .map(|item| PlayItemDto {
                index: item.index,
                clip_id: item.clip_id.clone(),
                start_ns: item.start_ns,
                in_ns: item.in_ns,
                out_ns: item.out_ns,
                duration_ns: item.duration_ns,
                connection_condition: item.connection_condition,
                is_multi_angle: item.is_multi_angle,
            })
            .collect(),
        chapters: playlist
            .chapters
            .iter()
            .map(|chapter| ChapterMarkDto {
                index: chapter.index,
                start_ns: chapter.start_ns,
                duration_ns: chapter.duration_ns,
            })
            .collect(),
        embedded_names: Vec::new(),
        flac_track_ids: None,
        true_hd_track_ids: Vec::new(),
        subtitle_track_ids: None,
        marks_total: playlist.marks.len(),
        marks_ignored: playlist.marks.len().saturating_sub(playlist.chapters.len()),
        candidates: result
            .candidates
            .iter()
            .map(|candidate| PlaylistCandidateDto {
                playlist_id: candidate.playlist_id.clone(),
                file_name: candidate.file_name.clone(),
                total_duration_ns: candidate.total_duration_ns,
                playitem_count: candidate.playitem_count,
                chapter_count: candidate.chapter_count,
            })
            .collect(),
        warnings: playlist.warnings,
        timestamp_source: "mpls",
    }
}

/// Scan an on-disk source (no ISO provider).
pub fn scan(source: &str, mpls_id: Option<&str>) -> Result<ChapterScanDto, String> {
    mpls::scan_playlist(source, mpls_id).map(scan_dto_from_result)
}

/// Scan a source with an optional ISO playlist provider supplied by the host.
pub fn scan_with_iso(
    source: &str,
    mpls_id: Option<&str>,
    provider: Option<&dyn mpls::IsoPlaylistProvider>,
) -> Result<ChapterScanDto, String> {
    mpls::scan_playlist_with_iso(source, mpls_id, provider).map(scan_dto_from_result)
}

// ---------------------------------------------------------------------------
// Bounded process runner (used by mkvpropedit / tests)
// ---------------------------------------------------------------------------

/// Captured command output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit code; `None` when the process was terminated by a signal.
    pub status_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    /// Combined stdout+stderr (useful for error excerpts and diagnostics).
    pub fn combined(&self) -> String {
        let mut text = String::new();
        if !self.stdout.trim().is_empty() {
            text.push_str(self.stdout.trim());
        }
        if !self.stderr.trim().is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(self.stderr.trim());
        }
        text
    }
}

/// Injectable command runner (production uses [`SystemCommandRunner`]; tests use a mock).
pub trait CommandRunner {
    fn run(&self, program: &Path, args: &[&str], timeout: Duration) -> io::Result<CommandOutput>;
}

/// Keep English progress messages without forcing ASCII filenames. With the
/// plain C locale MKVToolNix can truncate an argument at the first non-ASCII
/// character, even when Rust passed the full UTF-8 filename to the process.
#[cfg(not(windows))]
pub(super) fn configure_mkvtoolnix_locale(command: &mut Command) {
    command
        .env("LC_ALL", "C.UTF-8")
        .env("LANG", "C.UTF-8")
        .env("LANGUAGE", "C");
}

/// Real process runner with bounded output and a hard timeout.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, program: &Path, args: &[&str], timeout: Duration) -> io::Result<CommandOutput> {
        let mut command = Command::new(program);
        #[cfg(not(windows))]
        configure_mkvtoolnix_locale(&mut command);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("无法启动 {}：{error}", program.display()),
            )
        })?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_handle = spawn_capture(stdout);
        let stderr_handle = spawn_capture(stderr);
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_handle.join();
                        let _ = stderr_handle.join();
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "命令超时（{}s），已强制结束：{}",
                                timeout.as_secs(),
                                program.display()
                            ),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(io::Error::new(
                        error.kind(),
                        format!("等待命令退出失败（{}）：{error}", program.display()),
                    ));
                }
            }
        };
        let stdout = stdout_handle.join().unwrap_or_default();
        let stderr = stderr_handle.join().unwrap_or_default();
        Ok(CommandOutput {
            status_code: status.code(),
            stdout,
            stderr,
        })
    }
}

fn spawn_capture<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<String> {
    std::thread::Builder::new()
        .name("blushift-core-command".to_string())
        .spawn(move || {
            let Some(pipe) = pipe else {
                return String::new();
            };
            let mut text = String::new();
            let mut limited = pipe.take(MAX_COMMAND_CAPTURE_BYTES);
            let mut bytes = Vec::new();
            if limited.read_to_end(&mut bytes).is_ok() {
                text = String::from_utf8_lossy(&bytes).into_owned();
            }
            text
        })
        .unwrap_or_else(|_| std::thread::spawn(move || String::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coded_errors_have_stable_prefix() {
        assert_eq!(
            coded(codes::MKV_INPUT_INVALID, "x"),
            "[MKV_INPUT_INVALID] x"
        );
    }

    #[test]
    fn system_runner_returns_status_and_captures_output() {
        // Portable, dependency-free command: the shell is not required.
        #[cfg(windows)]
        let (program, args) = (Path::new("cmd.exe"), vec!["/C", "echo hello"]);
        #[cfg(not(windows))]
        let (program, args) = (Path::new("/bin/sh"), vec!["-c", "echo hello"]);
        if !program.is_file() {
            return;
        }
        let output = SystemCommandRunner
            .run(program, &args, Duration::from_secs(10))
            .expect("run");
        assert_eq!(output.status_code, Some(0));
        assert!(output.stdout.to_lowercase().contains("hello"));
        assert!(output.combined().to_lowercase().contains("hello"));
    }

    #[test]
    fn chapter_dtos_serialize_camel_case() {
        let dto = ChapterMarkDto {
            index: 1,
            start_ns: 2,
            duration_ns: 3,
        };
        let value = serde_json::to_value(&dto).expect("serialize");
        assert_eq!(value["startNs"], 2);
        assert_eq!(value["durationNs"], 3);
        assert!(value.get("start_ns").is_none());
    }
}
