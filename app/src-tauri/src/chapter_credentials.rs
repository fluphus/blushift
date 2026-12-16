//! Desktop-only chapter OCR credentials. Open a store only on an explicit user action.
//! A saved reference identifies a validated destination, never the credential itself.
use blushift_engine::chapter_menu::vision::Provider;
use keyring_core::{Entry, Error, api::CredentialStoreApi};

const SERVICE: &str = "Blushift.ChapterAI";
const UNAVAILABLE: &str = "[OCR_AI_KEY_STORE] System credential store unavailable";
const MISSING: &str = "[OCR_AI_KEY_MISSING] Saved credential not found";
const MISMATCH: &str = "[OCR_AI_KEY_SCOPE] Credential does not match this endpoint";

fn key_error(error: Error) -> String {
    // Platform errors may contain system paths or values. Never send them over IPC.
    match error {
        Error::NoEntry => MISSING,
        Error::TooLong(_, _) => "[OCR_AI_KEY_SIZE] Credential exceeds the system limit",
        _ => UNAVAILABLE,
    }
    .into()
}

#[cfg(windows)]
fn entry(id: &str) -> keyring_core::Result<Entry> {
    // The Windows default is enterprise roaming. Keep this user's key on this computer.
    let options = std::collections::HashMap::from([("persistence", "Local")]);
    windows_native_keyring_store::Store::new()?.build(SERVICE, id, Some(&options))
}

#[cfg(target_os = "linux")]
fn entry(id: &str) -> keyring_core::Result<Entry> {
    // Secret Service (GNOME Keyring, KWallet, etc.). Reconnect on demand, so unlocking
    // or starting a keyring doesn't require restarting the editor.
    zbus_secret_service_keyring_store::Store::new()?.build(SERVICE, id, None)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn entry(_: &str) -> keyring_core::Result<Entry> {
    Err(Error::NoDefaultStore)
}

fn checked_id(provider: &Provider, reference: &str) -> Result<String, String> {
    let id = provider.credential_id()?;
    if id != reference {
        return Err(MISMATCH.into());
    }
    Ok(id)
}

pub(crate) fn save(provider: Provider) -> Result<String, String> {
    let key = provider.key_to_save()?;
    let id = provider.credential_id()?;
    entry(&id)
        .map_err(key_error)?
        .set_secret(key.as_bytes())
        .map_err(key_error)?;
    Ok(id)
}

pub(crate) fn forget(provider: Provider, reference: String) -> Result<(), String> {
    let id = checked_id(&provider, &reference)?;
    match entry(&id).map_err(key_error)?.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(error) => Err(key_error(error)),
    }
}

pub(crate) fn resolve(provider: Provider, reference: Option<String>) -> Result<Provider, String> {
    let Some(reference) = reference else {
        return Ok(provider);
    };
    let id = checked_id(&provider, &reference)?;
    let bytes = entry(&id)
        .map_err(key_error)?
        .get_secret()
        .map_err(key_error)?;
    let key = String::from_utf8(bytes).map_err(|_| MISSING)?;
    provider.with_saved_key(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(url: &str, protocol: &str, key: Option<&str>) -> Provider {
        serde_json::from_value(serde_json::json!({
            "baseUrl": url, "protocol": protocol, "apiKey": key
        }))
        .unwrap()
    }

    #[test]
    fn no_ambient_read_and_no_cross_provider_lookup_or_deletion() {
        let base = "https://example.invalid/proxy/v1";
        let reference = provider(base, "chat", Some("example"))
            .credential_id()
            .unwrap();
        let direct = resolve(provider(base, "chat", Some("once")), None).unwrap();
        assert_eq!(direct.key_to_save().unwrap(), "once");
        assert!(
            resolve(provider(base, "chat", None), None)
                .unwrap()
                .key_to_save()
                .is_err()
        );
        for (url, protocol) in [
            ("https://other.invalid/proxy/v1", "chat"),
            ("https://example.invalid/other/v1", "chat"),
            ("https://example.invalid:4433/proxy/v1", "chat"),
            (base, "responses"),
            (base, "anthropic"),
        ] {
            let altered = || provider(url, protocol, None);
            assert_eq!(
                resolve(altered(), Some(reference.clone())).err().as_deref(),
                Some(MISMATCH)
            );
            assert_eq!(
                forget(altered(), reference.clone()).err().as_deref(),
                Some(MISMATCH)
            );
        }
        assert!(save(provider(base, "chat", None)).is_err());
        assert!(save(provider(base, "chat", Some(""))).is_err());
        assert!(save(provider("http://example.invalid", "chat", Some("bad"))).is_err());
        assert!(!key_error(Error::Invalid("hidden".into(), "secret".into())).contains("secret"));
    }

    #[test]
    #[ignore = "requires a disposable OS credential store"]
    fn isolated_system_vault_round_trip() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = format!("https://vault-{unique}.invalid/v1");
        let target = || provider(&base, "chat", None);
        let id = target().credential_id().unwrap();
        assert!(matches!(
            entry(&id).unwrap().get_secret(),
            Err(Error::NoEntry)
        ));
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Ok(slot) = entry(&self.0) {
                    let _ = slot.delete_credential();
                }
            }
        }
        let _cleanup = Cleanup(id.clone());
        for value in [
            "first-synthetic-credential",
            "replacement-synthetic-credential",
        ] {
            assert_eq!(save(provider(&base, "chat", Some(value))).unwrap(), id);
            let restored = resolve(target(), Some(id.clone())).unwrap();
            assert_eq!(restored.key_to_save().unwrap(), value);
        }
        forget(target(), id.clone()).unwrap();
        forget(target(), id.clone()).unwrap();
        assert_eq!(resolve(target(), Some(id)).err().as_deref(), Some(MISSING));
    }
}
