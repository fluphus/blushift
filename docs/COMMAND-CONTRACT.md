# Blushift interface reference

Use the CLI to automate jobs. Desktop and WebUI code call the same engine, but the available commands depend on the host, permissions and connection.

## Discover the current contract

```sh
blushift-cli schema --json
blushift-cli capabilities --json
blushift-cli paths --json
blushift-cli tools --json
```

On a Linux server, substitute `blushift-linux-headless`. The [CLI reference](../linux-headless/README.md) covers request files, examples, progress and exit codes. With `--json`, read one JSON result from stdout. Diagnostics and progress appear on stderr. Check the exit status and the result's `ok` field.

| Reference | Use it for |
| --- | --- |
| [Command discovery](../crates/blushift-engine/src/cli/discovery.rs) | CLI parameters, supported commands and request schemas |
| [Frontend wrappers](../app/src/lib/ipc.ts) and [types](../app/src/lib/types.ts) | Exact argument names, optional fields, result types and event payloads |
| [Desktop registration](../app/src-tauri/src/lib.rs) | Commands exposed by Tauri |
| [Engine commands](../crates/blushift-engine/src/commands.rs) | Validation, task coordination and shared operations |
| [Host capabilities](../crates/blushift-core/src/capability.rs) | Availability by host and reasons for disabled operations |
| [WebUI gateway](../crates/blushift-engine/src/webui/ipc.rs) | Allowed browser operations and server-side restrictions |

## CLI and host operations

