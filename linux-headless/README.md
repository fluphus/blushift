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

Use `blushift-linux-headless` on a server or `blushift-cli` from a desktop
installation. Both expose the same commands, JSON responses and exit codes.
The desktop launcher `blushift --headless` starts the service, equivalent to
`blushift-cli serve`. Use the companion `blushift-cli` executable to control
that running service or to manage files directly.

```text
serve [--config PATH] [--bind local|lan|public] [--port N] [--web-dir DIR] [--no-daemon] [--once] [--max-cycles N] [--dry-run] [--json]
daemon [--config PATH] [--once] [--max-cycles N] [--dry-run] [--bind ...] [--port N] [--no-webui] [--json] [--log-file PATH] [--verbose]
drives [--json]
history [--json]
history check (--job ID | --query JSON_PATH|-) [--json]
history forget --job ID [--dry-run] [--json]
history write-nfos --job ID --entries JSON_PATH|- [--dry-run] [--json]
automation status [--port N] [--json]
automation settings [--port N] [--json]
automation configure --patch JSON_PATH|- [--revision ID] [--port N] [--dry-run] [--json]
automation run --drive DRIVE [--port N] [--json]
automation cancel (--drive DRIVE | --all) [--port N] [--json]
automation policy --key KEY --mode inherit|observe|backup|smart|review [--revision ID] [--port N] [--dry-run] [--json]
automation resolve --review ID (--title ID ... | --skip) [--port N] [--json]
episodes search --provider bangumi|tmdb --keyword TEXT [--type anime|movie] [--year YYYY] [--language TAG] [--api-key-env NAME] [--json]
episodes seasons --id ID [--language TAG] [--api-key-env NAME] [--json]
episodes list --provider bangumi|tmdb --id ID [--season N | --specials] [--language TAG] [--api-key-env NAME] [--json]
episodes match --job ID --show NAME --season N [--catalog JSON_PATH|-] [--start N] [--assign INDEX=N|skip ...] [--json]
cd probe --drive <D|/dev/sr0> [--json]
cd rip --request <JSON_PATH|-> [--dry-run] [--progress] [--timeout-seconds N] [--json]
disc probe --drive DRIVE [--timeout-seconds N] [--json]
disc titles (--drive DRIVE | --source iso:PATH|file:DIR) [--timeout-seconds N] [--json]
disc rip (--drive DRIVE | --source iso:PATH|file:DIR) (--title ID ... | --title smart | --title all | --all) --output DIR [--expect-layout KEY] [--dry-run] [--timeout-seconds N] [--json]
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
chapter review (--source PATH [--mpls ID] | --job ID --file-index N) [--image PATH [--page-start N] ...] [--engine auto|windows|paddle|manual] [--language TAG] [--order ORDER] [--split-dir DIR [--cut N ...]] [--json]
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
  request tray actions. A dry run checks the request structure. It leaves the drive and tools idle.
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

### From a title list to episode files

The examples below use a POSIX shell, `jq` and the standalone Linux command. Substitute
`blushift-cli` on a desktop. Use an absolute path for each source and output.
Run the commands on the machine that owns the files and the rip history.

```sh
b=blushift-linux-headless
src=file:/input/series
"$b" disc titles --source "$src" --json > titles.json
jq '.guide | {edition, matches, recommendedIds, needsReview}' titles.json
key=$(jq -er '.guide.layoutKey' titles.json)
"$b" disc rip --source "$src" --expect-layout "$key" --title smart --output /output/disc1 --dry-run --json
```

Use `--drive /dev/sr0` for a physical drive or `--source iso:/input/show.iso`
for an image. Review the list before removing `--dry-run`. A changed layout
stops the job. For a manual selection, replace `--title smart` with the
confirmed IDs, for example `--title 2 --title 4`. A successful rip returns
`result.job_id`. A successful split returns `jobId`. Both appear as `jobId`
in `history --json`.

```sh
"$b" history --json
job=bd-42
"$b" history check --job "$job" --json
"$b" chapter review --job "$job" --file-index 0 --split-dir /output/episodes --json > review.json
jq '.draft, .warnings, .split.suggestedCuts' review.json
jq -e '.split.plan' review.json > split.json &&
  "$b" split --plan split.json --dry-run --json
```

Replace the sample job ID with your own. File indices start at zero. Review
keeps embedded names and only fills blank slots. It works without screenshots.
Use `chapter review` with `--cut 3 --cut 5` to start two new segments at chapters 3 and 5.
Chapter numbers start at one. Times come from the file. A null `split.plan`
means you need a split directory or explicit cuts. Inspect the plan and run
`split` again without `--dry-run` to export the files.

For a split with embedded FLAC, install `mkvtoolnix` and `flac` on the server. Run
`tools --json` to check discovery. If needed, pass `--mkvmerge /path/to/mkvmerge`
and `--flac /path/to/flac` to `split`. The extractor must be next to `mkvmerge`.
The preview lists `requiredTools`, `missingTools`, `flacTrackIds` and `subtitleTrackIds`.
It does not run any tools. When the actual video cut differs from the requested
time, Blushift uses the video boundary for audio samples and subtitle timing.
See [MKV splitting](../docs/COMMAND-CONTRACT.md#splitting-an-mkv).

### Manual cuts and TrueHD

For time-based cuts, use `split` directly. You can first check the duration
and track IDs even when the MKV has no chapters.

```sh
"$b" chapter scan --source live.mkv --for-split --json
"$b" split --mkv live.mkv --output-dir songs \
  --cut 00:05:19.166666666 --cut 620.375 --dry-run --json
