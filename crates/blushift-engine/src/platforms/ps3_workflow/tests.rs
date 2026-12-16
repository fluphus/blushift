use super::super::{test_fixtures::build_synthetic_ps3_udf_iso, test_support::TempDir};
use super::*;

fn execute(value: Value, preview: bool) -> Result<Value, String> {
    run(
        serde_json::from_value(value).unwrap(),
        preview,
        &Arc::new(CancelToken::new()),
        &mut |_, _, _| {},
    )
}

#[test]
fn rejects_removed_actions_and_options_during_deserialization() {
    let valid = json!({"action":"export","sourcePath":"game","outputDir":"out"});
    assert!(serde_json::from_value::<Request>(valid.clone()).is_ok());
    let mut legacy = valid.clone();
    legacy["action"] = json!("recompile");
    assert!(serde_json::from_value::<Request>(legacy).is_err());
    for field in [
        "allowDownloads",
        "usePkgLens",
        "pkgLensPath",
        "approvedPkgLensSha256",
        "allowExternalBuild",
        "catalogPath",
        "portsRoot",
        "ps3recompRoot",
        "elfPath",
        "allowDiscBoot",
        "updateDir",
        "toolchainDir",
        "psarcPath",
        "inputs",
        "portId",
        "routeId",
        "approvedRecipeSha256",
        "approvedCommits",
    ] {
        let mut legacy = valid.clone();
        legacy[field] = Value::Null;
        let Err(error) = serde_json::from_value::<Request>(legacy) else {
            panic!("accepted {field}");
        };
        assert!(error.to_string().contains("unknown field"), "{error}");
    }
}

#[test]
fn inputs_reject_network_and_device_syntax_before_any_lookup() {
    for text in [
        "",
        "//host/share",
        r"\\host\share",
        r"\/host/share",
        r"\\.\G:",
        "bad\nfile",
    ] {
        assert!(!super::super::local_path_syntax(Path::new(text)));
        assert!(
            probe(None, Some(Path::new(text)))
                .unwrap_err()
                .starts_with("[PS3_REQUEST_INVALID]")
        );
        let request = json!({"action":"export", "sourcePath":text, "outputDir":"relative"});
        assert!(execute(request, true).unwrap_err().contains("sourcePath"));
    }
    for text in ["game.iso", "./game files", "../PS3_GAME"] {
        assert!(super::super::local_path_syntax(Path::new(text)));
    }
    #[cfg(windows)]
    for text in [
        r"C:relative",
        "NUL.iso",
        r"C:\profile.json:ads",
        r"C:\COM1\file",
    ] {
        assert!(!super::super::local_path_syntax(Path::new(text)));
    }
}

#[test]
fn source_and_decryption_options_are_checked_before_access() {
    let temp = TempDir::new("ps3-source-options");
    let output = temp.path().join("out");
    let base = json!({"action":"export", "sourcePath":temp.path().join("missing.iso"), "outputDir":output});
    for fields in [
        json!({"action":"raw"}),
        json!({"drive":"G"}),
        json!({"waitForDiscSeconds":10}),
        json!({"action":"decrypt","decryptBeforeExport":true}),
        json!({"action":"decrypt","sourcePath":temp.path()}),
        json!({"sourcePath":temp.path(),"decryptBeforeExport":true}),
        json!({"allowDecrypt":true}),
        json!({"dkeyDir":"relative"}),
        json!({"dkeyPath":"relative"}),
        json!({"dkeyPath":temp.path().join("file.dkey"), "dkeyDir":temp.path()}),
        json!({"sourcePath":temp.path(), "useRedump":true}),
        json!({"sourcePath":temp.path()}),
    ] {
        let mut request = base.clone();
        request
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let error = execute(request, true).unwrap_err();
        assert!(
            error.starts_with("[PS3_REQUEST_INVALID]"),
            "{fields}: {error}"
        );
    }
    assert!(!output.exists());
}

#[test]
fn verifies_normalized_identity_and_rejects_conflicting_or_missing_ids() {
    let mut identity = Identity::default();
    identity.verify(Some("bces01584")).unwrap();
    assert_eq!(identity.title.as_deref(), Some("BCES-01584"));
    identity.verify(Some("BCES-01584")).unwrap();
    for title in [None, Some("BCES-01585")] {
        assert!(
            identity
                .verify(title)
                .unwrap_err()
                .starts_with("[PS3_TITLE_MISMATCH]")
        );
    }
    assert!(
        identity
            .verify(Some("BCES--01584"))
            .unwrap_err()
            .starts_with("[PS3_TITLE_ID_INVALID]")
    );
}

