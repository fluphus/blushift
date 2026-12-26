//! External player handoff for local/network media — no browser transcoding, no SMB server.
//!
//! The desktop GUI and the WebUI can hand a media path to an external player (VLC/mpv) by
//! (a) exposing an SMB base URL that the player can open and (b) generating a small `.m3u`
//! playlist with sibling subtitle tracks. All filesystem access is canonicalised and confined
//! to explicitly allowed roots, so `..` components and symlink escapes are blocked.

use std::path::{Path, PathBuf};

/// Media/subtitle extensions that may be handed to an external player.
pub const ALLOWED_MEDIA_EXTENSIONS: &[&str] = &[
    "mkv", "m2ts", "mp4", "flac", "mka", "ass", "ssa", "srt", "sup", "vtt",
];

fn is_allowed_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ALLOWED_MEDIA_EXTENSIONS
                .iter()
                .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
}

/// Validate and normalise an SMB base URL.
///
/// - Empty input is valid and returns an empty string (handoff disabled).
/// - Accepts `smb://host/share...` and Windows UNC paths `\\host\share...`
///   (UNC is normalised to `smb://host/share...`).
/// - Rejects control characters, whitespace, traversal (`..`, encoded `%2e%2e`),
///   encoded separators/NUL, and dangerous schemes (`javascript:`, `file:`).
pub fn validate_smb_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("SMB 地址包含控制字符：必须是单行".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:") || lower.starts_with("file:") {
        return Err(format!(
            "SMB 地址不允许使用危险协议（javascript:/file:）：{trimmed}"
        ));
    }

    let normalized = if let Some(rest) = trimmed.strip_prefix("\\\\") {
        // UNC form: \\host\share[\path...]
        let mut pieces = rest
            .split(['\\', '/'])
            .filter(|piece| !piece.is_empty())
            .collect::<Vec<_>>();
        if pieces.len() < 2 {
            return Err("UNC 地址必须至少包含主机名与共享名（\\\\host\\share）".to_string());
        }
        let host = pieces.remove(0);
        if host.is_empty() {
            return Err("SMB 地址缺少主机名".to_string());
        }
        format!("smb://{}/{}", host, pieces.join("/"))
    } else if lower.starts_with("smb://") {
        let rest = &trimmed["smb://".len()..];
        let rest = rest.trim_matches('/');
        if rest.is_empty() {
            return Err("SMB 地址缺少主机名（期望 smb://host/share）".to_string());
        }
        format!("smb://{rest}")
    } else {
        return Err(format!(
            "SMB 地址必须以 smb:// 或 \\\\host\\share 开头：{trimmed}"
        ));
    };

    // Decode the few encodings that can smuggle traversal/separators, then inspect path
    // segments. `%00` is rejected outright.
    let probe = normalized.to_ascii_lowercase();
    if probe.contains("%00") || probe.contains("%2f") || probe.contains("%5c") {
        return Err("SMB 地址包含编码后的分隔符/NUL：已拒绝".to_string());
    }
    let decoded = probe.replace("%2e", ".");
    if decoded
        .split(['/', '\\'])
        .any(|segment| segment == ".." || segment == ".")
    {
        return Err("SMB 地址包含路径穿越（..）：已拒绝".to_string());
    }
    Ok(normalized)
}

/// Percent-encode one URI path segment (unreserved characters are kept).
pub(crate) fn encode_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Map a local file path into an SMB URL under `smb_base` when it lies below `allowed_root`.
///
/// Returns `None` for an empty invalid base, an invalid allowed root, or a target outside the
/// root (canonicalised comparison blocks `..` and symlink escapes).
pub fn map_to_smb_path(smb_base: &str, allowed_root: &Path, target: &Path) -> Option<String> {
    let base = validate_smb_base_url(smb_base).ok()?;
    if base.is_empty() {
        return None;
    }
    let root = allowed_root.canonicalize().ok()?;
    let target = target.canonicalize().ok()?;
    let relative = target.strip_prefix(&root).ok()?;
    let segments = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .filter(|segment| !segment.is_empty() && *segment != "." && *segment != "..")
        .map(encode_segment)
        .collect::<Vec<_>>();
    if segments.is_empty() {
        return Some(base);
    }
    Some(format!(
        "{}/{}",
        base.trim_end_matches('/'),
        segments.join("/")
    ))
}

/// Validate a media target against the allowed roots.
///
/// Returns `(canonical_root, canonical_target)`. Both paths are canonicalised before the
/// containment check, so `..` components and symlink escapes are rejected. The target must be
/// an existing regular file with an allowed extension.
pub fn validate_media_target(
    allowed_roots: &[PathBuf],
    target: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    if !is_allowed_extension(target) {
        return Err(format!(
            "[MEDIA_ACCESS_EXTENSION] 不支持的媒体扩展名（允许：{}）：{}",
            ALLOWED_MEDIA_EXTENSIONS.join(", "),
            target.display()
        ));
    }
    if !target.is_file() {
        return Err(format!(
            "[MEDIA_ACCESS_NOT_FILE] 媒体路径不是已存在的普通文件：{}",
            target.display()
        ));
    }
    let canonical_target = target.canonicalize().map_err(|error| {
        format!(
            "[MEDIA_ACCESS_CANONICALIZE] 无法规范化媒体路径（{}）：{error}",
            target.display()
        )
    })?;
    for root in allowed_roots {
        let Ok(canonical_root) = root.canonicalize() else {
            continue;
        };
        if canonical_target.starts_with(&canonical_root) {
            return Ok((canonical_root, canonical_target));
        }
    }
    Err(format!(
        "[MEDIA_ACCESS_OUTSIDE_ROOT] 媒体路径不在允许目录内（已阻止目录穿越/符号链接逃逸）：{}",
        target.display()
    ))
}

