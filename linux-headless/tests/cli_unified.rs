//! Integration tests for the unified `blushift-linux-headless` CLI.
//!
//! These tests exercise the thin shell (in-process `run_with_stdin` plus a few
//! real-binary smokes). They never open an optical drive, execute MakeMKV /
//! cyanrip / mkvtoolnix, or touch the network. `daemon --once --dry-run` is the
//! only long-running entry that is exercised, and only in read-only planning
//! mode; it must not create the configured output directory.
//!
//! Hardware boundary (must stay honest): passing these tests proves CLI wiring,
//! JSON contracts, exit codes, and the Headless V2 dry-run boundary only — NOT
//! physical Linux BD/UHD reading, ripping, or eject verification.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use blushift_linux_headless::cli::{self, CliContext, CliOutcome};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "linux-headless-cli-{tag}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create test root");
    root
}

fn context() -> CliContext {
    CliContext::from_process(cli::CLI_NAME)
}

fn run(args: &[&str]) -> CliOutcome {
    let argv: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    cli::run_with_stdin(argv, &context(), None)
}

fn run_stdin(args: &[&str], stdin: &str) -> CliOutcome {
    let argv: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    cli::run_with_stdin(argv, &context(), Some(stdin))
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

fn run_bin(args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .output()
        .expect("spawn blushift-linux-headless")
}

fn run_bin_stdin(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(bin())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn blushift-linux-headless");
    child
        .stdin
        .take()
        .expect("child stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for child")
}

fn tool_ids(value: &Value) -> Vec<&str> {
    value["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["id"].as_str())
        .collect()
}

// ---------------------------------------------------------------------------
// Help / version / command surface
// ---------------------------------------------------------------------------

#[test]
fn help_lists_the_entire_unified_command_surface() {
    let help = run(&["--help"]);
    assert_eq!(help.exit_code, cli::EXIT_OK, "stderr={}", help.stderr);
    assert!(help.stdout.contains(cli::CLI_NAME), "{}", help.stdout);
    for needle in [
        "serve",
        "daemon",
        "drives",
        "history",
        "cd probe",
        "cd rip --request",
        "ps probe --source",
        "ps run --request",
        "ps install-redumper",
        "ps3 probe",
        "ps3 run --request",
        "probe",
        "rip",
        "export",
        "chapter",
        "chapter ocr --image",
        "chapter ai-models",
        "chapter ai-ocr",
        "chapter review (--source",
        "--file-index",
        "automation resolve",
        "history write-nfos",
        "chapter ocr-status",
        "split",
        "config",
        "tools",
        "paths",
        "capabilities",
        "schema",
    ] {
        assert!(
            help.stdout.contains(needle),
            "help is missing `{needle}`:\n{}",
            help.stdout
        );
    }

    // No arguments is help, not an error (unified CLI convention).
    let empty = run(&[]);
    assert_eq!(empty.exit_code, cli::EXIT_OK);
    assert!(empty.stdout.contains("serve"));
    assert!(empty.stdout.contains("daemon"));
}

#[test]
fn binary_help_and_version_smoke() {
    let version = run_bin(&["--version"]);
    assert!(
        version.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&version.stderr)
    );
    let version_text = String::from_utf8_lossy(&version.stdout);
    assert!(version_text.starts_with("blushift-linux-headless "));
    assert!(version_text.contains("blushift-core"));

    let help = run_bin(&["--help"]);
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("serve"));
    assert!(help_text.contains("cd probe"));

    let version = run_bin(&["--json", "--version"]);
    assert!(version.status.success());
    let value: Value = serde_json::from_slice(&version.stdout).expect("one version JSON document");
    assert_eq!(value["command"], "version");
    assert_eq!(value["version"], cli::VERSION);
    assert!(version.stderr.is_empty());

    let help = run_bin(&["cd", "probe", "--help", "--json"]);
    assert!(help.status.success());
    let value: Value = serde_json::from_slice(&help.stdout).expect("one help JSON document");
    assert_eq!(value["command"], "cd probe");
    assert!(value["help"].as_str().unwrap().contains("--drive"));
    assert!(help.stderr.is_empty());
}

#[test]
fn help_composes_with_json_for_the_unified_commands() {
    let commands: &[(&[&str], &str)] = &[
        (&[], "help"),
        (&["serve"], "serve"),
        (&["daemon"], "daemon"),
        (&["drives"], "drives"),
        (&["history"], "history"),
        (&["history", "check"], "history check"),
        (&["history", "write-nfos"], "history write-nfos"),
        (&["history", "forget"], "history forget"),
        (&["episodes"], "episodes"),
        (&["episodes", "search"], "episodes search"),
        (&["episodes", "seasons"], "episodes seasons"),
        (&["episodes", "list"], "episodes list"),
        (&["episodes", "match"], "episodes match"),
        (&["automation"], "automation"),
        (&["automation", "settings"], "automation settings"),
        (&["automation", "configure"], "automation configure"),
        (&["automation", "policy"], "automation policy"),
        (&["automation", "status"], "automation status"),
        (&["automation", "resolve"], "automation resolve"),
        (&["automation", "run"], "automation run"),
        (&["automation", "cancel"], "automation cancel"),
        (&["disc"], "disc"),
        (&["disc", "probe"], "disc probe"),
        (&["disc", "titles"], "disc titles"),
        (&["disc", "rip"], "disc rip"),
        (&["disc", "backup"], "disc backup"),
        (&["cd"], "cd"),
        (&["cd", "probe"], "cd probe"),
        (&["cd", "rip"], "cd rip"),
        (&["ps"], "ps"),
        (&["ps", "probe"], "ps probe"),
        (&["ps", "run"], "ps run"),
        (&["ps", "install-redumper"], "ps install-redumper"),
        (&["ps3"], "ps3"),
        (&["ps3", "probe"], "ps3 probe"),
        (&["ps3", "run"], "ps3 run"),
        (&["chapter"], "chapter"),
        (&["chapter", "scan"], "chapter scan"),
        (&["chapter", "apply"], "chapter apply"),
        (&["chapter", "ocr"], "chapter ocr"),
        (&["chapter", "ai-models"], "chapter ai-models"),
        (&["chapter", "ai-ocr"], "chapter ai-ocr"),
        (&["chapter", "review"], "chapter review"),
        (&["chapter", "ocr-status"], "chapter ocr-status"),
        (&["config"], "config"),
        (&["config", "validate"], "config validate"),
        (&["probe"], "probe"),
        (&["schema"], "schema"),
        (&["capabilities"], "capabilities"),
    ];
    for (prefix, command) in commands {
        let mut args = prefix.to_vec();
        args.push("--help");
        let human = run(&args);
        assert_eq!(human.exit_code, cli::EXIT_OK, "{args:?}: {}", human.stderr);
        assert!(
            serde_json::from_str::<Value>(&human.stdout).is_err(),
            "{args:?}"
        );
        for flags in [["--help", "--json"], ["--json", "--help"]] {
            let mut args = prefix.to_vec();
            args.extend(flags);
            let outcome = run(&args);
            assert_eq!(
                outcome.exit_code,
                cli::EXIT_OK,
                "{args:?}: {}",
                outcome.stderr
            );
            assert!(outcome.stderr.is_empty(), "{args:?}: {}", outcome.stderr);
            let value = json_outcome(&outcome);
            assert_eq!(value["ok"], true, "{args:?}");
            assert_eq!(
                value["schema_version"],
                cli::REPORT_SCHEMA_VERSION,
                "{args:?}"
            );
            assert_eq!(value["command"].as_str(), Some(*command), "{args:?}");
            if let Some(text) = value["help"].as_str() {
                assert_eq!(text, human.stdout.as_str(), "{args:?}");
            } else {
                assert_eq!(value["help"]["name"].as_str(), Some(*command), "{args:?}");
                assert!(value["help"]["usage"].is_string(), "{args:?}");
            }
        }
    }
}

