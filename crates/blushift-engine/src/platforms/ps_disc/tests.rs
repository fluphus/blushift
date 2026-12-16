use super::super::test_support::TempDir;
use super::*;
use sha2::{Digest, Sha256};

const BLOCK: usize = 2048;
const DISC_CUE: &str = "FILE \"disc (Track 1).bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\nFILE \"disc (Track 2).bin\" BINARY\n  TRACK 02 AUDIO\n    INDEX 00 00:00:00\n    INDEX 01 00:00:02\n";

fn both(bytes: &mut [u8], value: u32) {
    bytes[..4].copy_from_slice(&value.to_le_bytes());
    bytes[4..8].copy_from_slice(&value.to_be_bytes());
}

fn record(bytes: &mut [u8], name: &[u8], lba: u32, size: u32, directory: bool) -> usize {
    let len = (33 + name.len()).next_multiple_of(2);
    bytes[0] = len as u8;
    both(&mut bytes[2..], lba);
    both(&mut bytes[10..], size);
    bytes[25] = if directory { 2 } else { 0 };
    bytes[28..32].copy_from_slice(&[1, 0, 0, 1]);
    bytes[32] = name.len() as u8;
    bytes[33..33 + name.len()].copy_from_slice(name);
    len
}

fn iso(platform: PlatformKind, fallback: bool) -> Vec<u8> {
    let mut bytes = vec![0; 30 * BLOCK];
    let pvd = &mut bytes[16 * BLOCK..];
    pvd[..7].copy_from_slice(b"\x01CD001\x01");
    both(&mut pvd[80..], 30);
    pvd[128..132].copy_from_slice(&[0, 8, 8, 0]);
    record(&mut pvd[156..], &[0], 20, 2048, true);
    pvd[BLOCK..BLOCK + 7].copy_from_slice(b"\xffCD001\x01");
    let root = 20 * BLOCK;
    if fallback {
        record(&mut bytes[root..], b"PSX.EXE;1", 22, 4096, false);
    } else {
        let directive = if platform == PlatformKind::Ps1 {
            "BOOT = cdrom:"
        } else {
            "BOOT2 = cdrom0:"
        };
        let text = format!("{directive}\\SLUS_123.45;1\r\nVER = 1.00\r\n");
        let next = record(
            &mut bytes[root..],
            b"SYSTEM.CNF;1",
            21,
            text.len() as u32,
            false,
        );
        record(&mut bytes[root + next..], b"SLUS_123.45;1", 22, 4096, false);
        bytes[21 * BLOCK..21 * BLOCK + text.len()].copy_from_slice(text.as_bytes());
    }
    let header = &mut bytes[22 * BLOCK..];
    if platform == PlatformKind::Ps1 {
        header[..8].copy_from_slice(b"PS-X EXE");
        header[28..32].copy_from_slice(&2048u32.to_le_bytes());
    } else {
        header[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        header[16..20].copy_from_slice(&[2, 0, 8, 0]);
        header[28..32].copy_from_slice(&52u32.to_le_bytes());
        header[40..46].copy_from_slice(&[52, 0, 32, 0, 1, 0]);
    }
    bytes
}

fn raw(bytes: &[u8], mode: u8) -> Vec<u8> {
    let mut output = vec![0; bytes.len() / BLOCK * 2352];
    for (sector, data) in output.chunks_exact_mut(2352).zip(bytes.chunks_exact(BLOCK)) {
        sector[1..11].fill(255);
        sector[15] = mode;
        let start = if mode == 1 { 16 } else { 24 };
        sector[start..start + BLOCK].copy_from_slice(data);
    }
    output
}

fn cue(dir: &Path) -> PathBuf {
    let path = dir.join("disc.cue");
    fs::write(&path, DISC_CUE).unwrap();
    fs::write(
        dir.join("disc (Track 1).bin"),
        raw(&iso(PlatformKind::Ps1, false), 2),
    )
    .unwrap();
    fs::write(dir.join("disc (Track 2).bin"), vec![3; 2352 * 6]).unwrap();
    path
}

fn request(value: Value) -> Request {
    serde_json::from_value(value).unwrap()
}

fn sha256(bytes: impl AsRef<[u8]>) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn execute(value: Value, preview: bool) -> Result<Value, String> {
    run(
        request(value),
        preview,
        &Arc::new(CancelToken::new()),
        &mut |_, _, _| {},
    )
}

#[test]
fn detects_both_generations_and_single_track_formats_by_boot_evidence() {
    let temp = TempDir::new("ps-boot");
    for platform in [PlatformKind::Ps1, PlatformKind::Ps2] {
        let data = iso(platform, false);
        for (name, content, sector) in [
            ("disc.iso", data.clone(), 2048),
            ("mode1.bin", raw(&data, 1), 2352),
            ("mode2.bin", raw(&data, 2), 2352),
        ] {
            let path = temp.path().join(name);
            fs::write(&path, content).unwrap();
            let report = probe(&path).unwrap();
            assert_eq!(report["platform"], json!(platform));
            assert_eq!(report["titleId"], "SLUS-12345");
            assert_eq!(report["bootPath"], "SLUS_123.45");
            assert_eq!(report["sectorSize"], sector);
            assert_eq!(report["firstDataFrame"], 0);
            assert_eq!(report["trackCount"], 1);
            assert!(report.get("files").is_none());
            assert_eq!(super::super::scan_path(&path).unwrap().platform, platform);
        }
    }
    let path = temp.path().join("fallback.iso");
    fs::write(&path, iso(PlatformKind::Ps1, true)).unwrap();
    let report = probe(&path).unwrap();
    assert_eq!(report["bootPath"], "PSX.EXE");
    assert!(report["titleId"].is_null());
}

#[test]
fn rejects_invalid_volume_boot_and_cd_xa_sectors() {
    let temp = TempDir::new("ps-corrupt");
    let path = temp.path().join("disc.iso");
    let reject = |bytes: &[u8]| {
        fs::write(&path, bytes).unwrap();
        assert!(probe(&path).unwrap_err().starts_with("[PS_SOURCE_INVALID]"));
    };
    let valid = iso(PlatformKind::Ps2, false);
    for offset in [
        16 * BLOCK + 80,
        20 * BLOCK + 32,
        22 * BLOCK + 18,
        22 * BLOCK + 44,
    ] {
        let mut bytes = valid.clone();
        bytes[offset] = if offset == 20 * BLOCK + 32 { 255 } else { 0 };
        reject(&bytes);
    }
    let mut conflict = valid.clone();
    let directive = b"BOOT = A\nBOOT2 = B\n";
    conflict[21 * BLOCK..21 * BLOCK + directive.len()].copy_from_slice(directive);
    reject(&conflict);
    let mut truncated = iso(PlatformKind::Ps1, false);
    truncated[22 * BLOCK + 28..22 * BLOCK + 32].copy_from_slice(&4096u32.to_le_bytes());
    reject(&truncated);
    let mut bad = raw(&valid, 2);
    bad[16 * 2352 + 18] = 0x20;
    bad[16 * 2352 + 22] = 0x20;
    reject(&bad);
    reject(&valid[..valid.len() - BLOCK]);
    reject(&valid[..valid.len() - 1]);
    reject(&vec![0; valid.len()]);
}

#[test]
fn cue_requires_bounded_in_directory_tracks_and_consistent_indices() {
    let temp = TempDir::new("ps-cue");
    let path = cue(temp.path());
    let report = probe(&path).unwrap();
    assert_eq!(report["trackCount"], 2);
    assert_eq!(report["sizeBytes"], 2352 * 36 + DISC_CUE.len());
    for (from, to) in [
        ("disc (Track 2).bin", "../audio.bin"),
        ("disc (Track 2).bin", "disc (Track 1).bin"),
        ("02 AUDIO", "03 AUDIO"),
        ("02 AUDIO", "02 MODE2/2352"),
        ("MODE2/2352", "MODE1/2352"),
        ("INDEX 01 00:00:02", ""),
        ("00:00:02", "00:00:00"),
        ("00:00:02", "00:00:06"),
    ] {
        fs::write(&path, DISC_CUE.replace(from, to)).unwrap();
        assert!(probe(&path).is_err(), "accepted {to}");
    }
    let mut data = raw(&iso(PlatformKind::Ps1, false), 2);
    data.extend(vec![0; 2352 * 3]);
    fs::write(temp.path().join("mixed.bin"), data).unwrap();
    let shared = "FILE mixed.bin BINARY\nTRACK 01 MODE2/2352\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:00:30\n";
    fs::write(&path, shared).unwrap();
    assert_eq!(probe(&path).unwrap()["trackCount"], 2);
    fs::write(&path, shared.replace(":30", ":29")).unwrap();
    assert!(probe(&path).is_err());
}

#[test]
fn probe_preserves_nonzero_first_index() {
    let temp = TempDir::new("ps-offset");
    let path = cue(temp.path());
    let mut bytes = vec![0; 2352];
    bytes.extend(raw(&iso(PlatformKind::Ps1, false), 2));
    fs::write(temp.path().join("disc (Track 1).bin"), bytes).unwrap();
    fs::write(&path, DISC_CUE.replacen("01 00:00:00", "01 00:00:01", 1)).unwrap();
    assert_eq!(probe(&path).unwrap()["firstDataFrame"], 1);
}

#[test]
fn publishes_all_referenced_tracks_without_overwriting_and_hashes_each() {
    let temp = TempDir::new("ps-publish");
    let staging = temp.path().join("capture.partial");
    fs::create_dir(&staging).unwrap();
    let image = inspect(&cue(&staging)).unwrap();
    let plan = request(json!({"action":"raw", "outputDir":temp.path(), "drive":"fixture"}));
    let cancel = AtomicBool::new(true);
    let publish = || tools::publish_capture(&image, &plan, &cancel, &mut |_, _, _| {});
    assert!(publish().unwrap_err().starts_with("[PS_CANCELLED]"));
    cancel.store(false, Ordering::Release);
    let (path, files) = publish().unwrap();
    assert_eq!(path, temp.path().join("capture/disc.cue"));
    assert_eq!(files.len(), 3);
    for file in files {
        let bytes = fs::read(file["path"].as_str().unwrap()).unwrap();
        assert_eq!(file["bytes"], bytes.len());
        assert_eq!(file["sha256"], sha256(bytes));
    }
    fs::create_dir(&staging).unwrap();
    cue(&staging);
    assert!(publish().unwrap_err().starts_with("[PS_OUTPUT_IO]"));
    assert_eq!(probe(&path).unwrap()["trackCount"], 2);
}

#[test]
fn dvd_backup_requires_ps2_and_logical_sectors() {
    let temp = TempDir::new("ps-dvd");
    let staging = temp.path().join("capture.partial");
    fs::create_dir(&staging).unwrap();
    let path = staging.join("disc.iso");
    let plan = request(json!({"action":"raw", "outputDir":temp.path(), "drive":"fixture"}));
    let publish = |bytes| {
        fs::write(&path, bytes).unwrap();
        tools::publish_capture(
            &inspect(&path).unwrap(),
            &plan,
            &AtomicBool::new(false),
            &mut |_, _, _| {},
        )
    };
    assert!(publish(iso(PlatformKind::Ps1, false)).is_err());
    assert!(publish(raw(&iso(PlatformKind::Ps2, false), 2)).is_err());
    assert_eq!(publish(iso(PlatformKind::Ps2, false)).unwrap().1.len(), 1);
}

#[test]
fn raw_requires_drive_and_rejects_removed_options() {
    let raw = json!({"action":"raw", "drive":"G", "outputDir":"out"});
    assert!(serde_json::from_value::<Request>(raw.clone()).is_ok());
    for invalid in [
        json!({"action":"raw", "sourcePath":"disc.iso", "outputDir":"out"}),
        json!({"action":"raw", "outputDir":"out"}),
        json!({"action":"recompile", "drive":"G", "outputDir":"out"}),
    ] {
        assert!(serde_json::from_value::<Request>(invalid).is_err());
    }
    for field in [
        "sourcePath",
        "recompPath",
        "approvedRecompSha256",
        "approvedRecompBuildSha256",
    ] {
        let mut invalid = raw.clone();
        invalid[field] = Value::Null;
        let error = serde_json::from_value::<Request>(invalid).unwrap_err();
        assert!(error.to_string().contains("unknown field"), "{error}");
    }
}

#[test]
fn capture_requires_matching_platform_and_disc_id_before_publication() {
    let temp = TempDir::new("ps-identity");
    let image = inspect(&cue(temp.path())).unwrap();
    let mut input = request(
        json!({"action":"raw", "drive":"fixture", "outputDir":temp.path(),
        "expectedTitleId":"slus-12345", "expectedPlatform":"ps1"}),
    );
    input.check_identity(&image).unwrap();
    input.expected_platform = Some(PlatformKind::Ps2);
    assert!(
        input
            .check_identity(&image)
            .unwrap_err()
            .starts_with("[PS_SOURCE_INVALID]")
    );
    input.expected_platform = Some(PlatformKind::Ps1);
    input.expected_title_id = Some("SLUS-54321".into());
    assert!(
        input
            .check_identity(&image)
            .unwrap_err()
            .starts_with("[PS_SOURCE_INVALID]")
    );
}

#[test]
fn preview_binds_redumper_digest_and_wait_before_creating_output() {
    let temp = TempDir::new("ps-plan");
    let path = temp.path().join("redumper.exe");
    fs::write(&path, b"fixture").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let drive = if cfg!(target_os = "linux") {
        "/dev/sr0"
    } else {
        "G"
    };
    let output = temp.path().join("new");
    let mut input = json!({"action":"raw", "drive":drive, "outputDir":output,
        "redumperPath":path, "waitForDiscSeconds":60, "expectedPlatform":"ps2"});
    let report = execute(input.clone(), true).unwrap();
    assert_eq!(report["waitForDiscSeconds"], 60);
    assert_eq!(report["redumper"]["managed"], false);
    assert_eq!(report["redumper"]["sha256"], sha256(b"fixture"));
    assert_eq!(report["executesExternal"], false);
    for field in ["recomp", "arch", "native"] {
        assert!(report.get(field).is_none());
    }
    assert!(
        execute(input.clone(), false)
            .unwrap_err()
            .starts_with("[PS_CONFIRM_REQUIRED]")
    );
    input["confirmOwnedDisc"] = json!(true);
    assert!(
        execute(input.clone(), false)
            .unwrap_err()
            .starts_with("[PS_CONFIRM_REQUIRED]")
    );
    input["approvedRedumperSha256"] = json!("bad");
    assert!(
        execute(input.clone(), true)
            .unwrap_err()
            .starts_with("[PS_REQUEST_INVALID]")
    );
    input["approvedRedumperSha256"] = report["redumper"]["sha256"].clone();
    fs::write(&path, b"changed").unwrap();
    assert!(
        execute(input, false)
            .unwrap_err()
            .starts_with("[PS_CONFIRM_REQUIRED]")
    );
    assert!(!output.exists());
}

#[cfg(target_os = "linux")]
fn script(path: &Path, contents: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let bytes = format!("#!/bin/sh\nset -eu\n{contents}\n");
    fs::write(path, &bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    sha256(bytes)
}

#[cfg(target_os = "linux")]
#[test]
fn offline_redumper_invokes_only_dump_then_split_and_preserves_sidecars() {
    let temp = TempDir::new("ps-fake-dump");
    let path = temp.path().join("fake redumper");
    let hash = script(
        &path,
        r#"
case "$*" in
  'dump --drive=fixture --image-name=disc')
    [ "$#" = 3 ] && [ ! -f disc.scm ] || exit 1
    echo fixture > disc.scm ;;
  'split --image-name=disc')
    [ "$#" = 2 ] && [ -s disc.scm ] || exit 1
    cp ../input.iso disc.iso ;;
  *) exit 1 ;;
esac"#,
    );
    let cancel = AtomicBool::new(false);
    let tool = tools::inspect("redumper", Some(&path), &cancel).unwrap();
    tool.approve(Some(&hash)).unwrap();
    fs::write(temp.path().join("input.iso"), iso(PlatformKind::Ps2, false)).unwrap();
    let plan = request(json!({"action":"raw", "outputDir":temp.path(), "drive":"fixture"}));
    let mut phases = Vec::new();
    let mut progress = |stage: &str, _, _| phases.push(stage.to_owned());
    let source =
        tools::capture_with_device("fixture", &plan, &tool, &cancel, &mut progress).unwrap();
    let (published, files) =
        tools::publish_capture(&inspect(&source).unwrap(), &plan, &cancel, &mut progress).unwrap();
    assert_eq!(phases, ["raw", "split", "verify", "verify"]);
    assert_eq!(files.len(), 1);
    assert_eq!(published, temp.path().join("capture/disc.iso"));
    assert!(published.with_extension("scm").exists());
    assert!(temp.path().join("dump.log").is_file());
    assert!(temp.path().join("split.log").is_file());
}
