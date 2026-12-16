//! Browser-only chapter recognition. The browser keeps a random per-credential
//! reference. The server stores just an authenticated ciphertext, never a desktop
//! key or a plaintext model secret. Neither half alone can recover the credential.

use super::ipc::DispatchError;
use crate::chapter_menu::{
    chapter_preview,
    vision::{self, Provider},
};
use crate::deps::{downloader::sha256_bytes, env::ProbeEnv};
use ring::{
    aead, hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

const STORE: &str = "[OCR_AI_WEB_STORE] WebUI credential storage unavailable";
const MISSING: &str = "[OCR_AI_KEY_MISSING] Saved credential not found";
const INVALID: &str = "[OCR_AI_CONFIG] Invalid model request";
const BLOCKED: &str = "[OCR_AI_WEB_PROVIDER] Provider not enabled by the server";
const MAX_FILE: u64 = 12 + 4096 + 16;
const MAX_KEYS: usize = 256;
static WRITES: Mutex<()> = Mutex::new(());

// A paired client must not turn the server into an arbitrary HTTP proxy.
// Compare the actual normalized API root (including port and path), never a prefix.
fn enabled(provider: &Provider, extra: &str) -> bool {
    let Ok(scope) = provider.credential_id() else {
        return false;
    };
    [
        "https://api.openai.com/v1",
        "https://api.anthropic.com/v1",
        "https://api.deepseek.com/v1",
        "https://api.deepseek.com/anthropic/v1",
    ]
    .into_iter()
    .chain(extra.split(',').map(str::trim).filter(|s| !s.is_empty()))
    .any(|root| {
        Provider {
            protocol: provider.protocol,
            base_url: root.into(),
            api_key: None,
        }
        .credential_id()
        .is_ok_and(|value| value == scope)
    })
}

fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    SystemRandom::new().fill(&mut bytes).map_err(|_| STORE)?;
    Ok(bytes)
}

struct Vault<'a> {
    dir: PathBuf,
    token: &'a str,
}

struct Slot {
    path: PathBuf,
    key: aead::LessSafeKey,
    scope: String,
}

impl Vault<'_> {
    // The file name discloses neither the browser reference nor the destination.
    // Rotating the WebUI token revokes existing key material.
    fn slot(&self, provider: &Provider, reference: &str) -> Result<Slot, String> {
        if reference.len() != 64
            || !reference
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err(INVALID.into());
        }
        let scope = provider.credential_id()?;
        let name = sha256_bytes(format!("{scope}:{reference}").as_bytes());
        let auth = hmac::Key::new(hmac::HMAC_SHA256, self.token.as_bytes());
        let material = hmac::sign(
            &auth,
            format!("blushift:webui:chapter-ai:v1:{reference}").as_bytes(),
        );
        let key =
            aead::UnboundKey::new(&aead::AES_256_GCM, material.as_ref()).map_err(|_| STORE)?;
        Ok(Slot {
            path: self.dir.join(format!("{name}.bin")),
            key: aead::LessSafeKey::new(key),
            scope,
        })
    }

    fn save(&self, provider: &Provider, old: Option<String>) -> Result<String, String> {
        let value = provider.key_to_save()?;
        let _guard = WRITES.lock().map_err(|_| STORE)?;
        let replace = old.is_some();
        let reference = match old {
            Some(id) => id,
            None => sha256_bytes(&random::<32>()?),
        };
        let slot = self.slot(provider, &reference)?;
        if !replace {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .recursive(true)
                .create(&self.dir)
                .map_err(|_| STORE)?;
        }
        check_dir(&self.dir)?;
        if replace {
            // A caller-supplied reference is never valid for creating a new file.
            slot.open()?;
        } else if slot.path.try_exists().map_err(|_| STORE)?
            || fs::read_dir(&self.dir)
                .map_err(|_| STORE)?
                .take(MAX_KEYS)
                .count()
                >= MAX_KEYS
        {
            return Err(STORE.into());
        }
        let nonce = random::<12>()?;
        let mut ciphertext = value.as_bytes().to_vec();
        slot.key
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(slot.scope.as_bytes()),
                &mut ciphertext,
            )
            .map_err(|_| STORE)?;
        let temp = self.dir.join(format!(".{}.tmp", sha256_bytes(&nonce)));
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&temp).map_err(|_| STORE)?;
        let write = file
            .write_all(&nonce)
            .and_then(|_| file.write_all(&ciphertext))
            .and_then(|_| file.sync_all());
        drop(file);
        if write.and_then(|_| fs::rename(&temp, slot.path)).is_err() {
            let _ = fs::remove_file(temp);
            return Err(STORE.into());
        }
        Ok(reference)
    }

    fn forget(&self, provider: &Provider, reference: &str) -> Result<(), String> {
        let _guard = WRITES.lock().map_err(|_| STORE)?;
        let slot = self.slot(provider, reference)?;
        if !self.dir.try_exists().map_err(|_| STORE)? {
            return Ok(());
        }
        check_dir(&self.dir)?;
        if !slot.path.try_exists().map_err(|_| STORE)? {
            return Ok(());
        }
        checked_metadata(&slot.path, false)?;
        fs::remove_file(slot.path).map_err(|_| STORE.into())
    }

    fn resolve(&self, provider: Provider, reference: Option<String>) -> Result<Provider, String> {
        let Some(id) = reference else {
            return Ok(provider);
        };
        if provider.api_key.is_some() {
            return Err(INVALID.into());
        }
        let slot = self.slot(&provider, &id)?;
        check_dir(&self.dir)?;
        provider.with_saved_key(slot.open()?)
    }
}