#[test]
fn version_json_uses_the_same_version_as_plain_output() {
    let human = run(&["--version"]);
    for (args, command) in [
        (&["--version", "--json"][..], "version"),
        (&["--json", "version"][..], "version"),
        (&["serve", "--version", "--json"][..], "serve"),
        (&["daemon", "--json", "-V"][..], "daemon"),
    ] {
        let outcome = run(args);
        assert_eq!(
            outcome.exit_code,
            cli::EXIT_OK,
            "{args:?}: {}",
            outcome.stderr
        );
        assert!(outcome.stderr.is_empty());
        let version = json_outcome(&outcome);
        assert_eq!(version["ok"], true);
        assert_eq!(version["schema_version"], cli::REPORT_SCHEMA_VERSION);
        assert_eq!(version["command"], command);
        assert_eq!(version["program"], cli::CLI_NAME);
        assert_eq!(version["version"], cli::VERSION);
        assert_eq!(version["text"].as_str(), Some(human.stdout.as_str()));
    }
    for command in ["serve", "daemon"] {
        assert_eq!(run(&[command, "-V"]), human);
    }
}

#[test]
fn json_info_preserves_option_boundaries() {
    for (args, flag) in [
        (
            &["serve", "--config", "--version", "--json"][..],
            "--config",
        ),
        (
            &["daemon", "--max-cycles=--version", "--json"][..],
            "--max-cycles",
        ),
        (
            &["chapter", "scan", "--source", "--help", "--json"][..],
            "--source",
        ),
        (
            &["chapter", "apply", "--mkv", "--help", "--json"][..],
            "--mkv",
        ),
        (
            &["cd", "probe", "--drive", "--help", "--json"][..],
            "--drive",
        ),
        (
            &["cd", "rip", "--request", "--help", "--json"][..],
            "--request",
        ),
        (
            &["ps3", "run", "--request", "--help", "--json"][..],
            "--request",
        ),
        (
            &["chapter", "ocr", "--image", "--help", "--json"][..],
            "--image",
        ),
        (&["chapter", "scan", "--version", "--json"][..], "--version"),
        (&["cd", "probe", "--version", "--json"][..], "--version"),
    ] {
        let outcome = run(args);
        assert_eq!(
            outcome.exit_code,
            cli::EXIT_USAGE,
            "{args:?}: {}",
            outcome.stderr
        );
        let value = json_outcome(&outcome);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["exit_code"], cli::EXIT_USAGE);
        assert!(
            value["error"]["message"].as_str().unwrap().contains(flag),
            "{value}"
        );
    }

    let outcome = run(&["serve", "--bogus", "-V", "-h", "--json"]);
    assert_eq!(outcome.exit_code, cli::EXIT_OK);
    assert!(
        json_outcome(&outcome)["help"]
            .as_str()
            .unwrap()
            .contains("--once")
    );

    let outcome = run(&["daemon", "--config", "--", "--version", "--json"]);
    assert_eq!(outcome.exit_code, cli::EXIT_USAGE);
    assert!(outcome.stdout.is_empty());
    assert!(outcome.stderr.contains("--config"));
}

// ---------------------------------------------------------------------------
// Shared JSON contracts
// ---------------------------------------------------------------------------

#[test]
fn schema_tools_paths_and_capabilities_use_shared_contracts() {
    let schema = json_outcome(&run(&["schema", "--json"]));
    assert_eq!(schema["ok"], true);
    assert_eq!(schema["command"], "schema");
    assert!(schema["input_schemas"]["chapter_apply_chapters"].is_object());
    assert!(schema["input_schemas"]["split_plan"].is_object());
    let commands: Vec<&str> = schema["commands"]
        .as_array()
        .expect("commands")
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    for expected in [
        "probe",
        "rip",
        "export",
        "chapter scan",
        "chapter apply",
        "split",
        "config validate",
        "tools",
        "paths",
        "capabilities",
        "schema",
    ] {
        assert!(commands.contains(&expected), "schema missing `{expected}`");
    }

    let tools = json_outcome(&run(&["tools", "--json"]));
    assert_eq!(tools["ok"], true);
    assert_eq!(tools["executesTools"], false);
    let ids = tool_ids(&tools);
    for expected in ["makemkvcon", "cyanrip", "flac", "mkvmerge", "mkvextract", "mkvpropedit"] {
        assert!(
            ids.contains(&expected),
            "tools missing `{expected}`: {ids:?}"
        );
    }

    let paths = json_outcome(&run(&["paths", "--json"]));
    assert_eq!(paths["ok"], true);
    assert_eq!(paths["command"], "paths");
    for key in [
        "exeDir",
        "dataDir",
        "configDir",
        "stateDir",
        "cacheDir",
        "runtimeDir",
        "logsDir",
        "portableDepsDir",
    ] {
        assert!(paths.get(key).is_some(), "paths missing `{key}`: {paths}");
    }

    let capabilities = json_outcome(&run(&["capabilities", "--json"]));
    assert_eq!(capabilities["ok"], true);
    assert_eq!(capabilities["host"], "cli");
    assert_eq!(capabilities["features"]["playback"], false);
    assert_eq!(capabilities["features"]["chapterTools"], true);
    assert_eq!(capabilities["features"]["mkvSplit"], true);
    assert_eq!(capabilities["features"]["mkvSplitFlac"], true);
    assert_eq!(capabilities["features"]["mkvSplitSubtitles"], true);
    assert_eq!(capabilities["features"]["mkvSplitTrueHdPreroll"], true);
}

