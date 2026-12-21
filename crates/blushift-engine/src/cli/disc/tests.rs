use super::*;
use crate::cli::{EXIT_OK, EXIT_USAGE};

#[cfg(windows)]
const DRIVE: &str = "f:";
#[cfg(windows)]
const DRIVE_ID: &str = "F";
#[cfg(windows)]
const OUTPUT: &str = r"C:\blushift-test\video";

#[cfg(target_os = "linux")]
const DRIVE: &str = "/dev/SR10";
#[cfg(target_os = "linux")]
const DRIVE_ID: &str = "sr10";
#[cfg(target_os = "linux")]
const OUTPUT: &str = "/blushift-test/video";

fn invoke(args: &[&str]) -> (CliOutcome, Value) {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    let outcome = run("blushift-cli", &args);
    let value = serde_json::from_str(&outcome.stdout).expect("one JSON document");
    (outcome, value)
}

#[test]
fn group_and_subcommand_help_use_discovery_schema() {
    let (outcome, value) = invoke(&["--help", "--json"]);
    assert_eq!(outcome.exit_code, EXIT_OK);
    assert_eq!(value["command"], "disc");
    assert_eq!(value["help"], run("blushift-cli", &[]).stdout);
    for command in Command::ALL {
        let subcommand = command.name().split_once(' ').unwrap().1;
        let (outcome, value) = invoke(&[subcommand, "--help", "--json"]);
        assert_eq!(outcome.exit_code, EXIT_OK);
        assert_eq!(value["help"]["name"], command.name());
        assert_eq!(value["help"]["supports_dry_run"], command.writes_output());
        assert_eq!(value["help"]["mutating"], command.writes_output());
        assert_eq!(value["help"]["flags"][0]["name"], "--drive");
        assert_eq!(
            value["help"]["flags"][0]["required"],
            matches!(command, Command::Probe | Command::Backup)
        );
    }
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn rip_and_backup_plans_only_use_explicit_inputs() {
    let (outcome, value) = invoke(&[
        "rip",
        "--drive",
        DRIVE,
        "--title",
        "0",
        "--title=3",
        "--output",
        OUTPUT,
        "--timeout-seconds",
        "30",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(outcome.exit_code, EXIT_OK);
    assert!(outcome.stderr.is_empty());
    assert_eq!(value["command"], "disc rip");
    assert_eq!(value["schema_version"], REPORT_SCHEMA_VERSION);
    assert_eq!(value["dry_run"], true);
    assert_eq!(value["dryRun"], true);
    assert_eq!(value["plan"]["drive"], DRIVE_ID);
    assert_eq!(value["plan"]["selection"], "titles");
    assert_eq!(value["plan"]["title_ids"], json!([0, 3]));
    assert_eq!(value["plan"]["output"], OUTPUT);
    assert_eq!(value["plan"]["timeout_seconds"], 30);

    for all in [&["--all"][..], &["--title", "all"][..]] {
        let mut args = vec![
            "rip",
            "--drive",
            DRIVE,
            "--output",
            OUTPUT,
            "--dry-run",
            "--json",
        ];
        args.extend_from_slice(all);
        let (outcome, value) = invoke(&args);
        assert_eq!(outcome.exit_code, EXIT_OK);
        assert_eq!(value["plan"]["selection"], "all");
        assert_eq!(value["plan"]["title_ids"], json!([]));
    }

    let (outcome, value) = invoke(&[
        "backup",
        "--drive",
        DRIVE,
        "--output",
        OUTPUT,
        "--dry-run",
        "--json",
    ]);
    assert_eq!(outcome.exit_code, EXIT_OK);
    assert_eq!(value["command"], "disc backup");
    assert_eq!(value["plan"]["selection"], "all");
    assert_eq!(value["plan"]["decrypt"], false);
    assert_eq!(value["plan"]["output"], OUTPUT);
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn invalid_arguments_never_need_a_drive_and_keep_one_error_document() {
    let cases: &[&[&str]] = &[
        &["probe", "--json"],
        &["titles", "--drive=", "--json"],
        &["titles", "--drive", DRIVE, "--drive", DRIVE, "--json"],
        &["titles", "--drive", "disc:9999", "--json"],
        &["titles", "--drive", DRIVE, "--dry-run", "--json"],
        &[
            "rip",
            "--drive",
            DRIVE,
            "--output",
            OUTPUT,
            "--dry-run",
            "--json",
        ],
        &[
            "rip",
            "--drive",
            DRIVE,
            "--all",
            "--title",
            "0",
            "--output",
            OUTPUT,
            "--dry-run",
            "--json",
        ],
        &[
            "rip",
            "--drive",
            DRIVE,
            "--title",
            "3",
            "--title",
            "3",
            "--output",
            OUTPUT,
            "--dry-run",
            "--json",
        ],
        &[
            "rip",
            "--drive",
            DRIVE,
            "--title=4294967296",
            "--output",
            OUTPUT,
            "--dry-run",
            "--json",
        ],
        &[
            "rip",
            "--drive",
            DRIVE,
            "--all",
            "--output",
            "relative-path",
            "--dry-run",
            "--json",
        ],
        &[
            "rip",
            "--drive",
            DRIVE,
            "--all",
            "--output",
            OUTPUT,
            "--timeout-seconds=0",
            "--dry-run",
            "--json",
        ],
        &["backup", "--drive", DRIVE, "--dry-run", "--json"],
        &[
            "backup",
            "--drive",
            DRIVE,
            "--output",
            OUTPUT,
            "--title=0",
            "--dry-run",
            "--json",
        ],
        &[
            "backup",
            "--drive",
            DRIVE,
            "--output",
            OUTPUT,
            "--decrypt=example-secret",
            "--json",
        ],
    ];
    for args in cases {
        let (outcome, value) = invoke(args);
        assert_eq!(outcome.exit_code, EXIT_USAGE, "{args:?}");
        assert_eq!(value["ok"], false, "{args:?}");
        assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT", "{args:?}");
        assert_eq!(value["error"]["exit_code"], EXIT_USAGE, "{args:?}");
        assert!(!outcome.stdout.contains("example-secret"));
        assert!(!outcome.stderr.contains("example-secret"));
    }
}

#[cfg(windows)]
#[test]
fn normalizes_only_windows_drive_selectors() {
    for spec in ["f", "F:", r"\\.\f:"] {
        assert_eq!(normalize_drive(spec), Some('F'));
    }
    for spec in ["F,G", "/dev/sr0", r"F:\movies", "disk:0", "f:\n"] {
        assert_eq!(normalize_drive(spec), None);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn normalizes_only_linux_drive_selectors() {
    for spec in ["sr10", "SR10", "/dev/sr10", "dev:/dev/sr10", "a"] {
        assert_eq!(normalize_drive(spec), Some('a'));
    }
    for spec in [
        "F",
        "F:",
        "/dev/sr36",
        "sr1,sr2",
        "/dev/../sr0",
        "dev:sr1\n",
    ] {
        assert_eq!(normalize_drive(spec), None);
    }
}
