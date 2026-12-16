use super::archive;
use super::downloader::{self, DownloadError};
use super::env::ProbeEnv;
use super::manifest::{self, ComponentSpec};
use std::path::{Path, PathBuf};

pub(crate) fn spec(id: &str) -> Result<ComponentSpec, String> {
    manifest::ps_spec(id).ok_or_else(|| {
        format!("[PS_TOOL_MISSING] 托管 {id} 仅支持 Windows x64 和 Linux x64；其他平台请指定本机工具路径")
    })
}

pub(crate) fn verify(dir: &Path, spec: &ComponentSpec) -> Result<String, DownloadError> {
    let name = manifest::ps_binary(&spec.id).ok_or_else(|| DownloadError::Io {
        path: dir.to_owned(),
        message: "未知的 PlayStation 组件".into(),
    })?;
    let path = dir.join(name);
    let invalid = || DownloadError::Io {
        path: path.clone(),
        message: format!("{name} 缺失、不是可执行的普通文件或缺少有效摘要"),
    };
    let pin = spec.pinned_binaries.get(name).ok_or_else(invalid)?;
    let metadata = path.symlink_metadata().map_err(|_| invalid())?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > 1 << 30 {
        return Err(invalid());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(invalid());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(invalid());
        }
    }
    Ok(downloader::verify_file(&path, None, Some(pin))?.sha256)
}