```

In `split`, each `--cut` is a time in seconds or `HH:MM:SS`, with up to nine
decimal places. In `chapter review`, each `--cut` is a chapter number.
Pass times in increasing order, strictly inside the file. The direct form
accepts relative paths and creates `part-001.mkv`, `part-002.mkv` and so on
without overwriting existing files. Review the preview and remove `--dry-run`
to export. Use `--plan` for custom names, gaps or joined ranges.

Video cuts follow keyframes. TrueHD pre-roll is on by default, even for
older plans that omit `trueHdPreroll`. When a track starts between sync
points, Blushift copies the original packets needed to decode the first
beat, marks them for discard and verifies the result. This keeps any Atmos
data intact and adds one remux on affected outputs. No extra codec or
secondary audio track is needed. Files without TrueHD need no pre-roll.

To extract and rejoin the original packets without overlap, pass
`--no-truehd-preroll` or set `"trueHdPreroll": false` in the plan. Playback
of a single file may then start at the next audio sync point. To override
a disabled plan, use `--truehd-preroll`. Both forms of `split` accept these
flags. Specify only one per command.

- **mpv** can open the MKV directly. **VLC** users should open the
  `.m3u8` beside the MKVs or the per-file `.m3u` from the WebUI. Keep the
  local playlist and MKVs together. Ignore the playlist if you use mpv.
- `outputs[].trueHdLeadNs` reports the common timeline shift.
  `outputs[].vlcStartNs` gives the VLC seek target. Both use nanoseconds.
  `vlcPlaylistPath` gives the local playlist path when one was written.
  The WebUI can recover the start from the MKV alone.
- Players that ignore the markers may play a brief overlap. Only file
  starts are protected. Test HDMI passthrough with your own player and
  receiver.

### Episode lookup and corrections

The three lookup commands contact the selected provider. Matching runs locally. Use `episodes search`
with the show name. For Bangumi, pick an anime or live-action result and add
`--specials` to `episodes list` for specials. For TMDB, use `episodes seasons`
to find the season number. Season 0 holds specials. TMDB can use its saved
configuration or an environment variable named by `--api-key-env`. Keep API
keys out of command arguments. Check `warningCount` and the episode list
before matching. Bangumi returns at most 200 episodes per request sequence.

```sh
"$b" episodes search --provider tmdb --keyword "Cowboy Bebop" --json
"$b" episodes seasons --id 30991 --json
"$b" episodes list --provider tmdb --id 30991 --season 1 --json > season.json
job=split-42
"$b" episodes match --job "$job" --season 1 --show "Cowboy Bebop" --start 17 --catalog season.json --json > draft.json
jq '.entries, .unmatched, .skipped' draft.json
jq -e 'select(.complete) | .entries' draft.json > entries.json &&
  "$b" history write-nfos --job "$job" --entries entries.json --dry-run --json
```

Use the split job ID for exported episodes. `--start 17` assigns the first
file to episode 17. Missing or changed files leave a gap. For a rip with
verified single-episode disc matches, omit `--start`. You can omit `--catalog`
as well to use the offline names. To correct a match against a season list,
add `--assign 0=18 --assign 1=skip`. This maps file 0 to episode 18, skips
file 1 and leaves other file numbers in place. Duplicate or missing numbers
appear in `unmatched`. You can edit the title in `entries.json` before
previewing again. Run `history write-nfos` without `--dry-run` only after
checking the paths. Existing sidecars are preserved. `history forget`
removes a receipt and keeps the files.

### Control a running instance

The `automation` commands contact the WebUI listener on `127.0.0.1`.
Run them as the same user, in the same network namespace and with the same
data directory as the server. They read its token locally and support
`--port` if the running instance uses a different port. No second watcher
starts. A one-shot run or `daemon --no-webui` has no listener.

```sh
"$b" drives --json
"$b" automation status --json
rev=$("$b" automation settings --json | jq -er '.settingsRevision')
"$b" automation policy --key slot:sr0 --mode review --revision "$rev" --dry-run --json
printf '%s\n' '{"maxConcurrent":2}' | "$b" automation configure --patch - --dry-run --json
```

Use the drive's reported `policyKey`. `inherit` removes only that override.
A change to global settings can cancel pending work. Review `reviews[]` in
`automation status` before using `automation resolve --review ID --title 2`
or `--skip`. A submitted choice is queued for another disc check. Check status
again for the actual outcome. `automation run` starts a manual request even
with automatic jobs switched off. Prefer `automation cancel --drive DRIVE` for one drive.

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
