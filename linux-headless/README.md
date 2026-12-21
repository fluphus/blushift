# Blushift headless server and CLI

Build the [embedded frontend and Linux server](../docs/LINUX-BUILD.md) before starting the
[WebUI](../docs/LINUX-HEADLESS.md). The server uses the same Rust engine as the desktop
app and runs without a desktop session, GTK or WebKit. A [Docker Compose setup](../docs/DOCKER.md)
is available for Linux x64 NAS hosts.

## 1. Commands

On startup, `blushift-linux-headless serve` and `daemon` print the actual WebUI
address and port once the listener is ready. The initial local URL is
`http://127.0.0.1:17890/`. Use `--port 18080` to override it. With `--json`,
startup logs go to stderr and the final JSON on stdout includes `webui.url`
and `webui.port`. Read the token from `webui.tokenPath`. `webui.tokenHint` stays null. No WebUI listener starts with `--once`, `--no-webui`, or
the combination `--max-cycles N --dry-run`.

For AI chapter recognition, open WebUI on localhost, through SSH port forwarding,
or via a same-host HTTPS reverse proxy. Under **OCR settings**, choose a provider
and select **Save key**. The server stores an encrypted key. The original browser
keeps a random reference and your model settings. There is no desktop keyring
dependency. Direct LAN HTTP and dry runs do not offer these controls. Add trusted
custom API roots to `BLUSHIFT_WEBUI_AI_BASE_URLS` (comma-separated). See the
[WebUI guide](../docs/CHAPTER-OCR.md#webui) for the cache location and setup.

The binary forwards every command to `blushift_engine::cli` and shares the exact
JSON/exit-code contract with `blushift-cli` and the desktop `--headless` mode:

```text
serve [--config PATH] [--bind local|lan|public] [--port N] [--web-dir DIR] [--no-daemon] [--once] [--max-cycles N] [--dry-run] [--json]
daemon [--config PATH] [--once] [--max-cycles N] [--dry-run] [--bind ...] [--port N] [--no-webui] [--json] [--log-file PATH] [--verbose]
drives [--json]
history [--json]
cd probe --drive <D|/dev/sr0> [--json]
cd rip --request <JSON_PATH|-> [--dry-run] [--progress] [--timeout-seconds N] [--json]
disc probe|titles --drive DRIVE [--timeout-seconds N] [--json]
disc rip --drive DRIVE (--title ID ... | --title smart | --title all | --all) --output DIR [--dry-run] [--timeout-seconds N] [--json]
disc backup --drive DRIVE --output PATH [--dry-run] [--timeout-seconds N] [--json]
ps probe --source PATH [--json]
ps run --request FILE|- [--dry-run] [--progress] [--json]
ps install-redumper [--offline PATH] [--dry-run] [--progress] [--json]
ps3 probe (--drive DRIVE | --source PATH) [--json]
ps3 run --request FILE|- [--dry-run] [--progress] [--json]

probe --source <iso:...|file:...> [--human] [--sha256] [--json]
rip|export --source <...> --output DIR [--mode mkv|backup] [--dry-run] [--json]
chapter scan|apply ... | split ... | config validate --file <PATH|-> [--json]
chapter ocr-status [--json]
chapter ocr --image PATH --count N [--engine auto|windows|paddle] [--language TAG] [--order ORDER] [--json]
chapter ai-models --protocol chat|responses|anthropic --base-url URL [--api-key-stdin | --api-key-env NAME] [--json]
chapter ai-ocr --protocol chat|responses|anthropic --base-url URL --model ID --image PATH --count N [--api-key-stdin | --api-key-env NAME] [--json]
chapter review --source PATH [--mpls ID] --image PATH [--page-start N] [--image PATH [--page-start N] ...] [--engine auto|windows|paddle|manual] [--language TAG] [--order ORDER] [--json]
tools | paths | capabilities | schema [--json]
--help | --version
```

- The AI commands use only explicit credentials from stdin or a named environment
  variable. Desktop credentials stay in the desktop keyring. See the
  [vision model guide](../docs/CHAPTER-OCR.md).
- For [PS1 / PS2](../docs/PS-DISC-WORKFLOW.md), use `ps probe` for an existing ISO, BIN or CUE.
  `ps run` only captures a physical disc (`action: "raw"`). Preview the request, verify
  `redumper.sha256` and supply `approvedRedumperSha256` and `confirmOwnedDisc: true`.
  Set `allowDownloads: true` only to allow installation of a missing managed tool.
  Use `ps install-redumper --offline PATH` for the pinned ZIP.
- For [PS3](../docs/PS3-WORKFLOW.md), use `ps3 probe` or `ps3 run` with `raw`, `decrypt` or `export`.
  Choose a drive or a local source, not both. Only a drive can produce a raw backup.
  Real runs require `confirmOwnedDisc: true`. Decryption also requires `allowDecrypt: true`.
  `decrypt` matches keys offline using the built-in database. For encrypted sources, set
  `decryptBeforeExport: true` on `export`. Set `dkeyPath` to use only one local file.
  `useRedump` permits an HTTP download after an offline miss and defaults to false.
- See `schema --json` → `input_schemas.ps_run_request` and `input_schemas.ps3_run_request`.
  A drive dry run does not read the disc. Use a new absolute output directory for each run.
- For a single physical drive use `disc` (video) or `cd` (audio), not a daemon scan.
  `disc rip` and `disc backup` require an absolute output path; use an empty or new
  directory for `rip` and a new path for `backup`. They wait for completion and do not
  request tray actions. A dry run validates the request, not drive or tool readiness.
  See `schema --json` → `input_schemas.cd_rip_request` for CD examples. Network
  verification is opt-in for `cd rip`; CTDB repair requires explicit confirmation.
- `disc titles --drive /dev/sr0 --json` returns an [offline disc guide](../docs/DISC-GUIDE.md).
  `disc rip --drive /dev/sr0 --title smart --output /output/example --dry-run --json`
  validates the plan without selecting titles. A real smart run stops on
  `DISC_SELECTION_REQUIRED` or `DISC_ALREADY_SAVED`. Review the list and pass
  individual `--title ID` options to choose manually.
- `history --json` lists recent capture receipts without reading a drive or opening media.
  These contain local paths. Redact them before sharing a report.
- `chapter scan --source show.mkv --json` reads embedded chapter times and names.
  `chapter review` also accepts an MKV as its source. Omit `--mpls` in that case.
- `chapter scan` accepts absolute paths or paths relative to the current working directory
  (also after `file:`/`iso:` prefixes); the WebUI `chapter_scan` runs on the server host and
  requires absolute server paths (relative paths are rejected).
- `chapter review --source 00001.mpls --image p1.png --image p2.png --json` merges
  up to 32 images without writing files. Global chapter numbers take priority. For
  page-local numbering, put `--page-start 7` after the image where 01 means chapter 7.
  For unnumbered pages, choose `row-ltr` (default), `row-rtl`, `column-ltr` or
  `column-rtl`. Only the first image defaults to chapter 1 without numbers; later
  unanchored titles and candidates beyond the playlist stay in `pages[].unassigned`.
  Check `pages[].warnings` for per-image diagnostics. `--engine manual` skips OCR and
  takes no order/language. Agents can read the original `pages[].imagePath` on the
  host and show it to the user. `draft` keeps the source `startNs` and candidate origins;
  missing or conflicting names are null. After review, send a separate
  `{"chapters":[{"name":"Intro","startNs":0}]}` document to
  `chapter apply --mkv /media/movie.mkv --chapters - --dry-run --json` before writing.
- `serve` starts the unified Headless V2 service + WebUI. The React frontend is
  embedded at compile time (`AssetSource::Embedded`, built from `app/dist/`);
  no GTK/WebKit/X11 runtime is involved.
- `daemon` is the long-running Headless V2 entry. `enabled=false` disables automatic
  jobs but does not stop the service. Validate a file with `config validate --file PATH --json`.
  Legacy `dryRun=true` disables automation on migration; only `--dry-run` selects preview mode.
- **Use `daemon --config PATH --once --dry-run --json` for a scan without ripping.**
  It inspects all drives without running ripping tools, creating output directories, or ejecting.
  Without `--dry-run`, `--once` immediately schedules eligible jobs, waits for all results,
  and exits 5 on failure or cancellation. Check `results`, not just `lastResult`. Set
  `ejectOnComplete`, `cdEjectOnComplete` and `ejectOnFailure` to `false` to keep all trays closed.
  `--no-daemon` conflicts with `--once`; `--max-cycles N --dry-run` alone does not scan drives.
- `mkvScope: "smart"` and the per-drive `drivePolicies` map apply to automatic video jobs.
  A one-shot job requiring review is reported as `skipped` with
  `HEADLESS_REVIEW_REQUIRED`. A long-running server keeps selection requests in
  memory for up to 24 hours. See [server settings](../docs/LINUX-HEADLESS.md).
- `GET /api/v1/archive` returns HTTP 501 `archive_disabled` on this host:
  Archive is quarantined outside core/engine/headless.
- Exit codes are shared: `0` success / `2` usage or config / `3` source,
  device, or headless config / `4` external tool missing / `5` operation /
  `6` export / `7` backup does not accept `iso:`/`file:`.

`--help` lists the full surface. Commands supporting `--json` write one JSON
document to stdout; human diagnostics go to stderr. In `paths --json`,
`schema_version` versions the CLI envelope and `schemaVersion` versions the
platform paths payload. They are independent, even when both are `1`.

## 2. Tests

```bash
cargo test  --manifest-path linux-headless/Cargo.toml
cargo check --manifest-path linux-headless/Cargo.toml --all-targets
```

Integration tests cover the unified CLI parity/JSON/exit-code contract and a
**live loopback WebUI** test (`tests/webui_live.rs`): it starts
`EngineRuntime::new()` +
`webui::start_with_override(..., Some(BindMode::Local), Some(port), None)` in a
child process with a hermetic `HOME`/XDG tree, then verifies over real TCP:

- `GET /` = 200, embedded React `index.html` with the injected
  `/__webui/bridge.js`;
- `GET /__webui/bridge.js` = 200 JavaScript;
- `GET /api/v1/health` = 200 `{ ok: true, mode: "webui" }` with Bearer auth;
- `POST /api/v1/ipc` `app_info` = 200 and `host_capabilities` = 200 with
  `host: "webui"` and `archive_list.available == false`;
- `GET /api/v1/archive` = **501** `archive_disabled`;
- `EventBus` -> `GET /api/v1/events?after=0` delivers whitelisted events and
  drops non-whitelisted ones (no Tauri involved).

If `app/dist` was not built before the Rust build, the live test prints an
explicit SKIP (it never fakes a pass).