#[test]
fn schema_and_capabilities_cover_the_same_invocations() {
    let schema = json_outcome(&run(&["schema", "--json"]));
    assert_eq!(schema, json_outcome(&run(&["schema"])));
    let capabilities = json_outcome(&run(&["capabilities", "--json"]));
    let commands = schema["commands"].as_array().expect("schema commands");
    let availability = capabilities["commands"]
        .as_object()
        .expect("capability commands");
    let names: BTreeSet<&str> = commands
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), commands.len(), "duplicate schema names");
    let callable: BTreeSet<&str> = availability
        .values()
        .filter(|row| row["available"] == true)
        .map(|row| row["cliCommand"].as_str().expect("invocable command"))
        .collect();
    assert_eq!(names, callable);

    let find = |name: &str| {
        commands
            .iter()
            .find(|entry| entry["name"] == name)
            .expect("command schema")
    };
    let flag = |name: &str, option: &str| {
        find(name)["flags"]
            .as_array()
            .unwrap()
            .iter()
            .find(|flag| flag["name"] == option)
    };
    for (name, mutating, dry_run, stdin) in [
        ("serve", true, true, false),
        ("daemon", true, true, false),
        ("drives", false, false, false),
        ("history", false, false, false),
        ("history check", false, false, true),
        ("history write-nfos", true, true, true),
        ("history forget", true, true, false),
        ("episodes search", false, false, false),
        ("episodes seasons", false, false, false),
        ("episodes list", false, false, false),
        ("episodes match", false, false, true),
        ("automation settings", false, false, false),
        ("automation configure", true, true, true),
        ("automation policy", true, true, false),
        ("automation status", false, false, false),
        ("automation run", true, false, false),
        ("automation cancel", true, false, false),
        ("automation resolve", true, false, false),
        ("disc probe", false, false, false),
        ("disc titles", false, false, false),
        ("disc rip", true, true, false),
        ("disc backup", true, true, false),
        ("cd probe", false, false, false),
        ("cd rip", true, true, true),
        ("ps probe", false, false, false),
        ("ps run", true, true, true),
        ("ps install-redumper", true, true, false),
        ("ps3 probe", false, false, false),
        ("ps3 run", true, true, true),
        ("chapter ocr", false, false, false),
        ("chapter ai-models", false, false, true),
        ("chapter ai-ocr", false, false, true),
        ("chapter review", false, false, false),
        ("chapter ocr-status", false, false, false),
        ("help", false, false, false),
        ("version", false, false, false),
    ] {
        let entry = find(name);
        assert_eq!(entry["mutating"], mutating, "{name}");
        assert_eq!(entry["supports_dry_run"], dry_run, "{name}");
        assert_eq!(entry["supports_stdin"], stdin, "{name}");
        let id = name.replace([' ', '-'], "_");
        let row = availability.get(&id).expect("CLI capability row");
        assert_eq!(row["mutating"], mutating, "{name}");
        assert_eq!(row["supportsDryRun"], dry_run, "{name}");
        assert_eq!(row["supportsStdin"], stdin, "{name}");
        assert_eq!(row["cliCommand"], name);
        assert_eq!(row["available"], true);
    }
    assert!(flag("serve", "--no-daemon").is_some());
    assert!(flag("daemon", "--no-daemon").is_none());
    for name in ["serve", "daemon"] {
        for option in [
            "--bind",
            "--port",
            "--web-dir",
            "--once",
            "--max-cycles",
            "--version",
        ] {
            assert!(flag(name, option).is_some(), "{name} {option}");
        }
    }
    for (name, option) in [
        ("disc probe", "--drive"),
        ("episodes search", "--keyword"),
        ("episodes search", "--provider"),
        ("episodes list", "--provider"),
        ("episodes seasons", "--id"),
        ("episodes match", "--show"),
        ("episodes match", "--season"),
        ("episodes match", "--job"),
        ("automation run", "--drive"),
        ("automation policy", "--key"),
        ("automation resolve", "--review"),
        ("automation configure", "--patch"),
        ("disc rip", "--output"),
        ("disc backup", "--drive"),
        ("disc backup", "--output"),
        ("cd probe", "--drive"),
        ("cd rip", "--request"),
        ("ps probe", "--source"),
        ("ps run", "--request"),
        ("ps3 run", "--request"),
        ("chapter ocr", "--image"),
        ("chapter ocr", "--count"),
        ("history write-nfos", "--entries"),
        ("history forget", "--job"),
    ] {
        assert_eq!(flag(name, option).unwrap()["required"], true);
    }
    for name in ["disc titles", "disc rip"] {
        assert_eq!(
            find(name)["exactly_one_of"],
            json!([["--drive", "--source"]])
        );
        for opt in ["--drive", "--source"] {
            assert_eq!(flag(name, opt).unwrap()["required"], false);
        }
    }
    assert!(flag("disc rip", "--expect-layout").is_some());
    for opt in [
        "--source",
        "--image",
        "--job",
        "--file-index",
        "--cut",
        "--split-dir",
    ] {
        assert_eq!(flag("chapter review", opt).unwrap()["required"], false);
    }
    assert_eq!(
        flag("episodes match", "--assign").unwrap()["repeatable"],
        true
    );
    for name in ["episodes search", "episodes seasons", "episodes list"] {
        assert_eq!(find(name)["network"], true);
        assert!(flag(name, "--api-key").is_none());
        assert!(flag(name, "--api-key-env").is_some());
    }
    for name in [
        "episodes match",
        "history check",
        "history write-nfos",
        "automation configure",
    ] {
        let id = name.replace([' ', '-'], "_");
        assert!(find(name)["input_schema"].is_object());
        assert_eq!(schema["input_schemas"][id], find(name)["input_schema"]);
    }
    for (id, invocation) in [
        ("capture_history_check", "history check"),
        ("capture_history_write_nfos", "history write-nfos"),
        ("capture_history_forget", "history forget"),
        ("episodes_match", "episodes match"),
        ("tmdb_tv_search", "episodes search"),
        ("tmdb_tv_details", "episodes seasons"),
        ("tmdb_tv_season", "episodes list"),
        ("bgm_search", "episodes search"),
        ("bgm_episodes", "episodes list"),
        ("headless_status", "automation status"),
        ("headless_settings_get", "automation settings"),
        ("headless_settings_set", "automation configure"),
        ("headless_resolve_review", "automation resolve"),
        ("headless_run_now", "automation run"),
        ("headless_cancel", "automation cancel"),
    ] {
        assert_eq!(availability[id]["cliCommand"], invocation);
        assert_eq!(
            availability[id]["requiresLocalWebUi"],
            invocation.starts_with("automation ")
        );
    }
    assert!(flag("chapter review", "--output").is_none());
    for option in ["--image", "--page-start"] {
        assert_eq!(flag("chapter review", option).unwrap()["repeatable"], true);
    }
    assert_eq!(find("export")["flags"], find("rip")["flags"]);
    assert_eq!(
        schema["input_schemas"]["cd_rip_request"],
        find("cd rip")["input_schema"]
    );
    for (name, option) in [
        ("ps install-redumper", "--offline"),
        ("ps install-redumper", "--dry-run"),
        ("ps install-redumper", "--progress"),
        ("ps3 probe", "--drive"),
        ("ps3 probe", "--source"),
        ("ps3 run", "--dry-run"),
        ("ps3 run", "--progress"),
    ] {
        assert_eq!(flag(name, option).unwrap()["required"], false);
    }
    let disc = &schema["input_schemas"]["ps_run_request"];
    assert_eq!(disc, &find("ps run")["input_schema"]);
    assert_eq!(disc["additionalProperties"], false);
    assert_eq!(disc["required"], json!(["action", "drive", "outputDir"]));
    assert_eq!(disc["properties"]["action"]["enum"], json!(["raw"]));
    assert!(disc["properties"].get("sourcePath").is_none());
    assert_eq!(disc["properties"]["allowDownloads"]["default"], false);
    assert_eq!(availability["ps_probe"]["group"], "ps");
    assert_eq!(availability["ps_probe"]["confirmRequired"], false);
    for id in ["ps_run", "ps_install_redumper"] {
        assert_eq!(availability[id]["group"], "ps");
        assert_eq!(availability[id]["confirmRequired"], true);
    }
    let request = &schema["input_schemas"]["ps3_run_request"];
    assert_eq!(request, &find("ps3 run")["input_schema"]);
    assert_eq!(request["additionalProperties"], false);
    assert_eq!(request["max_bytes"], 1_048_576);
    assert_eq!(
        request["properties"]["action"]["enum"],
        json!(["raw", "decrypt", "export"])
    );
    assert!(request["properties"].get("allowDownloads").is_none());
    assert_eq!(find("ps3 run")["output"]["progress"]["stream"], "stderr");
    for id in ["ps3_probe", "ps3_run"] {
        assert_eq!(availability[id]["group"], "ps3");
        assert_eq!(availability[id]["confirmRequired"], id == "ps3_run");
    }
    assert_eq!(availability["disc_probe_drive"]["cliCommand"], "disc probe");
    assert_eq!(
        availability["disc_list_titles"]["cliCommand"],
        "disc titles"
    );
    assert_eq!(availability["makemkv_rip_start"]["cliCommand"], "disc rip");
    assert_eq!(
        availability["makemkv_backup_start"]["cliCommand"],
        "disc backup"
    );
    assert_eq!(availability["cd_rip_start"]["cliCommand"], "cd rip");
    assert_eq!(availability["cd_probe_toc"]["cliCommand"], "cd probe");
    assert_eq!(availability["chapter_mkv_split"]["cliCommand"], "split");
    assert_eq!(
        availability["chapter_ocr_engine_status"]["cliCommand"],
        "chapter ocr-status"
    );

    let human = run(&["capabilities"]);
    assert_eq!(human.exit_code, cli::EXIT_OK);
    assert!(human.stdout.contains("cd probe, cd rip"));
    assert!(human.stdout.contains("chapter ocr, chapter ocr-status"));
    assert!(human.stdout.contains("split"));

    let core_schema = json_outcome(&blushift_core::cli::run(
        &["schema".to_string()],
        &context(),
    ));
    let core_commands = core_schema["commands"].as_array().unwrap();
    assert!(core_commands.iter().all(|entry| entry["name"] != "serve"));
    assert!(core_commands.iter().all(|entry| entry["name"] != "cd rip"));
    let core_capabilities = json_outcome(&blushift_core::cli::run(
        &["capabilities".to_string(), "--json".to_string()],
        &context(),
    ));
    assert!(core_capabilities["commands"].get("serve").is_none());
    assert_eq!(
        core_capabilities["commands"]["cd_probe_toc"]["available"],
        false
    );
}