/// Discover subtitle files in the same directory that belong to `media_path`.
///
/// Matches `.ass` / `.ssa` / `.srt` / `.sup` / `.vtt` files whose stem equals the media stem
/// or starts with the media stem followed by a language/track separator (`.`/`-`/`_`/space).
pub fn discover_sibling_subtitles(media_path: &Path) -> Vec<PathBuf> {
    let Some(parent) = media_path.parent() else {
        return Vec::new();
    };
    let Some(media_stem) = media_path.file_stem().and_then(|stem| stem.to_str()) else {
        return Vec::new();
    };
    if media_stem.is_empty() {
        return Vec::new();
    }
    let media_stem = media_stem.to_lowercase();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut subtitles = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !matches!(extension.as_str(), "ass" | "ssa" | "srt" | "sup" | "vtt") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let stem_lower = stem.to_lowercase();
        let matches = stem_lower == media_stem
            || stem_lower.strip_prefix(&media_stem).is_some_and(|rest| {
                rest.starts_with('.')
                    || rest.starts_with('-')
                    || rest.starts_with('_')
                    || rest.starts_with(' ')
                    || rest.starts_with('[')
                    || rest.starts_with('(')
            });
        if matches {
            subtitles.push(path);
        }
    }
    subtitles.sort();
    subtitles
}

fn clean_line(value: &str) -> String {
    value
        .chars()
        .filter(|character| *character != '\r' && *character != '\n')
        .collect::<String>()
        .trim()
        .to_string()
}

/// Render a small M3U playlist for an external player.
///
/// The stream URL is the main item; each `(label, subtitle_url)` pair becomes an
/// `#EXTVLCOPT:sub-file=...` option preceded by a human-readable label comment. Line breaks in
/// titles/URLs are stripped so a playlist can never be structurally injected.
pub fn render_m3u_playlist(
    title: &str,
    stream_url: &str,
    subtitle_urls: &[(&str, &str)],
) -> String {
    render_m3u_with_start(title, stream_url, subtitle_urls, None)
}

/// The optional start is a VLC seek target, not an offset to apply to
/// other players. They can use the MKV's in-band discard instructions.
pub fn render_m3u_with_start(
    title: &str,
    stream_url: &str,
    subtitle_urls: &[(&str, &str)],
    vlc_start_ns: Option<u64>,
) -> String {
    let mut playlist = String::with_capacity(128 + subtitle_urls.len() * 96);
    playlist.push_str("#EXTM3U\n");
    append_m3u_entry(
        &mut playlist,
        title,
        stream_url,
        subtitle_urls,
        vlc_start_ns,
    );
    playlist
}

