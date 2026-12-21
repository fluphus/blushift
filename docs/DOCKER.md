# Blushift on a Linux x64 NAS

The image runs the [standalone server and CLI](../linux-headless/README.md). It embeds the WebUI, starts with automatic disc jobs disabled and works without a drive. Use a Linux x86-64 host with Docker Engine, BuildKit and Docker Compose v2 or later. ARM NAS devices and USB passthrough through a VM are outside this setup.

## Start and sign in

Run these commands in the repository root. The first build downloads the base images, packages and locked dependencies. No Rust, Node.js or desktop session is needed on the host.

```sh
docker compose config --quiet
docker compose up -d --build
docker compose ps
docker compose logs --tail=30 blushift
```

Open **http://127.0.0.1:17890/** on the NAS. From another computer, run this command there, leave it running and open the same address in your browser.

```sh
ssh -N -L 127.0.0.1:17890:127.0.0.1:17890 user@nas
```

Sign in with the `token` field in **`/config/Blushift/webui-settings.json`** inside the container. The startup log gives the path and listening port. Linux paths are case-sensitive. The CLI's `paths --json` reports `/config/blushift` for core data, while the WebUI uses an uppercase `B`.

With a named volume, view the file from a private, unrecorded NAS terminal using a local pager. Press `q` to close it. Keep the token out of URLs, Compose files, command arguments and support logs.

```sh
if [ -t 1 ]; then
  docker compose exec -T blushift cat /config/Blushift/webui-settings.json | less
fi
```

The default command is `serve --bind lan --port 17890 --no-daemon`. Docker needs the listener on the container interface. Compose publishes it only on the NAS loopback address. Addresses in the startup log belong to the container. Keep untrusted containers off the project network and use a current Docker Engine (28+ fixes older localhost publishing behavior). The listener speaks plain HTTP. Use SSH for remote access.

The health check requests the embedded page without credentials. A healthy service does not guarantee a usable drive or external tools. The authenticated API still requires a bearer token. WebUI model credentials require a loopback TCP peer. Docker's bridge can make even an SSH-forwarded connection appear remote to the server. Use the [native Linux server](LINUX-HEADLESS.md) if these controls are unavailable.

## Keep configuration and output

The process runs as UID/GID `10001:10001` with a read-only root filesystem, no Linux capabilities and temporary space in `/tmp`. Compose keeps up to three 10 MB container log files and creates two named volumes.

| Container path | Contents |
| --- | --- |
| `/config` | Home and XDG data root. Back up the entire private volume, including `Blushift/webui-settings.json`, `Blushift/headless-settings.json`, managed tools, caches and any saved model credentials. |
| `/output` | Writable working directory. Select `/output` or a subdirectory as the destination in the WebUI or CLI. |

To use existing NAS shares, create the directories first and grant the service UID access. Use mode `0700` for its private configuration directory. Save this example as `compose.override.yaml` next to `compose.yaml` before first startup. Replace the three host paths. A missing directory will stop startup.

```yaml
services:
  blushift:
    volumes:
      - type: bind
        source: /srv/blushift/config
        target: /config
        bind: { create_host_path: false }
      - type: bind
        source: /srv/media/exports
        target: /output
        bind: { create_host_path: false }
      - type: bind
        source: /srv/media/sources
        target: /input
        read_only: true
        bind: { create_host_path: false }
```

Use absolute **container paths** such as `/input/movie.mkv`. An empty bind mount hides the old volume. Stop the service and copy the existing data privately before changing mounts. Keep the same Compose project name across upgrades so Docker selects the same named volumes. `docker compose down` preserves them. Adding `-v` deletes them.

If the service keeps restarting, check `docker compose logs --tail=30 blushift`.

- `WEBUI_SETTINGS_UNAVAILABLE` means the service cannot read or save its settings. Check the mount, ownership and NAS ACLs. UID 10001 needs to create and rename files in the parent directory.
- `WEBUI_SETTINGS_CORRUPT` leaves the original file in place. Stop the service and repair the JSON privately or restore a trusted backup.

## Run the CLI

```sh
docker compose exec -T blushift blushift-linux-headless paths --json
docker compose exec -T blushift blushift-linux-headless tools --json
docker compose exec -T blushift blushift-linux-headless capabilities --json
docker compose exec -T blushift blushift-linux-headless automation status --json
docker compose exec -T blushift blushift-linux-headless history --json
docker compose run --rm --no-deps blushift --version
```