#[test]
fn physical_disc_export_plans_require_a_source_and_do_not_create_output() {
    let root = temp_root("disc-dry-run");
    let output = root.join("unused");
    let drive = if cfg!(windows) { "Z:" } else { "/dev/sr10" };
    for command in ["rip", "backup"] {
        let mut args = vec![
            "disc",
            command,
            "--output",
            output.to_str().unwrap(),
            "--all",
            "--dry-run",
            "--json",
        ];
        let missing = run(&args);
        assert_eq!(missing.exit_code, cli::EXIT_USAGE);
        assert!(
            json_outcome(&missing)["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--drive")
        );
        args.extend(["--drive", drive]);
        let outcome = run(&args);
        assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
        let plan = json_outcome(&outcome);
        assert_eq!(plan["command"], format!("disc {command}"));
        assert_eq!(plan["dry_run"], true);
        assert_eq!(plan["plan"]["output"], output.to_str().unwrap());
        assert!(!output.exists());
    }
    let args = [
        "disc",
        "rip",
        "--drive",
        drive,
        "--output",
        output.to_str().unwrap(),
        "--title",
        "smart",
        "--dry-run",
        "--json",
    ];
    let smart = run(&args);
    assert_eq!(smart.exit_code, cli::EXIT_OK, "{}", smart.stderr);
    let value = json_outcome(&smart);
    assert_eq!(value["plan"]["selection"], "smart");
    assert_eq!(value["plan"]["title_ids"], json!([]));
    let key = format!("v1:{}", "a".repeat(64));
    let weak = format!("weak:{}", "b".repeat(64));
    for expected in [&key, &weak] {
        let mut pinned = args.to_vec();
        pinned.extend(["--expect-layout", expected]);
        let result = run(&pinned);
        assert_eq!(result.exit_code, cli::EXIT_OK);
        assert_eq!(
            json_outcome(&result)["plan"]["expectedLayoutKey"],
            expected.as_str()
        );
        for prefix in ["iso", "file"] {
            let spec = format!("{prefix}:{}", root.join("disc").display());
            let mut local = pinned.clone();
            local[2] = "--source";
            local[3] = &spec;
            let planned = run(&local);
            assert_eq!(planned.exit_code, cli::EXIT_OK, "{}", planned.stderr);
            assert_eq!(json_outcome(&planned)["plan"]["source"], spec);
        }
    }
    for conflict in [
        &["--expect-layout", "v1:short"][..],
        &["--source", "file:relative"],
        &["--all"][..],
        &["--title", "3"],
        &["--title", "smart"],
        &["--title", "all"],
    ] {
        let mut more = args.to_vec();
        more.extend_from_slice(conflict);
        assert_eq!(run(&more).exit_code, cli::EXIT_USAGE, "{more:?}");
    }
    assert!(!output.exists());
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn history_reads_only_the_local_index_after_restart() {
    let root = temp_root("history");
    let history = root.join("Blushift").join("capture-history");
    let list = || {
        let output = Command::new(bin())
            .env("XDG_DATA_HOME", &root)
            .env("LOCALAPPDATA", &root)
            .env("HOME", &root)
            .env("USERPROFILE", &root)
            .args(["history", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["command"], "history");
        result["records"].clone()
    };
    assert_eq!(list(), json!([]));
    assert!(!history.exists());
    std::fs::create_dir_all(&history).unwrap();
    let record = json!({
        "version": 1, "jobId": "bd-42", "finishedAt": "2026-01-02T03:04:05Z",
        "mode": "mkv", "origin": "manual", "outcome": "success", "name": "Episode 7",
        "files": [{"path": root.join("offline.mkv"), "titleId": 7}], "titleIds": [7]
    });
    std::fs::write(history.join("capture-bd-42.json"), record.to_string()).unwrap();
    std::fs::write(history.join("capture-bad.json"), b"{").unwrap();
    let reopened = list();
    assert_eq!(reopened.as_array().unwrap().len(), 1);
    assert_eq!(reopened[0]["jobId"], "bd-42");
    assert_eq!(reopened[0]["files"][0]["titleId"], 7);
    assert_eq!(
        run(&["history", "--file", "other", "--json"]).exit_code,
        cli::EXIT_USAGE
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn control_help_is_json_even_when_the_flag_precedes_a_subcommand() {
    for group in ["automation", "episodes"] {
        let value = json_outcome(&run(&[group, "--json"]));
        assert_eq!(value["command"], group);
        assert!(value["help"].as_str().unwrap().contains(group));
    }
    for (group, sub) in [
        ("automation", "resolve"),
        ("episodes", "match"),
        ("history", "forget"),
    ] {
        let first = json_outcome(&run(&[group, "--json", sub, "--help"]));
        assert_eq!(first, json_outcome(&run(&[group, sub, "--help", "--json"])));
    }
}

#[test]
fn history_and_service_controls_fail_closed_before_reading_private_files() {
    let id = "0".repeat(32);
    for opts in [
        &["history", "forget", "--job", "../../data"][..],
        &["history", "check", "--query", "-", "--job", "bd-42"],
        &["history", "check", "--query", "-"],
        &["history", "write-nfos", "--job", "bd-42", "--entries", "-"],
        &[
            "automation",
            "policy",
            "--key",
            "slot:sr36",
            "--mode",
            "smart",
        ],
        &["automation", "policy", "--key", "slot:F", "--mode", "guess"],
        &[
            "automation",
            "resolve",
            "--review",
            &id,
            "--title",
            "1",
            "--title",
            "1",
        ],
        &[
            "automation",
            "resolve",
            "--review",
            &id,
            "--title",
            "0",
            "--skip",
        ],
        &["automation", "resolve", "--review", &id],
        &["automation", "resolve", "--review", "not-an-id", "--skip"],
        &["automation", "configure", "--patch", "-"],
        &["automation", "status", "--port", "80"],
        &["automation", "status", "--token", "synthetic-private"],
        &["automation", "cancel"],
        &["automation", "cancel", "--drive", "F", "--all"],
        &[
            "episodes",
            "search",
            "--provider",
            "audio",
            "--keyword",
            "Demo",
        ],
        &[
            "episodes",
            "search",
            "--provider",
            "tmdb",
            "--keyword",
            "Demo",
            "--api-key",
            "synthetic-private",
        ],
        &[
            "episodes",
            "search",
            "--provider",
            "bangumi",
            "--keyword",
            "Demo",
            "--type",
            "music",
        ],
        &["episodes", "list", "--provider", "tmdb", "--id", "1"],
        &[
            "episodes",
            "list",
            "--provider",
            "tmdb",
            "--id",
            "1",
            "--season",
            "201",
        ],
        &[
            "episodes",
            "list",
            "--provider",
            "bangumi",
            "--id",
            "1",
            "--season",
            "1",
        ],
        &["episodes", "seasons", "--id", "0"],
        &[
            "episodes",
            "seasons",
            "--id",
            "1",
            "--api-key-env",
            "synthetic-private",
        ],
        &[
            "episodes",
            "match",
            "--job",
            "bd-42",
            "--show",
            "Series",
            "--season",
            "1",
            "--catalog",
            "-",
        ],
        &[
            "episodes", "match", "--job", "bd-42", "--show", "Series", "--season", "1", "--assign",
            "0=0",
        ],
        &[
            "episodes", "match", "--job", "bd-42", "--show", "Series", "--season", "1", "--assign",
            "0=skip", "--assign", "0=1",
        ],
        &["automation", "run", "--drive", "invalid"],
        &["chapter", "review", "--job", "bd-42"],
        &["chapter", "review", "--source", "demo.mkv", "--cut", "2"],
    ] {
        let mut args = opts.to_vec();
        args.push("--json");
        let out = run_stdin(&args, r#"{"path":"synthetic-private"}"#);
        assert_eq!(out.exit_code, cli::EXIT_USAGE, "{opts:?} {}", out.stderr);
        assert_eq!(json_outcome(&out)["error"]["code"], "CLI_INVALID_ARGUMENT");
        assert!(
            !out.stdout.contains("synthetic-private") && !out.stderr.contains("synthetic-private")
        );
    }
    let root = temp_root("no-webui");
    let settings = root.join("Blushift").join("webui-settings.json");
    let status = || {
        Command::new(bin())
            .env("XDG_DATA_HOME", &root)
            .env("LOCALAPPDATA", &root)
            .env("HOME", &root)
            .env("USERPROFILE", &root)
            .args(["automation", "status", "--json"])
            .output()
            .unwrap()
    };
    let out = status();
    assert_eq!(out.status.code(), Some(cli::EXIT_SOURCE));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"]["code"],
        "WEBUI_SETTINGS_UNAVAILABLE"
    );
    assert!(!settings.exists());
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let broken = br#"{"token":"synthetic-private","port":"invalid"}"#;
    std::fs::write(&settings, broken).unwrap();
    let out = status();
    assert_eq!(out.status.code(), Some(cli::EXIT_SOURCE));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("synthetic-private"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("synthetic-private"));
    assert_eq!(std::fs::read(settings).unwrap(), broken);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn cd_rip_receives_injected_stdin_before_any_live_work() {
    let args = ["cd", "rip", "--request", "-", "--dry-run", "--json"];
    let schema = json_outcome(&run(&["schema", "--json"]));
    let request = &schema["input_schemas"]["cd_rip_request"]["examples"][0];
    assert_eq!(request["accurateRip"], false);
    assert_eq!(request["ctdb"], false);
    let dry_run = run_stdin(&args, &request.to_string());
    assert_eq!(dry_run.exit_code, cli::EXIT_OK, "{}", dry_run.stderr);
    let plan = json_outcome(&dry_run);
    assert_eq!(plan["ok"], true);
    assert_eq!(plan["command"], "cd rip");
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["plan"]["outputDir"], request["outputDir"]);

    let outcome = run_stdin(&args, "not a JSON request");
    assert_eq!(outcome.exit_code, cli::EXIT_USAGE);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], false);
    assert_eq!(value["command"], "cd rip");
    assert_eq!(value["error"]["code"], "CD_REQUEST_INVALID");
}

#[test]
fn ps_preview_checks_redumper_and_requires_a_drive() {
    let root = temp_root("ps-preview");
    let output = root.join("new");
    let mut request = json_outcome(&run(&["schema", "--json"]))["input_schemas"]["ps_run_request"]
        ["examples"][0]
        .clone();
    request["redumperPath"] = json!(bin());
    request["outputDir"] = json!(output);
    let args = ["ps", "run", "--request=-", "--dry-run", "--json"];
    let preview = run_bin_stdin(&args, &request.to_string());
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stdout)
    );
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(report["command"], "ps run");
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["executesExternal"], false);
    assert_eq!(report["redumper"]["sha256"].as_str().unwrap().len(), 64);
    assert!(report["image"].is_null());
    let execution = run_stdin(
        &["ps", "run", "--request=-", "--json"],
        &request.to_string(),
    );
    assert_eq!(
        json_outcome(&execution)["error"]["code"],
        "PS_CONFIRM_REQUIRED"
    );
    let mut unknown = request.clone();
    unknown["action"] = json!("unknown");
    let mut missing_drive = request.clone();
    missing_drive.as_object_mut().unwrap().remove("drive");
    request["sourcePath"] = json!(root.join("game.iso"));
    for invalid in [json!({}), json!([]), unknown, missing_drive, request] {
        let result = run_stdin(&args, &invalid.to_string());
        assert_eq!(result.exit_code, cli::EXIT_USAGE);
        assert_eq!(json_outcome(&result)["error"]["code"], "PS_REQUEST_INVALID");
    }
    assert!(!output.exists());
    std::fs::remove_dir(&root).unwrap();
}

