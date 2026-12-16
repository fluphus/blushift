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

### Playback and tools

The desktop player uses `player://event`. Media changes arrive on `disc://event`. Listen for a disc change before reusing cached title selections, thumbnails or metadata. Long-running dependency installs report `deps://progress`. Read `deps_status` again after an install, repair or cancellation. The [dependency guide](DEPENDENCIES.md) covers separate installations, checksums and licensing.

### Chapters and menu recognition

`chapter_scan` reads chapter times from the playlist. `chapter_preview` loads a menu image. `chapter_ocr` and `chapter_ai_ocr` return name suggestions for review. Only `chapter_apply` writes the reviewed chapters to the MKV. Check `chapter_tool_status` before writing or splitting. The desktop command `chapter_set_tool_directory` accepts `directory: null` to restore automatic discovery.

For model access, `chapter_ai_models` lists models. `chapter_ai_save_key` returns a credential reference. `chapter_ai_forget_key` removes a saved key. The desktop and WebUI use separate stores. Never put the key, browser reference or login token in logs or error reports. The [OCR guide](CHAPTER-OCR.md) covers image preview verification, correction and CLI requests.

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