#[test]
fn local_lookup_decrypt_export_checks_all_bytes_and_keeps_material_private() {
    let temp = TempDir::new("ps3-complete");
    let fixture = build_synthetic_ps3_udf_iso();
    let source = temp.path().join("input.iso");
    let keys = temp.path().join("private-key-directory");
    let output = temp.path().join("new-output");
    fs::write(&source, &fixture.image).unwrap();
    fs::create_dir(&keys).unwrap();
    fs::write(keys.join("BCES-01584.key"), [1; 16]).unwrap();
    let mut request = json!({"action":"export", "outputDir":output, "sourcePath":source, "expectedTitleId":"BCES01584", "dkeyDir":keys});
    let report = execute(request.clone(), true).unwrap();
    assert_eq!(
        report["stages"],
        json!(["probe", "keyLookup", "decrypt", "export"])
    );
    assert!(!output.exists());
    assert!(
        execute(request.clone(), false)
            .unwrap_err()
            .starts_with("[PS3_LEGAL_CONFIRM_REQUIRED]")
    );
    request["confirmOwnedDisc"] = json!(true);
    assert!(
        execute(request.clone(), false)
            .unwrap_err()
            .starts_with("[PS3_DECRYPT_DISABLED]")
    );
    request["allowDecrypt"] = json!(true);
    assert!(
        execute(request.clone(), false)
            .unwrap_err()
            .starts_with("[PS3_KEY_NOT_FOUND]")
    );
    assert!(!output.exists());
    fs::write(keys.join("secret-material.dkey"), fixture.key).unwrap();
    let result = execute(request.clone(), false).unwrap();
    assert_eq!(result["keySource"], "local");
    assert_eq!(result["titleId"], "BCES-01584");
    assert_eq!(result["appVersion"], "01.01");
    for text in [
        "private-key-directory",
        "secret-material",
        "ZZZZZZZZZZZZZZZZ",
        "5a5a5a5a5a5a5a5a",
    ] {
        assert!(
            !result
                .to_string()
                .to_lowercase()
                .contains(&text.to_lowercase())
        );
    }
    let game = output.join("game/PS3_GAME");
    assert_eq!(
        fs::read(output.join("decrypted.iso")).unwrap(),
        fixture.plain
    );
    assert_eq!(fs::read(game.join("PARAM.SFO")).unwrap(), fixture.param_sfo);
    assert_eq!(fs::read(game.join("ICON0.PNG")).unwrap(), fixture.icon0);
    assert_eq!(
        fs::read(game.join("USRDIR/EBOOT.BIN")).unwrap(),
        fixture.eboot
    );
    assert!(
        execute(request, false)
            .unwrap_err()
            .starts_with("[PS3_REQUEST_INVALID]")
    );
    assert_eq!(fs::read(source).unwrap(), fixture.image);
}

#[test]
fn installed_directory_checks_id_and_does_not_copy_parent_files() {
    let temp = TempDir::new("ps3-installed");
    let fixture = build_synthetic_ps3_udf_iso();
    let source = temp.path().join("BCES01584");
    let output = temp.path().join("output");
    fs::create_dir_all(source.join("USRDIR")).unwrap();
    fs::write(source.join("PARAM.SFO"), &fixture.param_sfo).unwrap();
    fs::write(source.join("USRDIR/EBOOT.BIN"), &fixture.eboot).unwrap();
    fs::write(temp.path().join("PS3_DISC.SFB"), "unrelated").unwrap();
    let mut request = json!({"action":"export", "outputDir":output, "sourcePath":source, "confirmOwnedDisc":true});
    execute(request.clone(), false).unwrap();
    assert!(!output.join("game/PS3_DISC.SFB").exists());
    let wrong = temp.path().join("BCES01585");
    fs::rename(source, &wrong).unwrap();
    let failed = temp.path().join("failed");
    request["outputDir"] = json!(failed);
    request["sourcePath"] = json!(wrong);
    assert!(execute(request, false).unwrap_err().contains("TITLE_ID"));
    assert!(!failed.exists());
}