pub(crate) fn append_m3u_entry(
    playlist: &mut String,
    title: &str,
    stream_url: &str,
    subtitle_urls: &[(&str, &str)],
    vlc_start_ns: Option<u64>,
) {
    let title = clean_line(title);
    let title = if title.is_empty() { "Blushift" } else { &title };
    playlist.push_str(&format!("#EXTINF:-1,{title}\n"));
    if let Some(ns) = vlc_start_ns.filter(|&v| v > 0) {
        playlist.push_str(&format!(
            "#EXTVLCOPT:start-time={}.{:06}\n",
            ns / 1_000_000_000,
            (ns / 1_000) % 1_000_000
        ));
    }
    for (label, url) in subtitle_urls {
        let url = clean_line(url);
        if url.is_empty() {
            continue;
        }
        let label = clean_line(label);
        if !label.is_empty() {
            playlist.push_str(&format!("# subtitle: {label}\n"));
        }
        playlist.push_str(&format!("#EXTVLCOPT:sub-file={url}\n"));
    }
    playlist.push_str(&clean_line(stream_url));
    playlist.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::temp_root;
    use std::fs;

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, bytes).expect("write");
    }

    #[test]
    fn smb_base_accepts_empty_smb_and_unc() {
        assert_eq!(validate_smb_base_url("").unwrap(), "");
        assert_eq!(
            validate_smb_base_url("smb://nas/movies").unwrap(),
            "smb://nas/movies"
        );
        assert_eq!(
            validate_smb_base_url("SMB://NAS/Shared/").unwrap(),
            "smb://NAS/Shared"
        );
        assert_eq!(
            validate_smb_base_url(r"\\NAS\Shared\Movies").unwrap(),
            "smb://NAS/Shared/Movies"
        );
        assert_eq!(
            validate_smb_base_url(r"  \\NAS\Shared  ").unwrap(),
            "smb://NAS/Shared"
        );
    }

    #[test]
    fn smb_base_rejects_dangerous_or_traversing_urls() {
        for invalid in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "ftp://host/share",
            "smb://",
            "smb://host/../secret",
            "smb://host/movies/..",
            "smb://host/movies/%2e%2e/secret",
            "smb://host/movies/%2E%2E",
            "smb://host/%2f/etc",
            "smb://host/movies/%00",
            "smb://host/movies\nnext",
            r"\\host",
        ] {
            assert!(
                validate_smb_base_url(invalid).is_err(),
                "expected rejection: {invalid:?}"
            );
        }
        // Spaces are legal in SMB share/file names (they are not control characters).
        assert_eq!(
            validate_smb_base_url("smb://host/My Movies").unwrap(),
            "smb://host/My Movies"
        );
    }

    #[test]
    fn map_to_smb_path_encodes_and_confines() {
        let root = temp_root("media-map");
        let media_dir = root.join("Movies").join("Movie (2024)");
        let target = media_dir.join("Movie (2024).mkv");
        write(&target, b"mkv");
        let mapped = map_to_smb_path("smb://nas/media", &root, &target).expect("mapped");
        assert_eq!(
            mapped,
            "smb://nas/media/Movies/Movie%20%282024%29/Movie%20%282024%29.mkv"
        );
        // Empty base disables the handoff.
        assert_eq!(map_to_smb_path("", &root, &target), None);
        // Outside the allowed root is rejected.
        let outside = root.parent().expect("parent").join("outside.mkv");
        write(&outside, b"mkv");
        assert_eq!(map_to_smb_path("smb://nas/media", &root, &outside), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_media_target_confines_and_allowlists_extensions() {
        let root = temp_root("media-target");
        let inside = root.join("sub").join("movie.mkv");
        write(&inside, b"mkv");
        let (canonical_root, canonical_target) =
            validate_media_target(&[root.clone()], &inside).expect("inside allowed");
        assert!(canonical_target.starts_with(&canonical_root));
        assert!(canonical_target.ends_with("movie.mkv"));

        let subtitle = root.join("sub").join("movie.zh.ass");
        write(&subtitle, b"ass");
        assert!(validate_media_target(&[root.clone()], &subtitle).is_ok());

        let rejected = root.join("sub").join("notes.txt");
        write(&rejected, b"text");
        assert!(validate_media_target(&[root.clone()], &rejected)
            .unwrap_err()
            .contains("MEDIA_ACCESS_EXTENSION"));

        let outside = root.parent().expect("parent").join("escape.mkv");
        write(&outside, b"mkv");
        assert!(validate_media_target(&[root.clone()], &outside)
            .unwrap_err()
            .contains("MEDIA_ACCESS_OUTSIDE_ROOT"));

        // `..` that resolves outside the root is blocked by canonicalisation.
        let escaped = root.join("sub").join("..").join("..").join("escape.mkv");
        assert!(validate_media_target(&[root.clone()], &escaped).is_err());

        // A root that does not exist is skipped, not treated as matching everything.
        assert!(validate_media_target(&[root.join("missing")], &inside).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_only_matching_sibling_subtitles() {
        let root = temp_root("media-subs");
        let media = root.join("Show - E01.mkv");
        write(&media, b"mkv");
        write(&root.join("Show - E01.zh.ass"), b"ass");
        write(&root.join("Show - E01.en.srt"), b"srt");
        write(&root.join("Show - E01.sup"), b"sup");
        write(&root.join("Show - E02.zh.ass"), b"ass");
        write(&root.join("Other.srt"), b"srt");
        write(&root.join("Show - E01.txt"), b"txt");
        let found = discover_sibling_subtitles(&media);
        let names = found
            .iter()
            .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec!["Show - E01.en.srt", "Show - E01.sup", "Show - E01.zh.ass"]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn render_m3u_playlist_is_well_formed_and_sanitises_line_breaks() {
        let playlist = render_m3u_playlist(
            "Movie\n#EXTINF:-1,evil",
            "smb://nas/movie.mkv",
            &[
                ("Chinese", "smb://nas/movie.zh.ass"),
                ("English", "smb://nas/movie.en.srt"),
                ("Empty", "  "),
            ],
        );
        assert!(playlist.starts_with("#EXTM3U\n"));
        assert!(playlist.contains("#EXTINF:-1,Movie#EXTINF:-1,evil"));
        assert!(playlist.contains("#EXTVLCOPT:sub-file=smb://nas/movie.zh.ass"));
        assert!(playlist.contains("#EXTVLCOPT:sub-file=smb://nas/movie.en.srt"));
        assert!(!playlist.contains("#EXTVLCOPT:sub-file=\n"));
        assert!(playlist.ends_with("smb://nas/movie.mkv\n"));
        // No line break may survive in a URL field.
        let injected = render_m3u_playlist("T", "smb://nas/movie.mkv\n#EXTINF:-1,x", &[]);
        assert_eq!(
            injected
                .lines()
                .filter(|line| line.starts_with("#EXTINF:"))
                .count(),
            1
        );
    }
}