Use [automation commands](../linux-headless/README.md#control-a-running-instance) inside the running container with `docker compose exec -T`. They use the server's own loopback interface and data directory. The image entrypoint accepts CLI arguments directly. Use `exec` for the running service or `run --rm` for a one-off command. Separate containers have separate drive locks. Avoid two jobs on the same drive or output path.

To enable automatic processing, first review the [automation settings and dry run](LINUX-HEADLESS.md#automatic-jobs), including output paths, free space and eject actions. Remove `--no-daemon` by overriding the full Compose `command` with `["serve", "--bind", "lan", "--port", "17890"]`. The automation settings must also enable jobs. If the page shows **Manual mode**, saved preferences alone cannot trigger insertions. Check the Compose command, recreate the service and refresh the status.

## Optional optical drive

The default service maps no devices. On the NAS, identify the optical drive and its numeric group. The [drive override](../docker/compose.drive.yaml) maps just that node with read/write access for drive commands and adds its group. Replace `/dev/sr0` with the correct device. If using NAS shares, insert `-f compose.override.yaml` before `-f docker/compose.drive.yaml` in both commands below.

```sh
export BLUSHIFT_DRIVE=/dev/sr0
export BLUSHIFT_DRIVE_GID="$(stat -c '%g' "$BLUSHIFT_DRIVE")"
docker compose -f compose.yaml -f docker/compose.drive.yaml config --quiet
docker compose -f compose.yaml -f docker/compose.drive.yaml up -d
docker compose exec -T blushift blushift-linux-headless drives --json
```

Use the same environment and file list each time you recreate the service. Explicit `-f` arguments disable automatic loading of `compose.override.yaml`. Confirm node names and permissions again after reconnecting a USB drive.

Some external tools also need the corresponding SCSI generic node. Identify it under `/sys/class/block/sr0/device/scsi_generic/` on the host and map **only that matching node**, for example `/dev/sg3:/dev/sg3:rw`, in an additional `devices` entry. Add its numeric group to `group_add` if different. Do not mount all of `/dev`, enable privileged mode or disable the host security policy. A drive visible through sysfs may still lack device access. Kernel, NAS and rootless Docker restrictions may prevent some SCSI commands. Test on the intended host before relying on physical reads or tray control.

## Included tools and limits

| Feature | Availability |
| --- | --- |
| MKV split and chapter edits | Debian MKVToolNix CLI (`mkvmerge`, `mkvpropedit`, `mkvextract`) and `flac` for lossless audio cuts. Leave room for temporary files in the output mount. |
| Audio CD | Debian `cyanrip`, `flac` and `metaflac`. Verify the drive offset before ripping. |
| Video disc extraction and backup | Install [MakeMKV for Linux](https://www.makemkv.com/forum/viewtopic.php?f=3&t=224) separately under its license. Provide `makemkvcon` on the container PATH with its matching libraries in a private derived image. A host installation is invisible to the container. Verify discovery with `tools --json`. |
| Local OCR and game backups | PaddleOCR models and redumper are optional downloads. See [OCR](CHAPTER-OCR.md), [PS1 / PS2](PS-DISC-WORKFLOW.md) and [PS3](PS3-WORKFLOW.md). Game backup commands run through the CLI. |

There is no desktop player, Windows OCR or desktop keyring. The image contains no MakeMKV registration data or KEYDB. See [dependencies and redistribution terms](DEPENDENCIES.md) before sharing a build.

## Build elsewhere or upgrade

The Dockerfile pins the base image digests and uses `npm ci` and `cargo build --locked`. Debian packages follow the current Trixie repositories for security updates. Refresh the pinned digests separately when updating the toolchain or base OS. On a memory-constrained builder, use `docker compose build --build-arg CARGO_BUILD_JOBS=1` followed by `docker compose up -d --no-build`.

For a low-power NAS, build on another Linux x64 machine and transfer the image archive and Compose files privately.

```sh
# Build machine, from the repository root
docker compose build
docker image save -o blushift-linux-amd64.tar blushift:local

# NAS, from the directory containing compose.yaml
docker image load -i blushift-linux-amd64.tar
docker compose up -d --no-build
```

For a source upgrade, finish active jobs, back up both volumes, update the source, run `docker compose build --no-cache` and then `docker compose up -d --no-build`. Check `docker compose ps` and the startup log again.
