//! Blu-ray source classification and the MakeMKV 2.0.0 decrypted-BDMV pre-flight guard.
//!
//! MakeMKV 2.0.0 crashes (`0xC0000005`) when it is asked to open a **decrypted** BDMV
//! directory (no `AACS/`, no `discatt.dat`). A decrypted backup is still perfectly valid for
//! MPLS chapter scanning and lossless MKV splitting, so the core models the source kind and
//! lets callers fail with an actionable message **before** launching MakeMKV.

use std::path::{Path, PathBuf};

use serde::Serialize;

/// Stable kind of a Blu-ray / DVD source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BdSourceKind {
    /// BDMV with `AACS/` or `discatt.dat` (MakeMKV-readable).
    EncryptedBdmv,
    /// BDMV without `AACS/` and without `discatt.dat` (not MakeMKV-readable).
    DecryptedBdmv,
    /// DVD `VIDEO_TS` tree.
    DvdVideoTs,
    /// `.iso` image file.
    IsoImage,
    /// Physical optical drive / device path.
    PhysicalDisc,
    /// Anything else (plain directory, file, incomplete BDMV stub).
    Other,
}

impl BdSourceKind {
    /// Stable string id (JSON / logs / cross-host contracts).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EncryptedBdmv => "encrypted_bdmv",
            Self::DecryptedBdmv => "decrypted_bdmv",
            Self::DvdVideoTs => "dvd_video_ts",
            Self::IsoImage => "iso_image",
            Self::PhysicalDisc => "physical_disc",
            Self::Other => "other",
        }
    }
}

/// Result of inspecting a Blu-ray / DVD source path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BdSourceAssessment {
    pub kind: BdSourceKind,
    /// Whether MakeMKV 2.0.0 can be pointed at this source.
    pub makemkv_readable: bool,
    /// `BDMV/` directory found (the path may be the disc root or `BDMV/` itself).
    pub has_bdmv: bool,
    /// `AACS/` directory found.
    pub has_aacs: bool,
    /// `BDSVM/` directory (BD+) found.
    pub has_bdplus: bool,
    /// `discatt.dat` found (root or inside `AACS/`).
    pub has_discatt_dat: bool,
    /// At least one `BDMV/STREAM/*.m2ts|*.mts` file or `MovieObject.bdmv` exists.
    pub has_m2ts_or_movie_object: bool,
    /// Actionable warning (the rejection message for decrypted BDMV).
    pub warning: Option<String>,
}

const DECRYPTED_BDMV_MESSAGE: &str = "[MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED] 检测到已解密的 BDMV 目录（不含 AACS/ 与 discatt.dat）：MakeMKV 2.0.0 打开已解密 BDMV 会崩溃（0xC0000005）。标题探测与抓取请使用加密原盘或加密备份；本目录可直接用于 MPLS 章节扫描与 MKV 无损拆集。";

/// Find a direct child by name, case-insensitively (Linux filesystems are case-sensitive).
fn child_ci(dir: &Path, wanted: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .eq_ignore_ascii_case(wanted)
        {
            return Some(entry.path());
        }
    }
    None
}

fn child_dir_ci(dir: &Path, wanted: &str) -> Option<PathBuf> {
    child_ci(dir, wanted).filter(|path| path.is_dir())
}

fn child_file_ci(dir: &Path, wanted: &str) -> Option<PathBuf> {
    child_ci(dir, wanted).filter(|path| path.is_file())
}

/// Split `path` into `(disc_root, bdmv_dir)`.
///
/// Both `<disc>/BDMV` and the `BDMV/` directory itself are accepted.
fn locate_bdmv(path: &Path) -> Option<(PathBuf, PathBuf)> {
    if !path.is_dir() {
        return None;
    }
    if let Some(bdmv) = child_dir_ci(path, "BDMV") {
        return Some((path.to_path_buf(), bdmv));
    }
    let is_bdmv = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("BDMV"));
    if is_bdmv {
        let root = path.parent().map(Path::to_path_buf).unwrap_or_default();
        return Some((root, path.to_path_buf()));
    }
    None
}

