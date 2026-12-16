//! Fast, fully offline CLI matrix for `blushift-linux-headless`.
//!
//! Restores the coverage that lived in the deleted `tests/cli.rs` and pins the
//! P2 fixes (`--max-cycles` bounds, top-level help wrapping, Linux `cd probe`
//! error text). Every test uses isolated temp roots and an injected `CliContext`;
//! nothing here opens an optical drive, executes MakeMKV / cyanrip / mkvmerge,
//! writes outside its temp root, touches the host XDG directories or uses the
//! network.
//!
//! Coverage: BDMV/DVD/source probing + `--sha256` determinism, export/backup
//! boundaries (missing tool, `dev:` rejection, no output-dir creation), chapter
//! scan on a synthetic minimal BDMV/MPLS fixture, split dry-run (no files
//! written), daemon `--once`/`--max-cycles` bounds (`1..=10000`), `--log-file`
//! being non-empty even on read-only paths, and unified `CD_INVALID_DRIVE`
//! formatting without a double `[CODE]` prefix.
//!
//! Hardware boundary (must stay honest): these tests prove CLI wiring, exit
//! codes and JSON contracts only — NOT physical Linux BD/UHD reading. `daemon
//! --once` performs the same read-only drive enumeration the real CLI does; it
//! never opens a device or starts a rip.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

use blushift_linux_headless::cli::{self, CliContext, CliOutcome};
use blushift_linux_headless::platform::paths::{EnvMap, OsFamily, PlatformPaths};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "linux-headless-matrix-{tag}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create test root");
    root
}

/// Injected context with HOME/XDG/PATH pointing inside the temp root:
/// no host config, cache, runtime dir or tool discovery can leak in.
fn context(root: &Path) -> CliContext {
    let empty_path = root.join("empty-path");
    std::fs::create_dir_all(&empty_path).expect("create empty PATH dir");
    let env = EnvMap::from_pairs([
        ("HOME", root.join("home")),
        ("XDG_CONFIG_HOME", root.join("xdg-config")),
        ("XDG_DATA_HOME", root.join("xdg-data")),
        ("XDG_STATE_HOME", root.join("xdg-state")),
        ("XDG_CACHE_HOME", root.join("xdg-cache")),
        ("XDG_RUNTIME_DIR", root.join("xdg-runtime")),
        ("BLUSHIFT_TEST_TMP", root.to_path_buf()),
        ("PATH", empty_path),
    ]);
    let paths = PlatformPaths::resolve(OsFamily::Linux, &env, &root.join("bin"));
    CliContext::for_test_with_env(cli::CLI_NAME, paths, env)
}

fn run(context: &CliContext, args: &[&str]) -> CliOutcome {
    let argv: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    cli::run_with_stdin(argv, context, None)
}

fn run_stdin(context: &CliContext, args: &[&str], stdin: &str) -> CliOutcome {
    let argv: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    cli::run_with_stdin(argv, context, Some(stdin))
}

fn json_outcome(outcome: &CliOutcome) -> Value {
    serde_json::from_str(&outcome.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout must be one JSON document: {error}\nstdout={}\nstderr={}",
            outcome.stdout, outcome.stderr
        )
    })
}

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_blushift-linux-headless"))
}

/// Child process with the same isolated HOME/XDG/PATH as [`context`].
fn run_bin_isolated(root: &Path, args: &[&str]) -> Output {
    let empty_path = root.join("empty-path");
    std::fs::create_dir_all(&empty_path).expect("create empty PATH dir");
    Command::new(bin())
        .args(args)
        .env("HOME", root.join("bin-home"))
        .env("XDG_CONFIG_HOME", root.join("bin-xdg-config"))
        .env("XDG_DATA_HOME", root.join("bin-xdg-data"))
        .env("XDG_STATE_HOME", root.join("bin-xdg-state"))
        .env("XDG_CACHE_HOME", root.join("bin-xdg-cache"))
        .env("XDG_RUNTIME_DIR", root.join("bin-xdg-runtime"))
        .env("BLUSHIFT_TEST_TMP", root)
        .env("PATH", empty_path)
        .env_remove("BLUSHIFT_HEADLESS_CONFIG")
        .env_remove("BLUSHIFT_MAKEMKV_PATH")
        .env_remove("BLUSHIFT_SCSI_TEST_DRIVE")
        .stdin(Stdio::null())
        .output()
        .expect("spawn blushift-linux-headless")
}