#[test]
fn playstation_rejects_unknown_commands_and_invalid_options_before_accessing_inputs() {
    for args in [
        &["ps3", "probe", "--json"][..],
        &["ps3", "probe", "--drive=G", "--source=game.iso", "--json"],
        &["ps3", "probe", "--source", "--help", "--json"],
        &["ps", "probe", "--drive=G", "--json"],
        &["ps", "unknown", "--json"],
        &["ps3", "unknown", "--json"],
        &["ps", "install-redumper", "--offline=", "--json"],
        &["ps", "install-redumper", "--url=other", "--json"],
        &["ps3", "install-redumper", "--json"],
        &["ps3", "run", "--json"],
        &["ps3", "run", "--request=-", "--request=-", "--json"],
        &["ps3", "run", "--request=-", "--progress=true", "--json"],
        &["ps3", "--json", "run", "--request=-", "--json"],
    ] {
        let outcome = run_stdin(args, "not JSON");
        assert_eq!(outcome.exit_code, cli::EXIT_USAGE, "{args:?}");
        assert_eq!(
            json_outcome(&outcome)["error"]["code"],
            "CLI_INVALID_ARGUMENT"
        );
    }
}

#[test]
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
fn redumper_install_preview_checks_pins_without_using_path_or_writing_files() {
    let root = temp_root("ps-install");
    let data = root.join("data");
    let tool = if cfg!(windows) {
        "redumper.exe"
    } else {
        "redumper"
    };
    let fake = root.join(tool);
    std::fs::write(&fake, b"not a release").unwrap();
    let mut command = Command::new(bin());
    command
        .env("LOCALAPPDATA", &data)
        .env("XDG_DATA_HOME", &data)
        .env("PATH", &root);
    command.args(["ps", "install-redumper", "--dry-run", "--json"]);
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["componentId"], "redumper");
    assert_eq!(report["archiveSha256"].as_str().unwrap().len(), 64);
    assert_eq!(report["dryRun"], true);
    assert_eq!(report["ready"], false);
    assert!(report["path"].is_null());
    assert!(PathBuf::from(report["targetPath"].as_str().unwrap()).starts_with(&data));
    assert_eq!(report["cliSha256"].as_str().unwrap().len(), 64);
    assert_ne!(report["archiveSha256"], report["cliSha256"]);
    let invalid = command.arg("--offline").arg(&fake).output().unwrap();
    assert!(!invalid.status.success());
    let error: Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert_eq!(error["error"]["code"], "VERIFY_FAILED");
    assert!(!data.exists());
    std::fs::remove_file(fake).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn ps3_probe_rejects_missing_source() {
    let root = temp_root("ps3-inputs");
    let source = root.join("missing.iso");
    let probe = run(&[
        "ps3",
        "probe",
        "--source",
        source.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(probe.exit_code, cli::EXIT_SOURCE, "{}", probe.stderr);
    assert_eq!(json_outcome(&probe)["command"], "ps3 probe");
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn ps3_run_dry_run_accepts_file_and_bounded_stdin_without_writing_output() {
    let root = temp_root("ps3-dry-run");
    let output = root.join("new-output");
    let schema = json_outcome(&run(&["schema"]));
    let mut request = schema["input_schemas"]["ps3_run_request"]["examples"][0].clone();
    request["outputDir"] = json!(output);
    request["waitForDiscSeconds"] = json!(1);
    let text = request.to_string();
    let args = [
        "ps3",
        "run",
        "--request=-",
        "--dry-run",
        "--progress",
        "--json",
    ];
    let binary = run_bin_stdin(&args, &text);
    assert!(binary.status.success(), "{binary:?}");
    assert!(binary.stderr.is_empty());
    let report: Value = serde_json::from_slice(&binary.stdout).expect("one PS3 report");
    assert_eq!(report["command"], "ps3 run");
    assert_eq!(report["ok"], true);
    assert_eq!(report["dry_run"], true);

    let properties = &schema["input_schemas"]["ps3_run_request"]["properties"];
    assert_eq!(properties["decryptBeforeExport"]["default"], false);
    assert_eq!(properties["useRedump"]["default"], false);
    assert_eq!(properties["dkeyDir"]["type"], "string");
    assert_eq!(properties["dkeyPath"]["type"], "string");
    let mut export = request.clone();
    export["action"] = json!("export");
    let result = run_stdin(&args, &export.to_string());
    assert_eq!(result.exit_code, cli::EXIT_OK, "{}", result.stderr);
    assert_eq!(
        json_outcome(&result)["stages"],
        json!(["wait", "probe", "raw", "export"])
    );
    assert!(!output.exists());
    export["decryptBeforeExport"] = json!(true);
    let plan = json_outcome(&run_stdin(&args, &export.to_string()));
    assert_eq!(
        plan["stages"],
        json!(["wait", "probe", "raw", "keyLookup", "decrypt", "export"])
    );
    assert_eq!(plan["useRedump"], false);
    request["action"] = json!("decrypt");
    let plan = json_outcome(&run_stdin(&args, &request.to_string()));
    assert_eq!(
        plan["stages"],
        json!(["wait", "probe", "raw", "keyLookup", "decrypt"])
    );
    assert_eq!(plan["useRedump"], false);
    assert!(plan.get("keySource").is_none());
    request["useRedump"] = json!(true);
    request["dkeyDir"] = json!(root.join("missing-keys"));
    let automatic = run_stdin(&args, &request.to_string());
    assert_eq!(automatic.exit_code, cli::EXIT_OK, "{}", automatic.stderr);
    let plan = json_outcome(&automatic);
    assert_eq!(plan["useRedump"], true);
    assert_eq!(
        plan["stages"],
        json!(["wait", "probe", "raw", "keyLookup", "decrypt"])
    );
    assert!(plan.get("keySource").is_none());
    request["dkeyPath"] = json!(root.join("missing.key"));
    assert_eq!(
        run_stdin(&args, &request.to_string()).exit_code,
        cli::EXIT_USAGE
    );

    let mut padded = format!("\u{feff}{text}");
    padded.push_str(&" ".repeat(1_048_576 - padded.len()));
    let path = root.join("request.json");
    let file_args = [
        "ps3",
        "--json",
        "run",
        "--request",
        path.to_str().unwrap(),
        "--dry-run",
    ];
    let missing = run(&file_args);
    assert_eq!(missing.exit_code, cli::EXIT_SOURCE);
    assert_eq!(json_outcome(&missing)["error"]["code"], "PS3_REQUEST_IO");
    std::fs::write(&path, &padded).unwrap();
    for outcome in [run_stdin(&args, &padded), run(&file_args)] {
        assert_eq!(outcome.exit_code, cli::EXIT_OK, "{}", outcome.stderr);
        assert_eq!(json_outcome(&outcome)["dry_run"], true);
    }
    padded.push(' ');
    std::fs::write(&path, &padded).unwrap();
    for outcome in [run_stdin(&args, &padded), run(&file_args)] {
        assert_eq!(outcome.exit_code, cli::EXIT_USAGE);
        assert_eq!(
            json_outcome(&outcome)["error"]["code"],
            "PS3_REQUEST_TOO_LARGE"
        );
    }
    for invalid in [
        "[]".to_owned(),
        format!("{text}{{}}"),
        text.replacen('{', r#"{"action":"raw","#, 1),
        text.replacen('{', r#"{"confirmOwnDisc":true,"#, 1),
        text.replacen('{', r#"{"allowDownloads":false,"#, 1),
        text.replace(r#""raw""#, r#""unknown""#),
    ] {
        let outcome = run_stdin(&args, &invalid);
        assert_eq!(outcome.exit_code, cli::EXIT_USAGE);
        assert_eq!(
            json_outcome(&outcome)["error"]["code"],
            "PS3_REQUEST_INVALID"
        );
    }
    assert!(!output.exists());
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn config_validate_reads_stdin_and_reports_v2_fallbacks() {
    let root = temp_root("config-validate");
    let valid = json!({
        "enabled": true,
        "outputDir": root.display().to_string(),
        "mode": "mkv"
    });
    let outcome = run_stdin(
        &["config", "validate", "--file", "-", "--json"],
        &valid.to_string(),
    );
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "stderr={}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "config validate");
    assert_eq!(value["valid"], true);
    assert_eq!(value["source"], "stdin");
    assert_eq!(value["normalized"]["mode"], "mkv");

    let mut smart = valid.clone();
    smart["mkvScope"] = json!(" Smart ");
    smart["drivePolicies"] =
        json!({"slot:sr10": "review", "slot:F": "inherit", "slot:G": "observe"});
    let validate = |settings: &Value| {
        let out = run_stdin(
            &["config", "validate", "--file", "-", "--json"],
            &settings.to_string(),
        );
        assert_eq!(out.exit_code, cli::EXIT_OK, "{}", out.stderr);
        json_outcome(&out)
    };
    let checked = validate(&smart);
    assert_eq!(checked["normalized"]["mkvScope"], "smart");
    assert_eq!(
        checked["normalized"]["drivePolicies"],
        json!({"slot:sr10":"review", "slot:G":"observe"})
    );
    assert_eq!(checked["normalized"]["enabled"], true);
    smart["drivePolicies"]["slot:sr36"] = json!("smart");
    let invalid = run_stdin(
        &["config", "validate", "--file", "-", "--json"],
        &smart.to_string(),
    );
    assert_eq!(invalid.exit_code, cli::EXIT_USAGE);
    let error = json_outcome(&invalid);
    assert_eq!(error["error"]["code"], "HEADLESS_CONFIG_INVALID");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("drivePolicies")
    );

    let repairable = json!({
        "outputDir": "relative/out",
        "webhookUrl": "ftp://example.test/private-hook?token=fixture-secret"
    });
    let outcome = run_stdin(
        &["config", "validate", "--file", "-", "--json"],
        &repairable.to_string(),
    );
    assert_eq!(outcome.exit_code, cli::EXIT_OK);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], true);
    assert_eq!(value["valid"], true);
    assert_eq!(value["normalized"]["outputDir"], "");
    assert_eq!(value["normalized"]["webhookUrl"], "");
    let warnings = value["warnings"].as_array().expect("warnings");
    for field in ["outputDir", "webhookUrl"] {
        assert!(
            warnings
                .iter()
                .filter_map(Value::as_str)
                .any(|warning| warning.contains(field))
        );
    }
    assert!(!outcome.stdout.contains("fixture-secret"));
    assert!(!outcome.stderr.contains("fixture-secret"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn config_validate_file_and_headless_startup_share_v2_settings() {
    let root = temp_root("config-validate-v2");
    // A trailing space is part of the path on POSIX.
    let path = root.join(if cfg!(windows) {
        "headless-settings.json"
    } else {
        "headless-settings.json "
    });
    let output = root.join("out");
    let config = json!({
        "schemaVersion": 2,
        "enabled": true,
        "dryRun": true,
        "allowedDiscKinds": [],
        "outputDir": output,
        "mode": " MKV ",
        "cdEnabled": true,
        "cdWholeImage": false,
        "cdSplitTracks": true,
        "ejectOnFailure": false,
        "failureEject": "always",
        "pollIntervalMs": 500,
        "cdOffset": 42,
        "makemkvPath": "/legacy/makemkvcon",
        "cyanripPath": "/legacy/cyanrip",
        "flacPath": "/legacy/flac",
        "logFile": "/legacy/headless.log",
        "webhookUrl": " https://user:fixture-pass@example.test/private-hook?token=fixture-secret "
    })
    .to_string();
    std::fs::write(&path, &config).expect("write config fixture");
    let path_arg = path.to_str().expect("utf-8 path");
    let validated = run(&["config", "validate", "--file", path_arg, "--json"]);
    assert_eq!(validated.exit_code, cli::EXIT_OK, "{}", validated.stderr);
    let value = json_outcome(&validated);
    assert_eq!(value["source"], path_arg);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["valid"], true);
    let normalized = &value["normalized"];
    assert_eq!(normalized["enabled"], false);
    assert_eq!(normalized["ejectOnFailure"], false);
    assert_eq!(normalized["allowedDiscKinds"], json!([]));
    assert_eq!(normalized["mode"], "mkv");
    assert_eq!(normalized["cdSplitTracks"], true);
    assert_eq!(normalized["webhookUrl"], "<redacted>");

    let stdin = json_outcome(&run_stdin(
        &["config", "validate", "--file", "-", "--json"],
        &config,
    ));
    assert_eq!(&stdin["normalized"], normalized);
    assert_eq!(stdin["warnings"], value["warnings"]);

    let schema = json_outcome(&run(&["schema", "--json"]));
    let config_command = schema["commands"]
        .as_array()
        .expect("commands")
        .iter()
        .find(|entry| entry["name"] == "config validate")
        .expect("config validate schema");
    assert_eq!(config_command["settings_schema_version"], 2);
    assert_eq!(config_command["supports_stdin"], true);

    let warnings = value["warnings"].as_array().expect("warnings");
    for (field, alternative) in [
        ("dryRun", "--dry-run"),
        ("failureEject", "ejectOnFailure"),
        ("pollIntervalMs", "startDelaySeconds"),
        ("cdOffset", "offsetOverride"),
        ("makemkvPath", "BLUSHIFT_MAKEMKV_EXE"),
        ("cyanripPath", "BLUSHIFT_CYANRIP_PATH"),
        ("flacPath", "BLUSHIFT_FLAC_PATH"),
        ("logFile", "--log-file"),
    ] {
        assert!(normalized.get(field).is_none(), "{field}");
        assert!(
            warnings
                .iter()
                .filter_map(Value::as_str)
                .any(|warning| warning.contains(field) && warning.contains(alternative)),
            "{field}: {warnings:?}"
        );
    }
    let human = run(&["config", "validate", "--file", path_arg]);
    assert_eq!(human.exit_code, cli::EXIT_OK);
    assert!(human.stdout.contains("<redacted>"));
    for output in [&validated, &human] {
        for secret in ["fixture-pass", "private-hook", "fixture-secret"] {
            assert!(!output.stdout.contains(secret));
            assert!(!output.stderr.contains(secret));
        }
    }

    for command in ["daemon", "serve"] {
        let startup_args = [
            command,
            "--config",
            path_arg,
            "--max-cycles",
            "1",
            "--dry-run",
            "--json",
        ];
        let runtime = run(&startup_args);
        assert_eq!(runtime.exit_code, cli::EXIT_OK, "{}", runtime.stderr);
        let runtime = json_outcome(&runtime);
        assert_eq!(runtime["enabled"], normalized["enabled"]);
        assert_eq!(runtime["configWarnings"], value["warnings"]);
    }
    assert_eq!(std::fs::read_to_string(path).expect("read fixture"), config);
    assert!(!output.exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn config_validate_and_headless_startup_reject_the_same_invalid_documents() {
    let root = temp_root("config-validate-invalid-v2");
    let path = root.join("headless-settings.json");
    let path_arg = path.to_str().expect("utf-8 path");
    for (config, code) in [
        (
            r#"{"cdEnabled":true,"cdWholeImage":false,"cdSplitTracks":false}"#,
            "HEADLESS_CONFIG_INVALID",
        ),
        (r#"{"version":99}"#, "HEADLESS_CONFIG_INVALID"),
        (r#"{"schemaVersion":"2"}"#, "HEADLESS_CONFIG_PARSE"),
        (
            r#"{"enabled":true,"dryRun":"true"}"#,
            "HEADLESS_CONFIG_PARSE",
        ),
        (r#"{"enabled":true,"dryRun":null}"#, "HEADLESS_CONFIG_PARSE"),
        (
            r#"{"enabled":true,"dryRun":true,"dryRun":false}"#,
            "HEADLESS_CONFIG_PARSE",
        ),
        (r#"{"allowedDiscKinds":[1]}"#, "HEADLESS_CONFIG_PARSE"),
        (
            r#"{"webhookUrl":["fixture-secret"]}"#,
            "HEADLESS_CONFIG_PARSE",
        ),
        ("[]", "HEADLESS_CONFIG_PARSE"),
    ] {
        std::fs::write(&path, config).expect("write config fixture");
        let file = run(&["config", "validate", "--file", path_arg, "--json"]);
        let stdin = run_stdin(&["config", "validate", "--file", "-", "--json"], config);
        for outcome in [&file, &stdin] {
            assert_eq!(outcome.exit_code, cli::EXIT_USAGE, "{}", outcome.stderr);
            let value = json_outcome(outcome);
            assert_eq!(value["ok"], false);
            assert_eq!(value["valid"], false);
            assert_eq!(value["error"]["code"], code);
            assert!(!outcome.stdout.contains("fixture-secret"));
            assert!(!outcome.stderr.contains("fixture-secret"));
        }
        for command in ["daemon", "serve"] {
            let runtime = run(&[
                command,
                "--config",
                path_arg,
                "--max-cycles",
                "1",
                "--dry-run",
                "--json",
            ]);
            assert_eq!(runtime.exit_code, cli::EXIT_SOURCE, "{}", runtime.stderr);
            assert_eq!(json_outcome(&runtime)["error"]["code"], code);
            assert!(!runtime.stdout.contains("fixture-secret"));
            assert!(!runtime.stderr.contains("fixture-secret"));
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn binary_config_validate_reads_stdin() {
    let root = temp_root("binary-config-stdin");
    let valid = json!({
        "enabled": false,
        "outputDir": root.display().to_string(),
        "mode": "backup"
    });
    let output = run_bin_stdin(
        &["config", "validate", "--file", "-", "--json"],
        &valid.to_string(),
    );
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value =
        serde_json::from_slice(&output.stdout).expect("binary stdout must be one JSON document");
    assert_eq!(value["ok"], true);
    assert_eq!(value["valid"], true);
    assert_eq!(value["normalized"]["mode"], "backup");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn structured_usage_errors_keep_the_agent_first_envelope() {
    let missing = run(&["probe", "--json"]);
    assert_eq!(missing.exit_code, cli::EXIT_USAGE);
    let value = json_outcome(&missing);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["exit_code"], cli::EXIT_USAGE);
    assert!(value["error"]["code"].is_string());
    assert!(value["error"]["hint"].is_string());
    assert!(missing.stderr.contains("--source"), "{}", missing.stderr);

    let unknown = run(&["definitely-not-a-command", "--json"]);
    assert_eq!(unknown.exit_code, cli::EXIT_USAGE);
    let value = json_outcome(&unknown);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["exit_code"], cli::EXIT_USAGE);
}

// ---------------------------------------------------------------------------
// Headless V2 / serve boundaries (read-only; no drives in CI)
// ---------------------------------------------------------------------------

#[test]
fn daemon_once_dry_run_plans_without_writing_or_executing() {
    let root = temp_root("daemon-once-dry-run");
    let output = root.join("out");
    let config = root.join("headless.json");
    let settings = json!({
        "enabled": true,
        "outputDir": output.display().to_string(),
        "mode": "mkv",
        "videoEnabled": true,
        "cdEnabled": false,
        "ejectOnComplete": true
    });
    std::fs::write(&config, settings.to_string()).expect("write config fixture");

    let outcome = run(&[
        "daemon",
        "--config",
        config.to_str().expect("utf-8 path"),
        "--once",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(outcome.exit_code, cli::EXIT_OK, "stderr={}", outcome.stderr);
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], true);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["command"], "daemon");
    assert_eq!(value["mode"], "once");
    assert_eq!(value["dryRun"], true);
    assert_eq!(value["webui"], false);
    assert_eq!(value["executesExternal"], false);
    assert!(
        !output.exists(),
        "`daemon --once --dry-run` must not create outputDir: {}",
        output.display()
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn daemon_missing_explicit_config_is_exit_3_with_config_io() {
    let root = temp_root("daemon-missing-config");
    let missing = root.join("does-not-exist.json");
    let outcome = run(&[
        "daemon",
        "--config",
        missing.to_str().expect("utf-8 path"),
        "--json",
    ]);
    assert_eq!(
        outcome.exit_code,
        cli::EXIT_SOURCE,
        "stderr={}",
        outcome.stderr
    );
    assert!(
        outcome.stderr.contains("[HEADLESS_CONFIG_IO]"),
        "stderr={}",
        outcome.stderr
    );
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "HEADLESS_CONFIG_IO");
    assert_eq!(value["error"]["exit_code"], cli::EXIT_SOURCE);

    // The real binary must return the same exit code and JSON error.
    let binary = run_bin(&[
        "daemon",
        "--config",
        missing.to_str().expect("utf-8 path"),
        "--json",
    ]);
    assert_eq!(binary.status.code(), Some(cli::EXIT_SOURCE));
    let value: Value =
        serde_json::from_slice(&binary.stdout).expect("binary stdout must be one JSON document");
    assert_eq!(value["error"]["code"], "HEADLESS_CONFIG_IO");
    assert!(String::from_utf8_lossy(&binary.stderr).contains("[HEADLESS_CONFIG_IO]"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn serve_rejects_privileged_ports_with_exit_2() {
    let outcome = run(&["serve", "--port", "80", "--json"]);
    assert_eq!(
        outcome.exit_code,
        cli::EXIT_USAGE,
        "stderr={}",
        outcome.stderr
    );
    let value = json_outcome(&outcome);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
    assert_eq!(value["error"]["exit_code"], cli::EXIT_USAGE);
    assert!(outcome.stderr.contains("1024"), "{}", outcome.stderr);

    let binary = run_bin(&["serve", "--port", "80", "--json"]);
    assert_eq!(binary.status.code(), Some(cli::EXIT_USAGE));
    let value: Value =
        serde_json::from_slice(&binary.stdout).expect("binary stdout must be one JSON document");
    assert_eq!(value["error"]["code"], "CLI_INVALID_ARGUMENT");
}

#[test]
fn daemon_help_documents_serve_flags_and_safety_defaults() {
    let help = run(&["daemon", "--help"]);
    assert_eq!(help.exit_code, cli::EXIT_OK);
    for needle in [
        "--once",
        "--config",
        "--dry-run",
        "--port",
        "--bind",
        "--no-webui",
    ] {
        assert!(
            help.stdout.contains(needle),
            "daemon help is missing `{needle}`:\n{}",
            help.stdout
        );
    }
}