The [worked example](../linux-headless/README.md#from-a-title-list-to-episode-files) uses the same commands on desktop and Linux. `schema --json` describes input and repeated flags. In `capabilities --json`, the CLI name and the corresponding host operations share a `cliCommand`. Check `requiresLocalWebUi` before connecting.

| CLI | Shared operation | Input and result |
| --- | --- | --- |
| `disc titles`, `disc rip` | `disc_list_titles`, `makemkv_rip_start` | Choose one of `--drive` or `--source iso:PATH` / `file:DIR`. Pass the returned `guide.layoutKey` as `--expect-layout`. Stale selections fail before capture. |
| `history`, `history check` | `capture_history_list`, `capture_history_check` | Supply a job ID or pass a query object on stdin with `--query -`. A disc query needs a strong `v1:` key. |
| `chapter scan` | `chapter_scan` | Pass `--for-split` to inspect the duration and tracks of an MKV without chapters. |
| `chapter review` | Chapter scan, OCR and history check | `--job` and `--file-index` restore an unchanged MKV. Optional `--cut` values are one-based chapter numbers. `split.plan` is input to `split`. |
| `split` | `chapter_mkv_split` | Use a JSON plan or one or more `--cut` times with `--mkv` and `--output-dir`. Both forms enable TrueHD pre-roll by default and accept `--no-truehd-preroll` to opt out. |
| `episodes search`, `episodes seasons`, `episodes list` | `tmdb_tv_search`, `tmdb_tv_details`, `tmdb_tv_season`, `bgm_search`, `bgm_episodes` | Network lookups return provider attribution. Season discovery is specific to TMDB. |
| `episodes match` | Local episode matching | Emits a draft with `entries`, `unmatched` and `skipped`. Require `complete` and review corrections before writing. |
| `history write-nfos`, `history forget` | `capture_history_write_nfos`, `capture_history_forget` | Both accept `--dry-run`. Pass only the reviewed array to `--entries`. |
| `automation status`, `automation settings` | `headless_status`, `headless_settings_get` | Includes `settingsRevision`. Webhook URLs are omitted from CLI output. |
| `automation configure`, `automation policy` | `headless_settings_set` | Merge the patch or one policy into the live settings and submit the original revision. Use `--revision` to require the version you reviewed. Both accept `--dry-run`. |
| `automation run`, `automation cancel`, `automation resolve` | `headless_run_now`, `headless_cancel`, `headless_resolve_review` | Operate on a running instance. Repeat `--title` to select multiple titles or use `--skip`. |

Only `automation` requires a running local listener. Its queue, drive reservations and review IDs belong to that process. Use the same account and data directory as the host. The CLI observes the WebUI write policy and reads its token locally. Never pass a token on the command line.

## Desktop IPC

Commands use snake_case names and camelCase argument keys. Prefer the typed wrappers in `app/src/lib/ipc.ts`. Treat filenames, titles and tool output as data. Use stable error codes for control flow, without parsing translated messages.

```ts
import { invoke } from "@tauri-apps/api/core";
import type { DriveSummary, HostCapabilitiesDto } from "./types";

const host = await invoke<HostCapabilitiesDto>("host_capabilities");
const drives = await invoke<DriveSummary[]>("disc_list_drives");
```

### Drives and tasks

- `disc_list_drives` enumerates drives. Identity can be present with an empty tray. `disc_probe_drive({ letter, allowSpti })` inspects one drive. A recognized game disc retains `kind: "data"` and adds `playStation`. Its absence is inconclusive.
- `makemkv_drive_details` reads the MakeMKV view. `drive_standard_info` and `drive_self_test` are explicit hardware operations. Check the host's permissions before requesting them. On supported devices, `drive_mode_probe` reads settings and `drive_mode_apply` applies the selected scenario. Persistent device writes require confirmation.
- `disc_lease_snapshot` reports drive ownership. A busy drive may reject another operation with `DRIVE_BUSY` or `DRIVE_BUSY_CROSS_PROCESS`. Other drives can work independently. Resolve busy state through job status or cancellation. Never terminate a process solely by matching its executable name.

| Task | Start | Current state | Cancel | Event |
| --- | --- | --- | --- | --- |
| Video extraction | `makemkv_rip_start` | `makemkv_rip_status` | `makemkv_rip_cancel` | `bdrip://event` |
| Disc backup | `makemkv_backup_start` | `makemkv_backup_status` | `makemkv_backup_cancel` | `makemkvbackup://event` |
| CD extraction | `cd_rip_start` | `cd_job_status` | `cd_rip_cancel` | `cd://event` |
| Offset calibration | `cd_calibration_start` | `cd_calibration_result` | `cd_calibration_cancel` | `cdcal://event` |
| MKV splitting | `chapter_mkv_split` | Returned result | `chapter_mkv_split_cancel` | `mkvsplit://progress` |

Register event listeners before submitting a job. Associate updates with the operation ID and drive. Use status snapshots to recover after reconnecting. An accepted cancellation request does not guarantee that the worker has stopped or that partial output was removed.

For a single disc, probe before submitting a new job. `disc_list_titles` lists video titles. `cd_probe_toc` reads the CD table of contents. `cd_calibration_apply` saves the selected correction after review. Calibration is specific to the drive.

### Disc selection and automatic jobs

- `disc_list_titles` includes `guide`. Use `recommendedIds` as a suggestion. `needsReview` stops unattended smart selection. `groups[]` links a continuous title to its ordered parts. `matches[]` carries title IDs, episode ranges and sparse chapter names. `edition` can be null even when the disc has a readable volume label. See [matching rules](DISC-GUIDE.md).
- `disc rip --title smart` stops with `DISC_SELECTION_REQUIRED` for uncertain choices. If the selected files are already present, `DISC_ALREADY_SAVED` includes `result.duplicateJobId` in JSON output. Look it up with `history --json` or explicitly select the title IDs to save another copy.
- Pass the original `guide.layoutKey` as `expectedLayoutKey` when starting an MKV job from a title list. On `DISC_LAYOUT_CHANGED`, read the list again. Do not carry a selection across disc changes.
- `disc_list_drives` returns `policyKey`. Use it as the key in `settings.drivePolicies`. Read `headless_settings_get` before changing a setting. Submit the complete settings object and its original `settingsRevision` as `headless_settings_set({ settings, expectedRevision })`. On `HEADLESS_SETTINGS_CONFLICT`, reload the settings and review the edits. Older clients may omit the revision. A legacy WebUI request without the map preserves existing per-drive choices. The global MKV scope accepts `all`, `main` and `smart`.
- `headless_status.triggerState` reports whether insertions can start jobs in the running process. `ready` still requires the saved global switch and media policy. `disabled` includes WebUI-only and dry-run launches. `unavailable` indicates a watcher startup failure. This field is read-only and separate from `settings.enabled` and `settingsRevision`.
- A pending decision appears in `headless_status.reviews`. A duplicate can include `duplicateJobId` for opening the exact earlier receipt. Looking it up leaves the pending decision open. Send `headless_resolve_review({ reviewId, titleIds: [2, 4] })` or explicitly send `titleIds: null` to skip. IDs refer to the probed title list. The one-use request queues a recheck. Read status and recent results to observe execution. A changed disc or expired review requires a fresh scan.

### Rip history

`capture_history_list()` returns recent receipts without opening output files. To check the current files, call `capture_history_check({ query })`. The result is null or `{ record, available }` with one availability flag per output file. The three query forms are:

```ts
{ kind: "job", jobId }
{ kind: "mkv", layoutKey, titleIds }
{ kind: "cd", toc }
```

Successful splits also publish a separate `mode: "mkv"`, `origin: "split"` receipt under the returned `jobId`. Its files contain only published segments in plan order. It has no disc layout key. An in-place chapter write by Blushift refreshes the file size and modification time of matching receipts. Missing timestamps, replaced or externally changed files and forgotten receipts cannot be rebound by name alone.

The job check also returns incomplete jobs. Disc queries look for successful results with files still present. The server takes file paths from its own receipts. `capture_history_forget({ jobId })` requires write access and removes one receipt only. This API works on headless hosts independently of the desktop archive.

`capture_history_write_nfos({ jobId, entries })` creates episode NFO files for a verified MKV capture or split. Each entry uses a zero-based `fileIndex` from the original receipt and includes `showTitle`, `season`, `episode` and `title`. Optional fields are `plot`, `aired` and `runtimeMinutes`. Caller-supplied paths are rejected. The host rechecks the directory, file size and modification time before writing. A conflict with an existing NFO stops the batch during validation. An I/O failure after writing begins can leave some new files in place.

### Playback and tools

The desktop player uses `player://event`. Media changes arrive on `disc://event`. Listen for a disc change before reusing cached title selections, thumbnails or metadata. Long-running dependency installs report `deps://progress`. Read `deps_status` again after an install, repair or cancellation. The [dependency guide](DEPENDENCIES.md) covers separate installations, checksums and licensing.

### Chapters and menu recognition

`chapter_scan` reads a Blu-ray playlist or a local MKV. The result identifies the timeline with `timestampSource: "mpls" | "mkv"`. Omit the playlist ID for an MKV. MKV scans return one `embeddedNames` entry per chapter, with an empty string for missing names. Pass `forSplit: true` (CLI `chapter scan --for-split`) to allow an MKV with a valid duration, tracks, media clusters and no Chapters element. In that case `chapters` and `embeddedNames` are both empty arrays. An existing malformed or ambiguous chapter table still fails. Normal scans and chapter review still require chapters.

When the MKV track table fits within 1 MiB and can be parsed, the scan includes zero-based `flacTrackIds` and `subtitleTrackIds`. Empty arrays mean no matching tracks. Omission means unknown. A nonempty `trueHdTrackIds` identifies detected `A_TRUEHD` tracks. The codec ID alone cannot establish whether they contain Atmos data.

`chapter_preview` loads a menu image. `chapter_ocr` and `chapter_ai_ocr` return name suggestions for review. Only `chapter_apply` writes the reviewed chapters to the MKV. Check `chapter_tool_status` before writing or splitting. The desktop command `chapter_set_tool_directory` accepts `directory: null` to restore automatic discovery.

For model access, `chapter_ai_models` lists models. `chapter_ai_save_key` returns a credential reference. `chapter_ai_forget_key` removes a saved key. The desktop and WebUI use separate stores. Never put the key, browser reference or login token in logs or error reports. The [OCR guide](CHAPTER-OCR.md) covers image preview verification, correction and CLI requests.

### Splitting an MKV

Desktop and writable WebUI clients call `chapter_mkv_split({ request })`. Both presets and manual cuts produce the same list of `segments` and nanosecond `ranges`. The CLI accepts two input forms.

```text
split --plan <file|-> [--truehd-preroll | --no-truehd-preroll] [--mkvmerge PATH] [--flac PATH] [--dry-run] [--json]
split --mkv FILE --output-dir DIR --cut TIME [--cut TIME ...] [--truehd-preroll | --no-truehd-preroll] [--mkvmerge PATH] [--flac PATH] [--dry-run] [--json]
```

The direct form accepts relative paths, covers the entire file, names outputs `part-001.mkv` onward and refuses to overwrite. Supply 1–199 strictly increasing times inside the file, up to 100 hours. Times accept decimal seconds or `HH:MM:SS` with up to nine fractional digits. A JSON plan uses absolute paths and may specify custom names, skipped ranges and joins. The engine selects the processing mode from the input tracks. The capability flags `mkvSplitFlac`, `mkvSplitSubtitles` and `mkvSplitTrueHdPreroll` indicate support. Check `chapter_tool_status` for `mkvextractAvailable`, `mkvextractPath`, `flacAvailable` and `flacPath` on the host.

* The CLI preview reads track headers and validates paths without launching a tool or creating a directory. It reports zero-based `flacTrackIds`, `trueHdTrackIds` and candidate `subtitleTrackIds`, plus `trueHdPreroll`, `requiredTools`, `missingTools`, `mkvextractPath` and `flacPath`. `trueHdPreroll` is the requested setting. It has no effect on files without a TrueHD track. With `strategy: "remux"`, `argv` and `commandline` describe one mkvmerge invocation. With `strategy: "inspectTimeline"` both are null. The actual commands depend on keyframes, audio sync and subtitle overlap.
* Video stays compressed. For video timestamps with a tick of at most 1 ms, a cut less than half a tick after a keyframe maps to that keyframe. Later cuts advance to the next keyframe. The request keeps its nanosecond precision. MLP tracks retain their original packets.
* A chapter timestamp can differ from the corresponding video keyframe by a fraction of a tick. For single ranges and a flat, single edition in the header, Blushift removes a stray edge marker only if it matches the exact rounding error of less than half a tick at an original chapter boundary. Adjacent outputs must share the marker’s ChapterUID. For isolated excerpts, the indexed video boundary must confirm the offset. Without that index isolated markers are left intact. Only the staged chapter table changes.
* `trueHdPreroll` defaults to `true` on all clients, including older plans that omit the field. An explicit `false` preserves the original TrueHD packets without overlap. Playback may then start at the next sync point. The mutually exclusive `--truehd-preroll` and `--no-truehd-preroll` flags override the plan. For each affected TrueHD track the engine matches the first copied audio unit against the source and prepends the original units from the preceding major sync. Each extra access unit occupies its own BlockGroup with positive [DiscardPadding](https://www.rfc-editor.org/rfc/rfc9559.html#section-5.1.3.5.7) covering the full unit. The compressed audio and Atmos extensions remain intact. Directly concatenating extracted tracks would repeat the extra packets. Only output file starts are protected. Internal joins and HDMI receiver behavior remain outside this guarantee.
* With pre-roll enabled and a TrueHD track present, `outputs[].trueHdLeadNs` reports the common timeline shift in nanoseconds. The longest decoder prefix is rounded up to whole milliseconds. Video, other tracks and chapters move together. Zero means no prefix was needed. The field is absent on other exports. No extra codec is needed. Each affected file undergoes another remux and verification pass before publication.
* mpv uses the in-band instructions. VLC 3 may play the preceding audio when opening the MKV directly. On affected outputs, `outputs[].vlcStartNs` gives a VLC-only accurate seek target half a millisecond before the common origin. A seek directly to the first video keyframe can skip the required sync packet. Avoid applying this seek on top of a player's own sample trimming.
* When any file needs pre-roll, `vlcPlaylistPath` identifies a UTF-8 local `.m3u8` in output order. Entries use escaped relative filenames and `#EXTVLCOPT:start-time` only on affected files. A name collision adds a numeric suffix even when MKV overwrite is enabled. A playlist write failure adds an `MKV_SPLIT_VLC_PLAYLIST` warning and leaves the verified MKVs available. Only MKVs enter the episode list and history. The WebUI's authenticated handoff generates its per-file playlist from the authorized MKV independently of the local sidecar.
* Embedded FLAC uses the `mkvextract` next to `mkvmerge` and Xiph `flac`. Each track is decoded once and re-encoded losslessly at the original sample rate, channel count and bit depth. The output is extracted again and checked against the encoder’s sample count and PCM checksum. For 32-bit FLAC it uses the encoder’s frame offsets to avoid a single-block import on older libFLAC builds. The final frame count is checked for fixed block sizes. Other audio is remuxed. Audio-only FLAC uses the requested times. Unsupported sample widths and discontinuous FLAC timestamps stop the export.
* SRT, ASS, SSA, WebVTT and PGS are mapped to each retained interval. A cue that spans a boundary ends in the first file and resumes in the next. When a PGS clear and its preceding display survive together, the explicit clear keeps its own timestamp even if the MKV block advertises a shorter duration. When two retained ranges from the same text event are joined in a file, the event stays continuous. The finished file is checked against the rebuilt subtitle packets, including their timing and payload. Other subtitle codecs use the original mkvmerge behavior and produce a warning.
* Progress may include `analyzing`, `extracting`, `audio`, `subtitles`, `splitting`, `remuxing` and `verifying` before `finalizing`. Cancel with `chapter_mkv_split_cancel` or Ctrl+C on the CLI. The result includes `flacTrackCount` and `subtitleTrackCount` for tracks handled separately. Per-file `startNs`, `endNs` and `durationNs` describe the request. `measuredDurationNs` comes from the final MKV.
* A missing extractor or codec returns `MKVEXTRACT_NOT_FOUND` or `FLAC_NOT_FOUND` (CLI exit 4). Timeline, audio, subtitle and verification failures use `MKV_SPLIT_TIMELINE_FAILED`, `MKV_SPLIT_AUDIO_FAILED`, `MKV_SPLIT_SUBTITLE_FAILED` and `MKV_SPLIT_VERIFY_FAILED` (exit 5). An unverifiable TrueHD restart returns `MKV_SPLIT_TRUEHD_FAILED` (exit 5). Retry with `--no-truehd-preroll` to skip pre-roll explicitly. An explicit refusal by mkvmerge remains `MKV_SPLIT_UNSUPPORTED_TRACK` (exit 5). HTTP sends lowercase codes and the bridge restores the uppercase prefix. No receipt is published on failure.

### PlayStation backups

The desktop calls `ps_disc_probe` and `ps_disc_workflow_run` for [PS1 / PS2](PS-DISC-WORKFLOW.md), and `ps3_probe_drive` and `ps3_workflow_run` for [PS3](PS3-WORKFLOW.md). Both use `platforms://progress` and `ps3_task_cancel({ taskId })`. Check `input_schemas.ps_run_request` and `input_schemas.ps3_run_request` in `schema --json`. A dry run validates the proposed operation without reading the physical drive. A separate request authorizes execution.

PS3 `decrypt` and `export` with `decryptBeforeExport: true` can match a key offline without a file path. Real decryption requires `allowDecrypt: true`. A successful run reports `keySource` as `bundled`, `local`, `file` or `redump`. A preview never claims a match. The desktop-only `ps3_decrypt_iso` accepts an empty `keyPath` for offline matching.

The desktop image tools save `<name>.dec.iso` in an existing folder. An unavailable folder returns `PS3_DECRYPT_DIRECTORY`. After checking the source, `ps3_export_game` accepts a new or empty local folder. The combined action uses `exported` beside the decrypted ISO. If export fails, the ISO remains available for a retry. The separate `ps3 run` workflow requires a new `outputDir` for the entire job.

## WebUI

See [server setup](LINUX-HEADLESS.md). All API requests require a Bearer token. The same-origin browser bridge sends JSON to `POST /api/v1/ipc` with `Content-Type: application/json` and `X-Blushift-Confirm: true`. This header is a transport check. Commands that require explicit confirmation still check their own request fields.

```json
{"cmd":"host_capabilities","args":{}}
```

Use the returned `commands` map to decide which controls to offer. An authenticated browser still has a narrower command set than the desktop. Model access additionally requires a protected connection and an allowed provider. `--dry-run` disables these model operations.

| Endpoint | Purpose |
| --- | --- |
| `GET /api/v1/health` | Check that the authenticated server is ready |
| `GET /api/v1/drives` | List drives on the server |
| `GET /api/v1/status` | Recover job status |
| `GET /api/v1/events?after=0` | Poll permitted events after a sequence number |
| `GET /api/v1/headless/settings` | Read automation settings and state |

File paths in WebUI requests refer to the **server**. Use absolute paths. The server restricts menu images to its chapter cache. The standalone server does not expose desktop playback or PlayStation backup operations.