fn locate_video_ts(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    if let Some(video_ts) = child_dir_ci(path, "VIDEO_TS") {
        return Some(video_ts);
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("VIDEO_TS"))
        .then(|| path.to_path_buf())
}

fn stream_has_m2ts(bdmv: &Path) -> bool {
    let Some(stream) = child_dir_ci(bdmv, "STREAM") else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(stream) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.path().is_file()
            && entry
                .file_name()
                .to_string_lossy()
                .rsplit_once('.')
                .is_some_and(|(_, extension)| {
                    extension.eq_ignore_ascii_case("m2ts") || extension.eq_ignore_ascii_case("mts")
                })
    })
}

fn looks_like_physical_disc(path: &Path) -> bool {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        let bytes = text.as_bytes();
        let drive_root = matches!(bytes.len(), 2 | 3)
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || matches!(bytes[2], b'\\' | b'/'));
        return drive_root || text.starts_with(r"\\.\");
    }
    #[cfg(unix)]
    {
        if text.starts_with("/dev/sr")
            || text.starts_with("/dev/cdrom")
            || text.starts_with("/dev/dvd")
        {
            return true;
        }
        if let Ok(metadata) = std::fs::metadata(path) {
            use std::os::unix::fs::FileTypeExt;
            return metadata.file_type().is_block_device();
        }
    }
    false
}

/// Inspect a source path (disc root, `BDMV/`, `VIDEO_TS/`, `.iso` file, or device path).
///
/// This function never fails: unresolvable paths simply become [`BdSourceKind::Other`].
pub fn inspect_bd_source(path: &Path) -> BdSourceAssessment {
    if path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("iso"))
        && path.is_file()
    {
        return BdSourceAssessment {
            kind: BdSourceKind::IsoImage,
            makemkv_readable: true,
            has_bdmv: false,
            has_aacs: false,
            has_bdplus: false,
            has_discatt_dat: false,
            has_m2ts_or_movie_object: false,
            warning: None,
        };
    }

    if locate_video_ts(path).is_some() {
        return BdSourceAssessment {
            kind: BdSourceKind::DvdVideoTs,
            makemkv_readable: true,
            has_bdmv: false,
            has_aacs: false,
            has_bdplus: false,
            has_discatt_dat: false,
            has_m2ts_or_movie_object: false,
            warning: None,
        };
    }

    if let Some((root, bdmv)) = locate_bdmv(path) {
        let aacs_dir = child_dir_ci(&root, "AACS").or_else(|| child_dir_ci(&bdmv, "AACS"));
        let has_aacs = aacs_dir.is_some();
        let has_bdplus =
            child_dir_ci(&root, "BDSVM").is_some() || child_dir_ci(&bdmv, "BDSVM").is_some();
        let has_discatt_dat = child_file_ci(&root, "discatt.dat").is_some()
            || aacs_dir
                .as_ref()
                .is_some_and(|aacs| child_file_ci(aacs, "discatt.dat").is_some());
        let has_movie_object = child_file_ci(&bdmv, "MovieObject.bdmv").is_some();
        let has_stream = stream_has_m2ts(&bdmv);
        let has_m2ts_or_movie_object = has_stream || has_movie_object;

        let encrypted = has_aacs || has_discatt_dat;
        let kind = if encrypted {
            BdSourceKind::EncryptedBdmv
        } else if has_m2ts_or_movie_object {
            BdSourceKind::DecryptedBdmv
        } else {
            BdSourceKind::Other
        };
        let warning = match kind {
            BdSourceKind::DecryptedBdmv => Some(DECRYPTED_BDMV_MESSAGE.to_string()),
            BdSourceKind::Other if !encrypted && !has_m2ts_or_movie_object => Some(
                "检测到 BDMV 目录，但既没有 AACS/ 与 discatt.dat，也没有 STREAM/*.m2ts 或 \
                 MovieObject.bdmv：可能是不完整的测试桩，MakeMKV 探测会失败。"
                    .to_string(),
            ),
            _ => None,
        };
        return BdSourceAssessment {
            kind,
            makemkv_readable: kind != BdSourceKind::DecryptedBdmv,
            has_bdmv: true,
            has_aacs,
            has_bdplus,
            has_discatt_dat,
            has_m2ts_or_movie_object,
            warning,
        };
    }

    if looks_like_physical_disc(path) {
        return BdSourceAssessment {
            kind: BdSourceKind::PhysicalDisc,
            makemkv_readable: true,
            has_bdmv: false,
            has_aacs: false,
            has_bdplus: false,
            has_discatt_dat: false,
            has_m2ts_or_movie_object: false,
            warning: None,
        };
    }

    BdSourceAssessment {
        kind: BdSourceKind::Other,
        makemkv_readable: true,
        has_bdmv: false,
        has_aacs: false,
        has_bdplus: false,
        has_discatt_dat: false,
        has_m2ts_or_movie_object: false,
        warning: None,
    }
}