fn touch(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture parent");
    }
    std::fs::write(path, bytes).expect("write fixture");
}

/// Fake `makemkvcon` accepted by `tools::is_executable` (Unix needs +x).
fn executable_file(path: &Path) {
    touch(path, b"#!/bin/sh\nexit 0\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod executable fixture");
    }
}

/// Minimal BD-Video directory: `encrypted = false` produces a decrypted BDMV
/// (no `AACS/`, no `discatt.dat`), which MakeMKV must reject.
fn bdmv_disc(root: &Path, encrypted: bool) -> PathBuf {
    let disc = root.join(if encrypted { "encrypted" } else { "decrypted" });
    touch(&disc.join("BDMV").join("index.bdmv"), &[0u8; 16]);
    touch(&disc.join("BDMV").join("MovieObject.bdmv"), &[0u8; 16]);
    touch(
        &disc.join("BDMV").join("PLAYLIST").join("00001.mpls"),
        &[0u8; 64],
    );
    touch(
        &disc.join("BDMV").join("STREAM").join("00001.m2ts"),
        &[0u8; 2048],
    );
    if encrypted {
        std::fs::create_dir_all(disc.join("AACS")).expect("create AACS dir");
    }
    disc
}

fn dvd_disc(root: &Path) -> PathBuf {
    let disc = root.join("dvd");
    touch(&disc.join("VIDEO_TS").join("VIDEO_TS.IFO"), &[0u8; 16]);
    touch(&disc.join("VIDEO_TS").join("VTS_01_1.VOB"), &[0u8; 2048]);
    disc
}

fn file_source(path: &Path) -> String {
    format!("file:{}", path.display())
}

/// MPLS timestamps are 45 kHz ticks (90 kHz would be for MPEG; Blu-ray marks use
/// 45 kHz in the spec section this fixture mirrors).
fn mpls_ticks(seconds: u32) -> u32 {
    seconds * 45_000
}

/// Minimal but structurally valid `.mpls` fixture (40-byte header → PlayList
/// section → PlayListMark section). Matches the parser contract documented in
/// `blushift-core/src/chapter/mpls.rs`; no external tool or real disc needed.
fn build_minimal_mpls(playitems: &[(u32, u32)], marks: &[(u8, u16, u32, u32)]) -> Vec<u8> {
    const HEADER_SIZE: u32 = 40;
    let mut playlist = Vec::new();
    let playlist_len = 6 + playitems.len() * 22;
    playlist.extend_from_slice(&(playlist_len as u32).to_be_bytes());
    playlist.extend_from_slice(&0u16.to_be_bytes());
    playlist.extend_from_slice(&(playitems.len() as u16).to_be_bytes());
    playlist.extend_from_slice(&0u16.to_be_bytes());
    for (index, (in_seconds, out_seconds)) in playitems.iter().enumerate() {
        playlist.extend_from_slice(&20u16.to_be_bytes());
        playlist.extend_from_slice(format!("{:05}", index + 1).as_bytes());
        playlist.extend_from_slice(b"M2TS");
        playlist.extend_from_slice(&0u16.to_be_bytes());
        playlist.push(0);
        playlist.extend_from_slice(&mpls_ticks(*in_seconds).to_be_bytes());
        playlist.extend_from_slice(&mpls_ticks(*out_seconds).to_be_bytes());
    }

    let mut mark_section = Vec::new();
    let mark_len = 2 + marks.len() * 14;
    mark_section.extend_from_slice(&(mark_len as u32).to_be_bytes());
    mark_section.extend_from_slice(&(marks.len() as u16).to_be_bytes());
    for (mark_type, reference, time_seconds, duration_seconds) in marks {
        mark_section.push(0);
        mark_section.push(*mark_type);
        mark_section.extend_from_slice(&reference.to_be_bytes());
        mark_section.extend_from_slice(&mpls_ticks(*time_seconds).to_be_bytes());
        mark_section.extend_from_slice(&0u16.to_be_bytes());
        mark_section.extend_from_slice(&mpls_ticks(*duration_seconds).to_be_bytes());
    }

    let playlist_start = HEADER_SIZE;
    let mark_start = playlist_start + playlist.len() as u32;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"MPLS");
    bytes.extend_from_slice(b"0300");
    bytes.extend_from_slice(&playlist_start.to_be_bytes());
    bytes.extend_from_slice(&mark_start.to_be_bytes());
    bytes.extend_from_slice(&0u32.to_be_bytes());
    bytes.extend_from_slice(&[0u8; 20]);
    assert_eq!(bytes.len(), HEADER_SIZE as usize);
    bytes.extend_from_slice(&playlist);
    bytes.extend_from_slice(&mark_section);
    bytes
}

