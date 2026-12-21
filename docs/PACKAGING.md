# Windows packaging and source archives

Use a clean checkout of the commit that will be distributed. Install the x64 MSVC Rust toolchain, Visual Studio C++ build tools, Windows SDK, Node.js 22.18 or newer in the 22.x line, npm and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/). Use Windows PowerShell 5.1 or later. Full 7-Zip is required for strict installer inspection.

## Build the desktop app

In PowerShell, start in the repository root.

```powershell
Set-Location app
npm ci
npm run tauri build
Set-Location ..
```

The Tauri build hooks prepare `blushift-drive-helper.exe`. Keep the Windows helper with the application. Distributing the main executable alone leaves privileged drive operations unavailable. The NSIS installer runs per user. Authenticode signing is optional and disabled by default. The [signing hook](../tools/packaging/sign-tool-hook.ps1) accepts configuration outside the source tree. Never commit a signing key or certificate password.

## Choose a package

Run the following commands from the repository root. The default destination is `dist-packages`. Keep the version in `app/package.json`, `app/src-tauri/Cargo.toml` and `app/src-tauri/tauri.conf.json` in sync.

**Thin installer**

The desktop and CLI each embed the offline catalog to support standalone use. The NSIS hook sets a 48 MiB LZMA dictionary so the solid archive can reuse repeated data across both binaries. Use full 7-Zip to inspect the archive and compare its extracted programs to the release binaries. The thin installer still has a 30 MiB limit.

```powershell
powershell -NoProfile -File tools/packaging/package-thin.ps1
```

The installer includes the desktop app, `blushift-cli.exe`, the drive helper and license notices. The separate copy of the desktop executable in the staging directory is for verification. Publish the installer and the matching source archive together. Supported tools can be installed from **Components** as needed.

**Offline installer**

Prepare the exact materials identified by [deps-lock.json](../deps-lock.json). The following example uses a separate input directory. The files do not ship in a source checkout.

```powershell
$inputs = 'D:\BlushiftInputs'
powershell -NoProfile -File tools/packaging/package-offline.ps1 `
  -MpvSource "$inputs\mpv-full" `
  -JreSource "$inputs\jre8" `
  -CyanripSource "$inputs\cyanrip-win64.exe" `
  -FlacArchive "$inputs\flac-1.5.0-win.zip" `
  -DriveOffsetsSource "$inputs\DriveOffsets.bin" `
  -Strict
```

- The mpv directory must contain the Windows x64 program and its BD-J JARs. The JRE directory must contain `bin\server\jvm.dll`. Use the original FLAC ZIP.
- The [AccurateRip drive offsets snapshot](https://www.accuraterip.com/accuraterip/DriveOffsets.bin) must match the format and record count expected by [the script](../tools/packaging/package-offline.ps1). Review any upstream changes before updating that expectation.
- The installer stages the tools, license texts and application sources under `data\deps`. MakeMKV, LibMMBD, KEYDB, registration data and personal key files are excluded. MKVToolNix and redumper are separate on-demand installations.
- The desktop app and CLI compile the [PS3 disc key snapshot](../crates/blushift-engine/data/PS3-DISC-KEYS.md) into the executable. The source archive must contain the same snapshot. No separate runtime file is required.
- `-StageOnly` prepares the payload without building an installer. Protect the staged files just as you would the final package.

The engine embeds the [offline disc catalog](DISC-GUIDE.md). Retain the complete root `NOTICE` in distributions. The source archive checks for the snapshot, its license, manifest, regeneration tools and the Docker deployment files. Verify the data locally with `python -B -m unittest discover -s tools/disc-catalog -v`.

## Generate corresponding source

```powershell
powershell -NoProfile -File tools/packaging/archive-app-source.ps1
$version = (Get-Content -Raw -Encoding UTF8 app/src-tauri/tauri.conf.json | ConvertFrom-Json).version
powershell -NoProfile -File tools/packaging/archive-app-source.ps1 -VerifyOnly -ArchivePath "dist-packages\blushift-$version-source.zip"
```

The [source exporter](../tools/packaging/source-archive.ps1) uses `git archive` on the build commit. It includes the application, Rust crates, headless server, scripts, packaging tools, lock files, public documentation, three README translations, license and notices. It adds `SOURCE-INFO.json`, `SOURCE-OFFER.txt` and `THIRD-PARTY-SOURCES.md`. Keep the ZIP, SHA-256 sidecar, source offer and metadata together. A dirty-tree rehearsal is unsuitable for release.

The application source ZIP does not contain all upstream sources. For a distribution that ships third-party binaries, collect the exact corresponding materials described in [the dependency guide](DEPENDENCIES.md). Include source for linked libraries, patches and build scripts as required.

```powershell
powershell -NoProfile -File tools/packaging/archive-sources.ps1 -ManifestOnly
powershell -NoProfile -File tools/packaging/archive-sources.ps1 -Stage -CacheDir "D:\BlushiftInputs\sources" -OutDir "dist-packages\sources"
```

The second command stages files already available locally. The script does not download missing sources. Check `SOURCES-MANIFEST.json` and the actual files before publishing. Make the materials available from the same distribution channel as the binaries.

## Verify the output

```powershell
powershell -NoProfile -File tools/packaging/verify-artifacts.ps1 -Strict
```

Inspect the manifest, commit, version and checksums. Builds distributed together must use the same source commit. A successful source ZIP check does not prove that an installer was built, signed or tested. Test the resulting installer on a clean machine, particularly the offline components and the drive helper.