fn checked_metadata(path: &Path, directory: bool) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MISSING
        } else {
            STORE
        }
    })?;
    if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        return Err(STORE.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(STORE.into());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(STORE.into());
        }
    }
    Ok(())
}

fn check_dir(path: &Path) -> Result<(), String> {
    checked_metadata(path, true)
}

impl Slot {
    fn open(&self) -> Result<String, String> {
        checked_metadata(&self.path, false)?;
        let mut buf = Vec::new();
        fs::File::open(&self.path)
            .and_then(|f| f.take(MAX_FILE + 1).read_to_end(&mut buf))
            .map_err(|_| STORE)?;
        if !(29..=MAX_FILE).contains(&(buf.len() as u64)) {
            return Err(MISSING.into());
        }
        let (nonce, data) = buf.split_at_mut(12);
        let nonce = aead::Nonce::try_assume_unique_for_key(nonce).map_err(|_| MISSING)?;
        let plaintext = self
            .key
            .open_in_place(nonce, aead::Aad::from(self.scope.as_bytes()), data)
            .map_err(|_| MISSING)?;
        String::from_utf8(plaintext.to_owned()).map_err(|_| MISSING.into())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Credentials {
    provider: Provider,
    key_ref: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReadPage {
    provider: Provider,
    key_ref: Option<String>,
    model: String,
    count: usize,
    image_path: String,
    preview_sha256: String,
}

// Never forward a serde error: a rejected string may itself contain a credential.
fn parse<T: DeserializeOwned>(args: &Value) -> Result<T, String> {
    serde_json::from_value(args.clone()).map_err(|_| INVALID.into())
}

fn run(vault: &Vault<'_>, extra: &str, command: &str, args: &Value) -> Result<Value, String> {
    if command == "chapter_ai_ocr" {
        let page: ReadPage = parse(args)?;
        if !enabled(&page.provider, extra) {
            return Err(BLOCKED.into());
        }
        let provider = vault.resolve(page.provider, page.key_ref)?;
        // This also keeps the 1 MiB IPC request limit intact for large menu images.
        // Verify the exact preview against the bytes already displayed in the browser.
        let preview = chapter_preview(page.image_path)?;
        if sha256_bytes(preview.as_bytes()) != page.preview_sha256 {
            return Err("[OCR_AI_PREVIEW_CHANGED] Reload the menu preview".into());
        }
        return serde_json::to_value(vision::recognize(
            provider, page.model, preview, page.count,
        )?)
        .map_err(|_| INVALID.into());
    }
    let Credentials { provider, key_ref } = parse(args)?;
    if command == "chapter_ai_forget_key" {
        if provider.api_key.is_some() {
            return Err(INVALID.into());
        }
        vault.forget(&provider, &key_ref.ok_or(INVALID)?)?;
        return Ok(Value::Null);
    }
    if !enabled(&provider, extra) {
        return Err(BLOCKED.into());
    }
    match command {
        "chapter_ai_save_key" => vault.save(&provider, key_ref).map(Value::String),
        "chapter_ai_models" => {
            let provider = vault.resolve(provider, key_ref)?;
            serde_json::to_value(vision::list_models(provider)?).map_err(|_| INVALID.into())
        }
        _ => Err(INVALID.into()),
    }
}

pub(super) fn dispatch(command: &str, args: &Value, token: &str) -> Result<Value, DispatchError> {
    let dir = super::settings_path(&ProbeEnv::from_process()).with_file_name("webui-model-keys");
    let extra = std::env::var("BLUSHIFT_WEBUI_AI_BASE_URLS").unwrap_or_default();
    run(&Vault { dir, token }, &extra, command, args).map_err(DispatchError::Rejected)
}

#[cfg(test)]
mod tests;