/// Pre-flight check before running MakeMKV title probe / rip.
///
/// - Decrypted BDMV (has `STREAM`/`MovieObject.bdmv`, no `AACS/`, no `discatt.dat`) is
///   rejected with `[MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED]` and `makemkv_readable = false`.
/// - Encrypted BDMV (`AACS/` or `discatt.dat`) is accepted.
/// - Minimal BDMV test stubs without `STREAM/*.m2ts` and without `MovieObject.bdmv` do not
///   trigger the rejection; they stay readable so tooling/tests are not blocked.
pub fn check_makemkv_readability(path: &Path) -> Result<BdSourceAssessment, String> {
    let assessment = inspect_bd_source(path);
    if assessment.kind == BdSourceKind::DecryptedBdmv {
        return Err(assessment
            .warning
            .clone()
            .unwrap_or_else(|| DECRYPTED_BDMV_MESSAGE.to_string()));
    }
    Ok(assessment)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::temp_root;
    use std::fs;

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, b"stub").expect("write stub");
    }

    fn bdmv_fixture(tag: &str, with_aacs: bool, with_discatt: bool) -> PathBuf {
        let root = temp_root(tag);
        fs::create_dir_all(root.join("BDMV").join("STREAM")).expect("stream");
        touch(&root.join("BDMV").join("index.bdmv"));
        touch(&root.join("BDMV").join("MovieObject.bdmv"));
        touch(&root.join("BDMV").join("STREAM").join("00001.m2ts"));
        if with_aacs {
            fs::create_dir_all(root.join("AACS")).expect("aacs");
            touch(&root.join("AACS").join("Unit_Key_RO.inf"));
        }
        if with_discatt {
            touch(&root.join("discatt.dat"));
        }
        root
    }

    #[test]
    fn encrypted_bdmv_with_aacs_is_readable() {
        let root = bdmv_fixture("bd-encrypted", true, false);
        let assessment = inspect_bd_source(&root);
        assert_eq!(assessment.kind, BdSourceKind::EncryptedBdmv);
        assert!(assessment.makemkv_readable);
        assert!(assessment.has_bdmv);
        assert!(assessment.has_aacs);
        assert!(assessment.has_m2ts_or_movie_object);
        assert!(check_makemkv_readability(&root).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discatt_dat_marks_encrypted_and_is_readable() {
        let root = bdmv_fixture("bd-discatt", false, true);
        let assessment = inspect_bd_source(&root);
        assert_eq!(assessment.kind, BdSourceKind::EncryptedBdmv);
        assert!(assessment.has_discatt_dat);
        assert!(assessment.makemkv_readable);
        assert!(check_makemkv_readability(&root).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn decrypted_bdmv_is_rejected_before_makemkv_runs() {
        let root = bdmv_fixture("bd-decrypted", false, false);
        let assessment = inspect_bd_source(&root);
        assert_eq!(assessment.kind, BdSourceKind::DecryptedBdmv);
        assert!(!assessment.makemkv_readable);
        let error = check_makemkv_readability(&root).expect_err("must reject");
        assert!(
            error.starts_with("[MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED]"),
            "got: {error}"
        );
        assert!(error.contains("0xC0000005"));
        assert!(error.contains("MPLS"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn decrypted_bdmv_via_movie_object_alone_is_rejected() {
        let root = temp_root("bd-movieobject");
        fs::create_dir_all(root.join("BDMV")).expect("bdmv");
        touch(&root.join("BDMV").join("MovieObject.bdmv"));
        assert_eq!(inspect_bd_source(&root).kind, BdSourceKind::DecryptedBdmv);
        assert!(check_makemkv_readability(&root).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn minimal_stub_does_not_false_trigger_rejection() {
        let root = temp_root("bd-stub");
        fs::create_dir_all(root.join("BDMV")).expect("bdmv");
        touch(&root.join("BDMV").join("index.bdmv"));
        let assessment = inspect_bd_source(&root);
        assert!(assessment.has_bdmv);
        assert!(!assessment.has_m2ts_or_movie_object);
        assert!(assessment.makemkv_readable);
        let checked = check_makemkv_readability(&root).expect("stub is not rejected");
        assert!(checked.makemkv_readable);
        assert_ne!(checked.kind, BdSourceKind::DecryptedBdmv);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn accepts_the_bdmv_directory_itself() {
        let root = bdmv_fixture("bd-direct", true, false);
        let assessment = inspect_bd_source(&root.join("BDMV"));
        assert!(assessment.has_bdmv);
        assert!(assessment.has_aacs);
        assert_eq!(assessment.kind, BdSourceKind::EncryptedBdmv);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn case_insensitive_directory_checks() {
        let root = temp_root("bd-case");
        fs::create_dir_all(root.join("bdmv").join("stream")).expect("lower bdmv");
        fs::create_dir_all(root.join("aacs")).expect("lower aacs");
        touch(&root.join("bdmv").join("movieobject.bdmv"));
        touch(&root.join("bdmv").join("stream").join("00001.M2TS"));
        let assessment = inspect_bd_source(&root);
        assert!(assessment.has_bdmv);
        // Lowercase `aacs` must still count as AACS (Linux filesystems are case-sensitive).
        assert!(assessment.has_aacs);
        assert!(assessment.has_m2ts_or_movie_object);
        assert_eq!(assessment.kind, BdSourceKind::EncryptedBdmv);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dvd_video_ts_and_iso_and_other_sources() {
        let root = temp_root("bd-misc");
        fs::create_dir_all(root.join("VIDEO_TS")).expect("video_ts");
        assert_eq!(inspect_bd_source(&root).kind, BdSourceKind::DvdVideoTs);
        assert!(check_makemkv_readability(&root).is_ok());

        let iso = root.join("disc.iso");
        touch(&iso);
        let assessment = inspect_bd_source(&iso);
        assert_eq!(assessment.kind, BdSourceKind::IsoImage);
        assert!(assessment.makemkv_readable);

        let other = root.join("random.txt");
        touch(&other);
        assert_eq!(inspect_bd_source(&other).kind, BdSourceKind::Other);
        assert!(check_makemkv_readability(&other).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn kind_as_str_is_stable() {
        assert_eq!(BdSourceKind::EncryptedBdmv.as_str(), "encrypted_bdmv");
        assert_eq!(BdSourceKind::DecryptedBdmv.as_str(), "decrypted_bdmv");
        assert_eq!(BdSourceKind::DvdVideoTs.as_str(), "dvd_video_ts");
        assert_eq!(BdSourceKind::IsoImage.as_str(), "iso_image");
        assert_eq!(BdSourceKind::PhysicalDisc.as_str(), "physical_disc");
        assert_eq!(BdSourceKind::Other.as_str(), "other");
    }

    #[test]
    fn assessment_serializes_camel_case() {
        let assessment = BdSourceAssessment {
            kind: BdSourceKind::EncryptedBdmv,
            makemkv_readable: true,
            has_bdmv: true,
            has_aacs: true,
            has_bdplus: false,
            has_discatt_dat: false,
            has_m2ts_or_movie_object: true,
            warning: None,
        };
        let value = serde_json::to_value(&assessment).expect("serialize");
        assert_eq!(value["kind"], "encrypted_bdmv");
        assert_eq!(value["makemkvReadable"], true);
        assert_eq!(value["hasBdmv"], true);
        assert_eq!(value["hasAacs"], true);
        assert_eq!(value["hasBdplus"], false);
        assert_eq!(value["hasDiscattDat"], false);
        assert_eq!(value["hasM2tsOrMovieObject"], true);
        assert!(value["warning"].is_null());
    }
}