// ---------------------------------------------------------------------------
// probe matrix
// ---------------------------------------------------------------------------

#[test]
fn probe_encrypted_bdmv_reports_encryption_and_makemkv_readability() {
    let root = temp_root("probe-encrypted");
    let disc = bdmv_disc(&root, true);
    let outcome = run(
        &context(&root),
        &["probe", "--source", &file_source(&disc), "--json"],
    );
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "probe");
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["structure"], "bdmv");
    assert_eq!(value["bd_source_kind"], "encrypted_bdmv");
    assert_eq!(value["makemkv_readable"], true);
    assert_eq!(value["encryption"]["has_aacs_dir"], true);
    assert!(
        value["bdmv"]["playlist_count"]
            .as_u64()
            .is_some_and(|count| count >= 1),
        "{value}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn decrypted_bdmv_probes_with_warning_and_rip_rejects_before_makemkv() {
    let root = temp_root("decrypted-bdmv");
    let disc = bdmv_disc(&root, false);
    let context = context(&root);
    let outcome = run(
        &context,
        &["probe", "--source", &file_source(&disc), "--json"],
    );
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], true);
    assert_eq!(value["structure"], "bdmv");
    assert_eq!(value["bd_source_kind"], "decrypted_bdmv");
    assert_eq!(value["makemkv_readable"], false);
    assert!(
        value["bdSourceWarning"]
            .as_str()
            .is_some_and(|warning| warning.contains("MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED")),
        "{value}"
    );

    let output_dir = root.join("out");
    let rejected = run(
        &context,
        &[
            "rip",
            "--source",
            &file_source(&disc),
            "--output",
            &output_dir.display().to_string(),
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(rejected.exit_code, cli::EXIT_SOURCE, "{}", rejected.stderr);
    let value = json_outcome(&rejected);
    assert_eq!(value["ok"], false);
    assert_eq!(
        value["error"]["code"],
        "MAKEMKV_DECRYPTED_BDMV_UNSUPPORTED"
    );
    assert_eq!(value["error"]["exit_code"], cli::EXIT_SOURCE);
    assert!(
        !output_dir.exists(),
        "decrypted-BDMV rejection must not create the output dir"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn probe_video_ts_detects_dvd_and_missing_source_is_exit_3() {
    let root = temp_root("probe-dvd-missing");
    let context = context(&root);
    let disc = dvd_disc(&root);
    let outcome = run(
        &context,
        &["probe", "--source", &file_source(&disc), "--json"],
    );
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], true);
    assert_eq!(value["structure"], "dvd_video_ts");
    assert_eq!(value["bd_source_kind"], "dvd_video_ts");
    assert_eq!(value["dvd"]["ifo_count"], 1);
    assert!(value["dvd"]["vob_count"].as_u64().is_some_and(|n| n >= 1));

    let missing = root.join("does-not-exist");
    let outcome = run(
        &context,
        &["probe", "--source", &file_source(&missing), "--json"],
    );
    assert_eq!(outcome.exit_code, cli::EXIT_SOURCE, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], false);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["command"], "probe");
    assert_eq!(value["error"]["exit_code"], cli::EXIT_SOURCE);
    assert!(
        value["error"]["code"].is_string(),
        "source failure must keep a stable error code: {value}"
    );
    assert!(!outcome.stderr.trim().is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// rip / export boundaries
// ---------------------------------------------------------------------------

#[test]
fn rip_backup_mode_for_file_source_is_exit_7() {
    let root = temp_root("rip-backup");
    let context = context(&root);
    let source = root.join("plain-source");
    std::fs::create_dir_all(&source).expect("create plain source");
    let output_dir = root.join("out");
    let outcome = run(
        &context,
        &[
            "rip",
            "--source",
            &file_source(&source),
            "--output",
            &output_dir.display().to_string(),
            "--mode",
            "backup",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(
        outcome.exit_code,
        cli::EXIT_BACKUP_UNSUPPORTED,
        "{}",
        outcome.stderr
    );
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["exit_code"], cli::EXIT_BACKUP_UNSUPPORTED);
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("backup")),
        "backup rejection must explain the unsupported source: {value}"
    );
    assert!(!output_dir.exists(), "dry-run must not create the output dir");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn export_dry_run_on_encrypted_bdmv_emits_structured_plan() {
    let root = temp_root("export-dry-run");
    let context = context(&root);
    let disc = bdmv_disc(&root, true);
    let output_dir = root.join("out");
    let makemkv = root.join("bin").join("makemkvcon");
    executable_file(&makemkv);

    let outcome = run(
        &context,
        &[
            "export",
            "--source",
            &file_source(&disc),
            "--output",
            &output_dir.display().to_string(),
            "--mode",
            "mkv",
            "--makemkv",
            &makemkv.display().to_string(),
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "export");
    assert_eq!(value["dryRun"], true);
    assert_eq!(value["mode"], "mkv");
    assert_eq!(value["program"], makemkv.display().to_string());
    assert!(
        value["args"]
            .as_array()
            .is_some_and(|args| args.iter().any(|arg| arg == "mkv")),
        "{value}"
    );
    assert!(
        !output_dir.exists(),
        "export --dry-run must not create the output dir"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Invalid stdin JSON keeps the usage contract (exit 2 + structured envelope)
// ---------------------------------------------------------------------------

#[test]
fn invalid_json_on_stdin_is_exit_2_for_chapter_apply_and_split() {
    let root = temp_root("invalid-json");
    let context = context(&root);
    let missing_mkv = root.join("missing.mkv");

    let chapter = run_stdin(
        &context,
        &[
            "chapter",
            "apply",
            "--mkv",
            &missing_mkv.display().to_string(),
            "--chapters",
            "-",
            "--dry-run",
            "--json",
        ],
        "{ this is not json",
    );
    assert_eq!(chapter.exit_code, cli::EXIT_USAGE, "{}", chapter.stderr);
    let value = json_outcome(&chapter);
    assert_eq!(value["ok"], false);
    assert_eq!(value["command"], "chapter apply");
    assert_eq!(value["error"]["exit_code"], cli::EXIT_USAGE);
    assert_eq!(value["error"]["code"], "CHAPTER_IO_FAILED");
    assert!(chapter.stderr.contains("CHAPTER_IO_FAILED"));

    let split = run_stdin(
        &context,
        &["split", "--plan", "-", "--dry-run", "--json"],
        "not-a-json-plan",
    );
    assert_eq!(split.exit_code, cli::EXIT_USAGE, "{}", split.stderr);
    let value = json_outcome(&split);
    assert_eq!(value["ok"], false);
    assert_eq!(value["command"], "split");
    assert_eq!(value["error"]["exit_code"], cli::EXIT_USAGE);
    assert_eq!(value["error"]["code"], "MKV_SPLIT_INPUT_INVALID");
    assert!(split.stderr.contains("MKV_SPLIT_INPUT_INVALID"));
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// P2-1: --max-cycles
// ---------------------------------------------------------------------------

#[test]
fn daemon_max_cycles_dry_run_completes_two_cycles_without_hardware() {
    let root = temp_root("max-cycles");
    let context = context(&root);
    let config = root.join("headless.json");
    std::fs::write(&config, b"{}").expect("write config fixture");
    let args = [
        "daemon",
        "--max-cycles",
        "2",
        "--dry-run",
        "--json",
        "--config",
        config.to_str().expect("utf-8 config path"),
    ];

    let outcome = run(&context, &args);
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "daemon");
    assert_eq!(value["mode"], "maxCycles");
    assert_eq!(value["dryRun"], true);
    assert_eq!(value["maxCycles"], 2);
    assert_eq!(value["cyclesCompleted"], 2);
    assert_eq!(value["webui"], false);
    assert_eq!(value["executesExternal"], false);

    // Same contract through the real binary: exit 0 and one JSON document.
    let binary_root = temp_root("max-cycles-binary");
    let binary_config = binary_root.join("headless.json");
    std::fs::write(&binary_config, b"{}").expect("write binary config fixture");
    let output = run_bin_isolated(
        &binary_root,
        &[
            "daemon",
            "--max-cycles=2",
            "--dry-run",
            "--json",
            "--config",
            binary_config.to_str().expect("utf-8 config path"),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(cli::EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout)
        .expect("binary stdout must be exactly one JSON document");
    assert_eq!(value["ok"], true);
    assert_eq!(value["dryRun"], true);
    assert_eq!(value["cyclesCompleted"], 2);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&binary_root);
}

#[test]
fn daemon_max_cycles_zero_is_exit_2_with_structured_json() {
    let root = temp_root("max-cycles-zero");
    let outcome = run(&context(&root), &["daemon", "--max-cycles", "0", "--json"]);
    assert_eq!(outcome.exit_code, cli::EXIT_USAGE, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], false);
    assert_eq!(value["command"], "daemon");
    assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
    assert_eq!(value["error"]["exit_code"], cli::EXIT_USAGE);
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("--max-cycles")),
        "{value}"
    );
    assert!(outcome.stderr.contains("--max-cycles"));
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// P2-4: top-level help never repeats the program name before a bare flag
// ---------------------------------------------------------------------------

#[test]
fn top_level_help_never_wraps_bare_flags_with_the_program_name() {
    let root = temp_root("help-wrapping");
    let outcome = run(&context(&root), &["--help"]);
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
    assert!(outcome.stdout.contains("daemon"), "{}", outcome.stdout);
    assert!(
        outcome.stdout.contains("[--max-cycles N]"),
        "top-level help must mention --max-cycles:\n{}",
        outcome.stdout
    );
    for line in outcome.stdout.lines() {
        if let Some(rest) = line.strip_prefix(cli::CLI_NAME) {
            assert!(
                !rest.trim_start().starts_with("[--"),
                "misleading continuation (program name + bare flag): {line:?}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// P2-4 / P1-Fix-A: Linux `cd probe` error text must not leak Windows paths
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
#[test]
fn cd_probe_rejects_windows_drive_without_leaking_windows_device_path() {
    let root = temp_root("cd-probe-windows-drive");
    let outcome = run(
        &context(&root),
        &["cd", "probe", "--drive", "Z", "--json"],
    );
    assert_eq!(outcome.exit_code, cli::EXIT_SOURCE, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], false);
    assert_eq!(value["command"], "cd probe");
    assert_eq!(value["error"]["exit_code"], cli::EXIT_SOURCE);
    let message = value["error"]["message"].as_str().unwrap_or_default();
    assert!(
        !message.contains(r"\\.\"),
        "Linux cd probe error must not leak a Windows device path: {message}"
    );
    assert!(
        !outcome.stderr.contains(r"\\.\"),
        "stderr must not leak a Windows device path: {}",
        outcome.stderr
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// probe --sha256: deterministic hash on a synthetic ISO (Wave A2)
// ---------------------------------------------------------------------------

#[test]
fn probe_sha256_is_deterministic_for_synthetic_iso() {
    let root = temp_root("probe-sha256");
    let context = context(&root);
    let iso = root.join("image.iso");
    // 64 KiB is enough to cover the bounded ISO9660/UDF descriptor scan without
    // requiring a real optical image; the probe must still succeed (PlainIso).
    let mut bytes = vec![0u8; 64 * 1024];
    bytes[..5].copy_from_slice(b"TEST!");
    std::fs::write(&iso, &bytes).expect("write synthetic ISO");
    let source = format!("iso:{}", iso.display());

    let first = run(
        &context,
        &["probe", "--source", &source, "--sha256", "--json"],
    );
    assert_eq!(first.exit_code, cli::EXIT_OK, "{}", first.stderr);
    let first_value = json_outcome(&first);
    assert_eq!(first_value["ok"], true);
    assert_eq!(first_value["command"], "probe");
    let digest = first_value["sha256"]
        .as_str()
        .expect("--sha256 must emit a string")
        .to_string();
    assert_eq!(digest.len(), 64, "SHA-256 hex length: {digest}");
    assert!(
        digest
            .chars()
            .all(|character| character.is_ascii_hexdigit()),
        "SHA-256 must be lowercase hex: {digest}"
    );

    // Same bytes → identical digest (no timestamp/path mixed into the hash).
    let second = run(
        &context,
        &["probe", "--source", &source, "--sha256", "--json"],
    );
    assert_eq!(second.exit_code, cli::EXIT_OK, "{}", second.stderr);
    assert_eq!(json_outcome(&second)["sha256"], digest);

    // A single flipped byte must change the digest (proves the file is hashed).
    let changed = root.join("image-changed.iso");
    let mut changed_bytes = bytes;
    changed_bytes[0] ^= 0xFF;
    std::fs::write(&changed, &changed_bytes).expect("write changed synthetic ISO");
    let third = run(
        &context,
        &[
            "probe",
            "--source",
            &format!("iso:{}", changed.display()),
            "--sha256",
            "--json",
        ],
    );
    assert_eq!(third.exit_code, cli::EXIT_OK, "{}", third.stderr);
    assert_ne!(json_outcome(&third)["sha256"], digest);
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// export/rip boundaries: missing tool and dev: sources must not create output
// ---------------------------------------------------------------------------

#[test]
fn export_missing_tool_is_exit_4_and_never_creates_output_dir() {
    let root = temp_root("export-missing-tool");
    let context = context(&root);
    let disc = bdmv_disc(&root, true);
    let output_dir = root.join("out");
    let outcome = run(
        &context,
        &[
            "export",
            "--source",
            &file_source(&disc),
            "--output",
            &output_dir.display().to_string(),
            "--mode",
            "mkv",
            "--json",
        ],
    );
    assert_eq!(
        outcome.exit_code,
        cli::EXIT_TOOL_MISSING,
        "{}",
        outcome.stderr
    );
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["exit_code"], cli::EXIT_TOOL_MISSING);
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|message| message.to_ascii_lowercase().contains("makemkv")),
        "missing-tool error must name MakeMKV: {value}"
    );
    assert!(
        !output_dir.exists(),
        "missing tool must fail before creating the output dir"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn rip_and_export_reject_dev_source_without_creating_output() {
    let root = temp_root("dev-source-rejected");
    let context = context(&root);
    for command in ["rip", "export"] {
        let output_dir = root.join(format!("{command}-out"));
        let outcome = run(
            &context,
            &[
                command,
                "--source",
                "dev:/dev/sr0",
                "--output",
                &output_dir.display().to_string(),
                "--json",
            ],
        );
        assert_eq!(
            outcome.exit_code,
            cli::EXIT_SOURCE,
            "{command}: {}",
            outcome.stderr
        );
        let value = json_outcome(&outcome);
        assert_eq!(value["ok"], false, "{command}: {value}");
        assert_eq!(value["command"], command);
        assert!(
            value["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("dev:") || message.contains("物理光驱")),
            "{command} must explain dev: rejection: {value}"
        );
        assert!(
            !output_dir.exists(),
            "{command} must not create the output dir"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// chapter scan: synthetic minimal BDMV + MPLS (no ISO/UDF or external tools)
// ---------------------------------------------------------------------------

#[test]
fn chapter_scan_reads_synthetic_bdmv_mpls_fixture() {
    let root = temp_root("chapter-scan-mpls");
    let context = context(&root);
    let disc = root.join("disc");
    let playlist_path = disc.join("BDMV").join("PLAYLIST").join("00001.mpls");
    let mpls = build_minimal_mpls(&[(0, 10)], &[(1, 0, 2, 0), (1, 0, 5, 0)]);
    touch(&playlist_path, &mpls);

    let outcome = run(
        &context,
        &[
            "chapter",
            "scan",
            "--source",
            &disc.display().to_string(),
            "--json",
        ],
    );
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["playlistId"], "00001");
    assert_eq!(value["playlistVersion"], "0300");
    assert_eq!(value["timestampSource"], "mpls");
    assert_eq!(value["playitemCount"], 1);
    assert_eq!(value["totalDurationNs"], 10_000_000_000u64);
    let chapters = value["chapters"]
        .as_array()
        .expect("chapters must be an array");
    assert_eq!(chapters.len(), 2, "{value}");
    assert_eq!(chapters[0]["startNs"], 2_000_000_000u64);
    assert_eq!(chapters[1]["startNs"], 5_000_000_000u64);
    assert!(
        value["playlistPath"]
            .as_str()
            .is_some_and(|path| path.ends_with("00001.mpls")),
        "{value}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn chapter_review_multiple_originals_keep_mpls_times_and_cannot_be_directly_applied() {
    let root = temp_root("chapter-review");
    let context = context(&root);
    let playlist = root.join("00001.mpls");
    touch(
        &playlist,
        &build_minimal_mpls(&[(0, 10)], &[(1, 0, 2, 0), (1, 0, 5, 0)]),
    );
    let first = root.join("page 1.gif");
    let second = root.join("page 2.gif");
    let gif =
        b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0;";
    touch(&first, gif);
    touch(&second, gif);
    let review = |start: &str| {
        run(
            &context,
            &[
                "chapter",
                "review",
                "--source",
                playlist.to_str().unwrap(),
                "--engine",
                "manual",
                "--image",
                first.to_str().unwrap(),
                "--image",
                second.to_str().unwrap(),
                "--page-start",
                start,
                "--json",
            ],
        )
    };
    let result = review("2");
    assert_eq!(result.exit_code, cli::EXIT_OK, "{}", result.stderr);
    let value = json_outcome(&result);
    assert_eq!(value["pageCount"], 2);
    assert_eq!(value["pages"][0]["imagePath"], json!(first));
    assert_eq!(value["pages"][1]["imagePath"], json!(second));
    assert_eq!(value["pages"][1]["pageStart"], 2);
    assert_eq!(value["pages"][1]["engine"], "manual");
    assert_eq!(value["requiresConfirmation"], true);
    assert_eq!(value["missingCount"], 2);
    assert_eq!(value["conflictCount"], 0);
    assert_eq!(value["draft"][0]["startNs"], 2_000_000_000u64);
    assert_eq!(value["draft"][1]["startNs"], 5_000_000_000u64);
    assert!(value["draft"][0]["name"].is_null());
    assert!(value.get("chapters").is_none());
    assert!(value.get("reviewPath").is_none());
    assert!(!result.stdout.contains("data:image"));
    let rejected = run_stdin(
        &context,
        &[
            "chapter",
            "apply",
            "--mkv",
            "unneeded.mkv",
            "--chapters",
            "-",
            "--dry-run",
            "--json",
        ],
        &result.stdout,
    );
    assert_eq!(rejected.exit_code, cli::EXIT_USAGE);
    assert_eq!(
        json_outcome(&rejected)["error"]["code"],
        "CHAPTER_IO_FAILED"
    );
    assert_eq!(review("3").exit_code, cli::EXIT_USAGE);
    touch(&second, b"invalid");
    let invalid = review("2");
    assert_eq!(invalid.exit_code, cli::EXIT_SOURCE);
    assert_eq!(json_outcome(&invalid)["error"]["code"], "OCR_IMAGE_INVALID");
    assert!(invalid.stderr.contains("page 2.gif"));
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// split --dry-run: plan only, never create output/staging files
// ---------------------------------------------------------------------------

#[test]
fn split_dry_run_writes_no_output_files() {
    let root = temp_root("split-dry-run");
    let context = context(&root);
    let source_mkv = root.join("source.mkv");
    std::fs::write(&source_mkv, b"stand-in for a real MKV").expect("write MKV fixture");
    let output_dir = root.join("split-out");
    let plan = json!({
        "sourceMkv": source_mkv.display().to_string(),
        "outputDir": output_dir.display().to_string(),
        "segments": [
            {
                "fileName": "part1.mkv",
                "ranges": [{"startNs": 0u64, "endNs": 5_000_000_000u64}],
            },
            {
                "fileName": "part2.mkv",
                "ranges": [{"startNs": 5_000_000_000u64, "endNs": null}],
            },
        ],
        "totalDurationNs": 10_000_000_000u64,
    });
    let outcome = run_stdin(
        &context,
        &["split", "--plan", "-", "--dry-run", "--json"],
        &plan.to_string(),
    );
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["status"], "dry_run");
    assert_eq!(value["dryRun"], true);
    assert_eq!(value["executed"], false);
    assert_eq!(value["segments"].as_array().map(Vec::len), Some(2));
    assert!(
        !output_dir.exists(),
        "split --dry-run must not create the output dir"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// daemon --once / --max-cycles limits / --log-file on read-only paths
// ---------------------------------------------------------------------------

#[test]
fn daemon_once_with_disabled_config_is_exit_zero_and_reports_no_execution() {
    let root = temp_root("daemon-once-disabled");
    let context = context(&root);
    let config = root.join("headless.json");
    std::fs::write(&config, br#"{"enabled": false}"#).expect("write disabled config");
    let outcome = run(
        &context,
        &[
            "daemon",
            "--once",
            "--json",
            "--config",
            config.to_str().expect("utf-8 config path"),
        ],
    );
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "daemon");
    assert_eq!(value["mode"], "once");
    assert_eq!(value["enabled"], false);
    assert_eq!(value["webui"], false);
    assert_eq!(value["executesExternal"], false);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn daemon_once_dry_run_log_file_is_never_empty_and_stdout_stays_json() {
    let root = temp_root("daemon-once-log-file");
    let context = context(&root);
    let config = root.join("headless.json");
    std::fs::write(&config, b"{}").expect("write config fixture");
    let log_path = root.join("headless.log");
    let outcome = run(
        &context,
        &[
            "daemon",
            "--once",
            "--dry-run",
            "--json",
            "--log-file",
            log_path.to_str().expect("utf-8 log path"),
            "--config",
            config.to_str().expect("utf-8 config path"),
        ],
    );
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
    // stdout must still be exactly one JSON document (the log line is file-only).
    let value = json_outcome(&outcome);
    assert_eq!(value["mode"], "once");
    assert_eq!(value["dryRun"], true);

    let logged = std::fs::read_to_string(&log_path).expect("read --log-file");
    assert!(!logged.trim().is_empty(), "--log-file must not be 0 bytes");
    assert!(logged.contains("mode=once"), "{logged}");
    assert!(logged.contains("dryRun=true"), "{logged}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn daemon_max_cycles_above_the_limit_is_exit_2() {
    for raw in ["10001", "4294967295"] {
        let root = temp_root(&format!("max-cycles-limit-{raw}"));
        let outcome = run(&context(&root), &["daemon", "--max-cycles", raw, "--json"]);
        assert_eq!(
            outcome.exit_code,
            cli::EXIT_USAGE,
            "--max-cycles {raw}: {}",
            outcome.stderr
        );
        let value = json_outcome(&outcome);
        assert_eq!(value["ok"], false);
        assert_eq!(value["command"], "daemon");
        assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
        assert_eq!(value["error"]["exit_code"], cli::EXIT_USAGE);
        assert!(
            value["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("1..=10000")),
            "--max-cycles {raw} must mention the 1..=10000 range: {value}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

// ---------------------------------------------------------------------------
// Linux `cd probe` invalid drives: one unified CD_INVALID_DRIVE prefix
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
#[test]
fn cd_probe_invalid_drives_use_unified_code_without_double_prefix() {
    let root = temp_root("cd-probe-unified-invalid-drive");
    let context = context(&root);
    for drive in ["/dev/sr36", "/dev/sr99", "AA", "Z"] {
        let outcome = run(&context, &["cd", "probe", "--drive", drive, "--json"]);
        assert_eq!(
            outcome.exit_code,
            cli::EXIT_SOURCE,
            "drive={drive}: {}",
            outcome.stderr
        );
        let value = json_outcome(&outcome);
        assert_eq!(value["ok"], false, "drive={drive}: {value}");
        assert_eq!(value["command"], "cd probe");
        assert_eq!(
            value["error"]["code"], "CD_INVALID_DRIVE",
            "drive={drive}: {value}"
        );
        let message = value["error"]["message"].as_str().unwrap_or_default();
        assert_eq!(
            message.matches("[CD_INVALID_DRIVE]").count(),
            1,
            "drive={drive}: exactly one [CD_INVALID_DRIVE] prefix expected: {message}"
        );
        assert!(
            !message.contains("[INVALID_DRIVE]"),
            "drive={drive}: raw INVALID_DRIVE leaked: {message}"
        );
        assert!(
            !message.contains("Win32"),
            "drive={drive}: Win32 wording leaked on Linux: {message}"
        );
        // Linux 36 槽是既有协议限制（sr0..sr35）；非法/越界输入必须说明范围，
        // 且不存在设备不得提示权限。
        assert!(
            message.contains("sr0..sr35") || message.contains("0..=35"),
            "drive={drive}: Linux slot range must be stated: {message}"
        );
        assert!(
            !message.contains("权限"),
            "drive={drive}: nonexistent/invalid drive must not suggest permissions: {message}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
