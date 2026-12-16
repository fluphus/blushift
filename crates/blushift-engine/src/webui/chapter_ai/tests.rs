use super::*;
use crate::deps::test_support::TempDir;
use serde_json::json;

fn provider(root: &str, key: Option<&str>) -> Provider {
    parse(&json!({"baseUrl": root, "protocol": "chat", "apiKey": key})).unwrap()
}

const ROOT: &str = "https://api.deepseek.com";
const SECRET: &str = "synthetic-credential-for-isolated-unit-test";

#[test]
fn webui_catalog_accepts_only_builtins_or_exact_configured_roots() {
    for url in [
        ROOT,
        "https://api.openai.com/v1/",
        "https://api.anthropic.com/v1",
        "https://api.deepseek.com/anthropic/v1",
    ] {
        assert!(enabled(&provider(url, None), ""));
    }
    let allowed = "http://127.0.0.1:9191/v1, https://gateway.invalid/models/v1";
    for url in [
        "http://127.0.0.1:9191",
        "https://gateway.invalid/models/v1/",
    ] {
        assert!(!enabled(&provider(url, None), ""));
        assert!(enabled(&provider(url, None), allowed));
    }
    for url in [
        "https://api.deepseek.com.invalid",
        "http://api.openai.com",
        "https://api.openai.com:9999",
        "http://127.0.0.1:9192",
        "https://gateway.invalid/models/v2",
        "https://api.openai.com/v1/other",
        "file:///test",
        "https://gateway.invalid/models/v1?secret=x",
        "http://169.254.169.254",
    ] {
        assert!(!enabled(&provider(url, None), allowed));
    }
}

#[test]
fn keys_require_the_browser_reference_server_session_and_exact_destination() {
    let temp = TempDir::new("webui-vision-credentials");
    let vault = Vault {
        dir: temp.path().join("private"),
        token: "test-session",
    };
    let saved = provider(ROOT, Some(SECRET));
    let id = vault.save(&saved, None).unwrap();
    let path = vault.slot(&saved, &id).unwrap().path;
    let content = fs::read(&path).unwrap();
    assert!(
        !content
            .windows(SECRET.len())
            .any(|part| part == SECRET.as_bytes())
    );
    assert!(!path.to_string_lossy().contains(&id));
    let second = vault.save(&saved, None).unwrap();
    assert_ne!(id, second);
    let other = Vault {
        dir: vault.dir.clone(),
        token: "changed-session",
    };
    assert!(
        other
            .resolve(provider(ROOT, None), Some(id.clone()))
            .is_err()
    );
    for root in [
        "https://api.openai.com",
        "https://api.deepseek.com:8443",
        "https://api.deepseek.com/other",
    ] {
        assert!(
            vault
                .resolve(provider(root, None), Some(id.clone()))
                .is_err()
        );
    }
    let mut other_protocol = provider(ROOT, None);
    other_protocol.protocol = vision::Protocol::Responses;
    assert!(vault.resolve(other_protocol, Some(id.clone())).is_err());
    assert!(
        vault
            .resolve(provider(ROOT, Some("override")), Some(id.clone()))
            .is_err()
    );
    assert!(vault.save(&saved, Some("b".repeat(64))).is_err());
    assert!(vault.forget(&saved, "../other").is_err());
    assert_eq!(
        vault
            .resolve(provider(ROOT, None), Some(id.clone()))
            .unwrap()
            .key_to_save()
            .unwrap(),
        SECRET
    );
    let replacement = provider(ROOT, Some("replacement-test-value"));
    assert_eq!(vault.save(&replacement, Some(id.clone())).unwrap(), id);
    assert_eq!(
        vault
            .resolve(provider(ROOT, None), Some(id.clone()))
            .unwrap()
            .key_to_save()
            .unwrap(),
        "replacement-test-value"
    );
    assert_eq!(
        vault
            .resolve(provider(ROOT, None), Some(second.clone()))
            .unwrap()
            .key_to_save()
            .unwrap(),
        SECRET
    );
    let mut corrupted = fs::read(&path).unwrap();
    corrupted[15] ^= 1;
    fs::write(&path, corrupted).unwrap();
    assert!(
        vault
            .resolve(provider(ROOT, None), Some(id.clone()))
            .is_err()
    );
    vault.forget(&saved, &id).unwrap();
    vault.forget(&saved, &id).unwrap();
    assert!(!path.exists());
    vault.forget(&saved, &second).unwrap();
    assert_eq!(fs::read_dir(&vault.dir).unwrap().count(), 0);
}

#[test]
fn rejects_inline_pages_and_malformed_credentials_without_echo_or_io() {
    let temp = TempDir::new("webui-vision-rejected");
    let vault = Vault {
        dir: temp.path().join("unused"),
        token: "test-session",
    };
    for (cmd, payload) in [
        (
            "chapter_ai_save_key",
            json!({"provider":{"baseUrl": ROOT, "protocol": SECRET, "apiKey": SECRET}}),
        ),
        (
            "chapter_ai_models",
            json!({"provider":{"baseUrl":"http://127.0.0.1:9191", "protocol":"chat", "apiKey": SECRET}}),
        ),
        (
            "chapter_ai_ocr",
            json!({"provider":{"baseUrl":ROOT, "protocol":"chat", "apiKey": SECRET},
            "model":"example", "count":2, "preview":"data:image/png;base64,invalid"}),
        ),
    ] {
        let error = run(&vault, "", cmd, &payload).unwrap_err();
        assert!(!error.contains(SECRET));
        assert!(!vault.dir.exists());
    }
}

#[cfg(unix)]
#[test]
fn stored_keys_reject_links_and_public_permissions() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let temp = TempDir::new("webui-vision-links");
    let vault = Vault {
        dir: temp.path().join("private"),
        token: "test-session",
    };
    let source = provider(ROOT, Some(SECRET));
    let reference = vault.save(&source, None).unwrap();
    let slot = vault.slot(&source, &reference).unwrap();
    assert_eq!(
        fs::metadata(&vault.dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&slot.path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(&slot.path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(slot.open().is_err());
    let outside = temp.path().join("outside");
    fs::rename(&slot.path, &outside).unwrap();
    symlink(&outside, &slot.path).unwrap();
    assert!(
        vault
            .resolve(provider(ROOT, None), Some(reference.clone()))
            .is_err()
    );
    assert!(vault.forget(&source, &reference).is_err());
    assert!(outside.exists());
    let linked = Vault {
        dir: temp.path().join("link"),
        token: "test",
    };
    symlink(&vault.dir, &linked.dir).unwrap();
    assert!(linked.save(&source, None).is_err());
}