#[test]
fn drive_preview_plans_only_backup_stages_without_authorizing_key_lookup() {
    let temp = TempDir::new("ps3-lookup-plan");
    let output = temp.path().join("new-output");
    let drive = if cfg!(target_os = "linux") {
        "/dev/sr0"
    } else {
        "G"
    };
    let mut request = json!({"action":"raw", "outputDir":output, "drive":drive, "expectedTitleId":"bces01743", "waitForDiscSeconds":60});
    let raw = execute(request.clone(), true).unwrap();
    assert_eq!(
        raw,
        json!({
            "action":"raw", "outputDir":output, "dryRun":true, "titleId":"BCES-01743",
            "appVersion":null, "useRedump":false, "stages":["wait", "probe", "raw"]
        })
    );
    request["action"] = json!("decrypt");
    let offline = execute(request.clone(), true).unwrap();
    assert_eq!(offline["useRedump"], false);
    assert_eq!(
        offline["stages"],
        json!(["wait", "probe", "raw", "keyLookup", "decrypt"])
    );
    assert!(offline.get("keySource").is_none());
    request["useRedump"] = json!(true);
    let result = execute(request.clone(), true).unwrap();
    assert_eq!(
        result["stages"],
        json!(["wait", "probe", "raw", "keyLookup", "decrypt"])
    );
    assert_eq!(result["useRedump"], true);
    assert!(result.get("keySource").is_none());
    assert!(
        execute(request.clone(), false)
            .unwrap_err()
            .starts_with("[PS3_LEGAL_CONFIRM_REQUIRED]")
    );
    request["action"] = json!("raw");
    assert!(
        execute(request.clone(), true)
            .unwrap_err()
            .starts_with("[PS3_REQUEST_INVALID]")
    );
    request["action"] = json!("decrypt");
    request["dkeyPath"] = json!(temp.path().join("missing.dkey"));
    assert!(
        execute(request, true)
            .unwrap_err()
            .starts_with("[PS3_REQUEST_INVALID]")
    );
    assert!(!output.exists());
}

#[test]
fn wait_retries_empty_slot_and_stops_on_cancel_or_wrong_media() {
    let cancel = AtomicBool::new(false);
    let mut attempts = 0;
    let result = wait_for_disc(Some(5), &cancel, &mut |_, _, _| {}, || {
        attempts += 1;
        if attempts == 1 {
            return Err("[PS3_NO_MEDIA] empty".into());
        }
        Ok(ps3_raw::RawProbe {
            title_id: Some("BCES-01584".into()),
            size_bytes: 4096,
        })
    })
    .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(result.title_id.as_deref(), Some("BCES-01584"));
    let wrong = wait_for_disc(
        Some(5),
        &cancel,
        &mut |_, _, _| panic!("unexpected retry"),
        || Err("[PS3_PROBE_NOT_PS3] wrong disc".into()),
    );
    assert!(wrong.unwrap_err().starts_with("[PS3_PROBE_NOT_PS3]"));
    let stopped = wait_for_disc(
        Some(5),
        &cancel,
        &mut |_, _, _| cancel.store(true, Ordering::Release),
        || Err("[PS3_DRIVE_NOT_READY] empty".into()),
    );
    assert!(stopped.unwrap_err().starts_with("[PS3_WORKFLOW_CANCELLED]"));
}

#[test]
fn cancellation_cleans_partial_export_and_keeps_verified_iso() {
    let temp = TempDir::new("ps3-export-cancel");
    let fixture = build_synthetic_ps3_udf_iso();
    let source = temp.path().join("input.iso");
    let key = temp.path().join("file.dkey");
    let output = temp.path().join("new-output");
    fs::write(&source, &fixture.image).unwrap();
    fs::write(&key, fixture.key).unwrap();
    let request = serde_json::from_value(json!({"action":"export", "outputDir":output, "sourcePath":source, "dkeyPath":key, "allowDecrypt":true, "confirmOwnedDisc":true})).unwrap();
    let cancel = Arc::new(CancelToken::new());
    let result = run(request, false, &cancel, &mut |phase, _, _| {
        if phase == "export" {
            cancel.cancel();
        }
    });
    assert!(result.unwrap_err().starts_with("[PS3_EXPORT_CANCELLED]"));
    assert_eq!(
        fs::read(output.join("decrypted.iso")).unwrap(),
        fixture.plain
    );
    assert!(!output.join("game").exists());
}
