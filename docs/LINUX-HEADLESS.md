# Blushift on a Linux server

The [standalone binary](LINUX-BUILD.md) serves the same React interface used on the desktop. It embeds the frontend at build time. The server does not need GTK, WebKit, a graphical login or a desktop credential service. External tools and access to the optical drive are still required for disc jobs.

The server sends precompressed JavaScript and CSS when the browser accepts gzip. It also supports clients that need the original files. The HTML shell, API responses and media streams use their normal representations.

For a Linux x64 NAS, the [Docker guide](DOCKER.md) covers an isolated Compose setup, persistent volumes and optional drive access.

## First sign-in

Start the service under the account that owns the output directory and has access to the drive. This example starts the interface without automatic ripping.

```sh
blushift-linux-headless serve --bind local --port 17890 --no-daemon
```

1. Wait for the startup message. It reports the listening address, the actual port and the location of `webui-settings.json`. With `--json`, startup messages go to stderr. The final JSON report includes `webui.url`, `webui.port` and `webui.tokenPath`. The compatibility field `webui.tokenHint` is null. No part of the token appears in startup messages.
2. On the server, open `http://127.0.0.1:17890/`. To connect from another computer, run the following command on that computer and then open the same address there. Replace `user@nas` with the SSH login for your server.
3. Sign in with the `token` field from the indicated file. Keep the file private. The token grants access to the service.

```sh
ssh -N -L 17890:127.0.0.1:17890 user@nas
```

If the local port is busy, change the first port in the SSH command and open the new local address. If the server port changes, update the second port. Changing the browser address also changes which saved model settings are available.

The normal data directory is `$XDG_DATA_HOME/Blushift` or `$HOME/.local/share/Blushift`. Check the reported path for portable layouts. Persist this directory across service restarts and container upgrades.

## Network access

`--bind local` listens on loopback. Both `lan` and `public` listen on all IPv4 interfaces. Neither adds TLS. Do not expose plain HTTP on an untrusted network.

For a reverse proxy, terminate HTTPS on the same host, connect upstream over loopback, and preserve the original Host and Origin, including any nonstandard port. For a non-loopback hostname, use `--bind lan` and block direct access to the upstream port at the firewall. A forwarded-protocol header alone does not enable model calls.

## Model settings

Open **Chapter / Track Naming → OCR Settings → AI vision model**. Choose a provider and protocol, then select **Get models** or enter a model ID. Choose a model that accepts images.

- **Save key** stores ciphertext under `webui-model-keys/` next to the settings file. The browser keeps the provider, model and a random reference. Reopen the same address in the same browser after a restart. No key is returned to the page.
- To replace a key, enter the new value and confirm the replacement. Remove the key before clearing site data if you also want to delete the server copy. A new browser, origin or login token requires setting it up again. The desktop and CLI use separate credentials.
- DeepSeek, OpenAI and Anthropic have built-in endpoints. To allow a custom provider, set `BLUSHIFT_WEBUI_AI_BASE_URLS` on the **server** to a comma-separated list of exact API roots. For example, use `https://gateway.example.com/v1`. Only loopback endpoints may use HTTP.
- To recognize a menu, place a PNG, JPEG or WebP in the server's `cache/chapter-menu/` directory. Enter its absolute server path, load the preview and request recognition. A changed file requires a fresh preview. A model request can incur charges.

Authenticated local connections, SSH forwarding and same-host HTTPS proxies support these controls. Direct LAN HTTP, remote proxies and dry runs do not. See [menu recognition](CHAPTER-OCR.md#webui) for details.

## Automatic jobs

`serve` and `daemon` normally start the web listener. Use `serve --no-daemon` for the WebUI alone or `daemon --no-webui` for background jobs alone. The automation settings determine whether inserted discs are processed. **Manual mode** means the current process cannot start jobs on insertion. You can still prepare settings for a later launch. The page distinguishes a disabled trigger from an unavailable drive watcher.

Validate the configuration before enabling automatic ripping. Substitute a path on the server.

```sh
blushift-linux-headless config validate --file /srv/blushift/config.json --json
blushift-linux-headless daemon --config /srv/blushift/config.json --once --dry-run --json
```

The second command checks available drives without writing output, ejecting discs or starting the WebUI. Removing `--dry-run` allows eligible jobs to start. Check output paths, free space and tray actions first. Review each result in `results` when more than one drive is present.

### Drives, review and recovery

Enable automatic jobs and the desired disc types first. A drive can follow the global settings, identify a disc only, back up the entire video disc, save MKV titles using smart selection, or ask you every time. Keep the server running with the WebUI if you want to answer a pending request. A waiting drive releases its worker slot and keeps the disc in the tray. Confirmation queues a fresh check and does not start writing until the device and title layout have been verified.

In a one-shot run, a disc that needs a decision produces a `skipped` result with `HEADLESS_REVIEW_REQUIRED`. No interactive request survives the process. For existing outputs, use **Rip history** or `blushift-linux-headless history --json`. Persist the data directory and keep media mounted at the same paths after a restart. See [disc matching and recovery](DISC-GUIDE.md) for limits and examples.

### Terminal controls

Run `blushift-linux-headless automation status --json` as the user who started the server. Use `--port N` if the listener started with a port override. Read `settingsRevision` with `automation settings` before changing a rule. The CLI obtains the token from the current user's local WebUI settings. Keep that file private.

Use `automation policy` with the exact `policyKey` from `drives --json`. Use `automation resolve --review ID --title 2` for a confirmed title, or `--skip` to dismiss the request. Wait for the new status after submission. See [examples and limits](../linux-headless/README.md#control-a-running-instance). History, chapter review and local episode matching work after the service has stopped.

## Troubleshooting

- **No interface** — check the reported port, the bind mode and whether the frontend was built before compiling Rust. Rebuild after changing `app/dist`.
- **Drive not listed** — check `drives --json` and device permissions for the service account. A service may see different devices and paths than an interactive shell.
- **Missing tools** — run `tools --json` under the same account. Check the service's PATH and the [dependency guide](DEPENDENCIES.md).
- **Unavailable commands** — check `capabilities --json` and the WebUI host capabilities. The browser cannot start the local desktop player or run PlayStation backup commands.

See the [CLI reference](../linux-headless/README.md) for commands, JSON output and exit codes.
