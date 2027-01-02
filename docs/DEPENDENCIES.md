# Runtime tools and third-party material

Open **Components** on the desktop or run `blushift-cli tools --json` to check the tools found on your machine. A tool installed for an interactive account may be missing from the PATH of a Linux service. Check under the account running Blushift.

## Choose the tools you need

| Task | Tools | Setup |
| --- | --- | --- |
| Play a disc or file on the desktop | mpv | Use a compatible local installation. Windows can install a pinned mpv build. A custom configuration may load scripts, so only select a trusted directory. |
| Navigate BD-J menus | Java runtime and matching libbluray JARs | The Windows bundle uses Temurin 8u514-b01 and the JARs from the mpv build. On Windows, BD-J may require the x64 Microsoft Visual C++ v14 Redistributable. Navigation also depends on disc and player support. |
| Save video or create a video disc backup | [MakeMKV](https://www.makemkv.com/) | Install separately. Blushift detects local installations. Follow the [Linux instructions](https://www.makemkv.com/forum/viewtopic.php?f=3&t=224) for Linux. |
| Rip audio CDs | cyanrip and FLAC tools | Install via the Windows component manager or use tools available to your system. Check the drive's offset before your first rip. |
| Split MKV or write chapters | MKVToolNix | Install the tools on demand on Windows x64 or Linux x64. You can also select an existing directory with `mkvmerge` and `mkvpropedit`. |
| Split an MKV containing FLAC | MKVToolNix with `mkvextract`, plus Xiph `flac` | Use the Windows component manager or install `flac` on the host. Linux users can install `mkvtoolnix` and `flac` together from their distribution. Docker includes both. |
| Read chapter names | Windows OCR, PaddleOCR or an optional vision service | [Menu recognition](CHAPTER-OCR.md) describes language packs, local models, credential storage and what leaves your device. |
| Back up PS1 / PS2 discs | redumper b780 | Available on demand for Windows x64 and Linux x64. Confirm the tool and checksum before use. [Backup instructions](PS-DISC-WORKFLOW.md) |
| Back up PS3 discs | Built-in reader and exporter | Raw backup needs no external tool. Disc-level decryption requires a suitable key and explicit approval. [Supported sources](PS3-SUPPORT.md) |

The [component lock file](../deps-lock.json) contains versions, supported downloads, licenses, checksums and upstream source references. The [Rust installer](../crates/blushift-engine/src/deps/manifest.rs) and the [packaging scripts](../tools/packaging/) use that file. The runtime `deps/manifest.json` records installations on one machine. It is local state.

## Installation and verification

The Windows user data root is normally `%LOCALAPPDATA%\Blushift`. On Linux it is `$XDG_DATA_HOME/Blushift` or `$HOME/.local/share/Blushift`. Portable layouts can also use `data/deps` beside the executable. Run `paths --json` to inspect the active paths.

Managed downloads are checked against the pinned size and SHA-256. The installer verifies the selected executable files and supporting libraries for MKVToolNix and redumper. Neither tool is part of the default bulk installation. For an offline installation, use the matching upstream package. A modified archive cannot override the pinned checksums for these tools.

The managed Linux MKVToolNix build extracts the required programs and libraries from the official AppImage. It runs without FUSE and requires x86-64 glibc 2.28 or newer, the system loader, `/bin/sh`, libgcc, libstdc++, GMP and zlib. Clearing the selected directory restores automatic discovery.

An older managed installation with only two tools needs **Repair** to pass the new integrity check. If you choose your own directory, only FLAC splits need an executable `mkvextract` next to `mkvmerge`. For 32-bit audio, use Xiph `flac` 1.4 or newer. The WebUI uses tools on the server. The CLI accepts `--mkvmerge PATH` and `--flac PATH`. You can also set `BLUSHIFT_FLAC_EXE` or `BLUSHIFT_FLAC_PATH` on the host.

Blushift does not distribute MakeMKV, its registration data, libmmbd or KEYDB. Where supported, the player can use LibMMBD from a local MakeMKV installation. Keep a backup before updating local key databases. A successful download does not establish that a particular disc is readable.

## Network services and privacy

- Disc identification uses [TheDiscDB metadata](DISC-GUIDE.md) compiled into the engine. The matcher makes no request to TheDiscDB. Reading local MKV chapter times and names needs no external program. Writing chapters and splitting still require MKVToolNix.

- TMDB, Bangumi and music metadata services receive search queries or disc identifiers when you use their lookup features. Check each provider's terms before redistributing metadata or artwork.
- AccurateRip can provide drive offsets and verification results. CTDB verification and repair use network services. Review the options before starting a rip and retain original output when attempting repairs.
- PS3 disc matching uses the [bundled snapshot](../crates/blushift-engine/data/PS3-DISC-KEYS.md) offline. An optional per-run Redump download uses plain HTTP only after an offline miss. The disc ID stays on the host.
- Local OCR processes images on the host. An explicit [AI request](CHAPTER-OCR.md#webui) sends the current image and chapter count to the configured endpoint. Protect `webui-settings.json`, the browser profile and credential storage. Do not share API keys, disc keys, detailed logs or unredacted drive reports.

## Licensing and redistribution

Blushift uses [GPL-3.0-or-later](../LICENSE). [NOTICE](../NOTICE) records third-party attributions, including the CUETools-derived CD repair code. Preserve all applicable upstream notices. Check each shipped binary, library and data set separately.

| Component | License or distribution terms |
| --- | --- |
| mpv full build | GPL-2.0-or-later. Account for FFmpeg, libdvdcss, libdvdread, libdvdnav, libbluray and the matching build scripts. |
| libbluray JARs | LGPL-2.1 |
| Temurin JRE 8 | GPL-2.0 with Classpath Exception |
| cyanrip | Upstream source is LGPL-2.1-or-later. The pinned Windows executable statically includes GPL libcdio and libcdio-paranoia components. Treat the executable as GPL-3.0-or-later. |
| FLAC | The FLAC and metaflac tools use GPL-2.0-or-later. The separate libFLAC library uses BSD-3-Clause. |
| MKVToolNix | GPL-2.0-only. Include notices for any additional libraries if redistributing a package. |
| redumper | GPL-3.0. The pinned source and license are linked in the lock file. |
| Disc catalog | [TheDiscDb/data](https://github.com/TheDiscDb/data) under the [MIT license](../crates/blushift-engine/data/disc-catalog/LICENSE). The [manifest](../crates/blushift-engine/data/disc-catalog/manifest.json) pins the source and digests. Redistribution includes the license in [NOTICE](../NOTICE). |
| Reference data | [EAC calibration data](../crates/blushift-engine/data/EAC-REFERENCE-DISCS.README.md) is included with permission. AccurateRip offsets and the Redump snapshot have their own terms. See [NOTICE](../NOTICE). |

The pinned libbluray 1.5.1 source archive now points to the [exact upstream tag commit](https://code.videolan.org/videolan/libbluray/-/tree/a24f4fad4d62893de647abc8671397747b2359dd), because the old release directory does not provide the archive. This changes source links only; the mpv full build and matching JARs remain pinned to the same binaries.

For binary distributions, follow the [packaging guide](PACKAGING.md). Include the corresponding sources for every covered component, its build scripts and required license texts. A link to an upstream homepage does not supply those materials.