pub(crate) fn resolve(env: &ProbeEnv, spec: &ComponentSpec) -> Option<(PathBuf, String)> {
    let name = manifest::ps_binary(&spec.id)?;
    env.deps_root()
        .into_iter()
        .chain([env.portable_deps_root()])
        .filter(|root| root.is_absolute())
        .find_map(|root| {
            let dir = spec.target_dir(&root);
            if !archive::missing_required_files(&dir, &spec.required_files).is_empty() {
                return None;
            }
            verify(&dir, spec).ok().map(|hash| (dir.join(name), hash))
        })
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Tool {
    pub name: &'static str,
    pub path: PathBuf,
    pub sha256: Option<String>,
    pub managed: bool,
    pub ready: bool,
}

impl Tool {
    pub(crate) fn custom(name: &'static str, path: &Path, sha256: String) -> Self {
        Self {
            name,
            path: path.to_owned(),
            sha256: Some(sha256),
            managed: false,
            ready: true,
        }
    }

    pub(crate) fn managed(env: &ProbeEnv, name: &'static str) -> Result<Self, String> {
        let spec = spec(name)?;
        if let Some((path, digest)) = resolve(env, &spec) {
            return Ok(Self {
                managed: true,
                ..Self::custom(name, &path, digest)
            });
        }
        let binary = manifest::ps_binary(name).unwrap();
        let root = env.deps_root().filter(|path| path.is_absolute()).ok_or(
            "[ENV_UNAVAILABLE] 无法确定本机依赖目录，请检查 LOCALAPPDATA 或 XDG_DATA_HOME",
        )?;
        Ok(Self {
            name,
            path: spec.target_dir(&root).join(binary),
            sha256: spec.pinned_binaries.get(binary).cloned(),
            managed: true,
            ready: false,
        })
    }

    pub(crate) fn approve(&self, binary: Option<&str>) -> Result<(), String> {
        if self
            .sha256
            .as_deref()
            .zip(binary)
            .is_some_and(|(expected, value)| expected.eq_ignore_ascii_case(value))
        {
            Ok(())
        } else {
            Err(format!(
                "[PS_CONFIRM_REQUIRED] 请重新预演并批准 {} 的可执行文件摘要",
                self.name
            ))
        }
    }

    pub(crate) fn prepare(
        &mut self,
        allow_downloads: bool,
        cancel: &std::sync::Arc<super::CancelToken>,
        progress: &mut dyn FnMut(&str, u64, u64),
    ) -> Result<(), String> {
        use super::installer::{ComponentSource, InstallEvent, Installer};
        if self.ready {
            return Ok(());
        }
        if !allow_downloads || !self.managed {
            return Err(format!(
                "[PS_TOOL_MISSING] {} 尚未就绪，请先离线安装或确认 allowDownloads=true",
                self.name
            ));
        }
        let spec = spec(self.name)?;
        let root = ProbeEnv::from_process()
            .deps_root()
            .filter(|path| path.is_absolute())
            .ok_or("[ENV_UNAVAILABLE] 无法确定依赖目录")?;
        let target = spec.target_dir(&root);
        if self.path.parent() != Some(target.as_path()) {
            return Err(format!("[PS_CONFIRM_REQUIRED] 依赖目录已更改，请重新预演"));
        }
        progress("dependencies", 0, 0);
        let fetcher = downloader::UreqFetcher::new();
        let installed = Installer::new(&fetcher, root)
            .with_cancel(cancel.clone())
            .install(&spec, ComponentSource::Online, &mut |event| {
                if let InstallEvent::Downloading {
                    downloaded, total, ..
                } = event
                {
                    progress("dependencies", downloaded, total.unwrap_or(0));
                }
            })
            .map_err(|error| format!("[PS_TOOL_MISSING] 安装 {} 失败：{error}", self.name))?;
        let digest = verify(&installed.target, &spec)
            .map_err(|error| format!("[PS_TOOL_MISSING] {}：{error}", self.name))?;
        let expected = self.sha256.as_ref();
        if expected != Some(&digest) {
            return Err(format!(
                "[PS_CONFIRM_REQUIRED] {} 在准备期间发生变化，请重新预演",
                self.name
            ));
        }
        self.sha256 = Some(digest);
        self.ready = true;
        progress("dependencies", 1, 1);
        Ok(())
    }
}

#[cfg(all(test, target_arch = "x86_64", any(windows, target_os = "linux")))]
mod tests {
    use super::*;
    use crate::deps::downloader::{MockFetcher, sha256_bytes};
    use crate::deps::installer::{ComponentSource, InstallError, Installer};
    use crate::deps::manifest::REDUMPER_EXE;
    use crate::deps::test_support::TempDir;
    use std::fs;

    #[test]
    fn pinned_install_skips_extras_repairs_damage_and_rejects_overrides() {
        let root = TempDir::new("redumper-install");
        let env = ProbeEnv::for_test(root.path());
        let mut spec = spec(manifest::REDUMPER_ID).unwrap();
        let cli = b"CLI fixture";
        let name = spec
            .files
            .iter()
            .find_map(|entry| {
                entry
                    .split_once("=>")
                    .filter(|(_, target)| *target == REDUMPER_EXE)
                    .map(|(source, _)| source)
            })
            .unwrap();
        let data =
            archive::zip_bytes(&[(name, cli), ("unlisted", b"gui"), ("LICENSE", b"license")]);
        spec.sha256 = Some(sha256_bytes(&data));
        spec.size = Some(data.len() as u64);
        let path = root.write("offline", &data);
        let fetcher = MockFetcher::new();
        let installer = Installer::new(&fetcher, env.deps_root().unwrap());
        let install = |spec: &ComponentSpec| {
            installer.install(spec, ComponentSource::Offline(&path), &mut |_| {})
        };
        assert!(matches!(install(&spec), Err(InstallError::Verify(_))));
        assert!(resolve(&env, &spec).is_none());
        let hash = sha256_bytes(cli);
        spec.pinned_binaries
            .insert(REDUMPER_EXE.into(), hash.clone());
        let target = install(&spec).unwrap().target;
        assert!(!target.join("unlisted").exists());
        let binary = target.join(REDUMPER_EXE);
        assert_eq!(resolve(&env, &spec), Some((binary.clone(), hash.clone())));
        assert!(install(&spec).unwrap().already_installed);
        fs::write(&binary, b"bad").unwrap();
        assert!(resolve(&env, &spec).is_none());
        assert!(!install(&spec).unwrap().already_installed);
        let source = ComponentSource::OfflineOverride {
            path: &path,
            override_sha256: spec.sha256.as_deref().unwrap(),
        };
        assert!(matches!(
            installer.install(&spec, source, &mut |_| {}),
            Err(InstallError::UnsupportedComponent { .. })
        ));
        let portable = spec.target_dir(&env.portable_deps_root());
        fs::create_dir_all(&portable).unwrap();
        for file in &spec.required_files {
            fs::copy(target.join(file), portable.join(file)).unwrap();
        }
        assert_eq!(resolve(&env, &spec).unwrap().0, binary);
        fs::remove_file(&binary).unwrap();
        assert_eq!(
            resolve(&env, &spec),
            Some((portable.join(REDUMPER_EXE), hash))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                portable.join(REDUMPER_EXE),
                fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            assert!(resolve(&env, &spec).is_none());
        }
        assert_eq!(fetcher.request_count(), 0);
    }
}
