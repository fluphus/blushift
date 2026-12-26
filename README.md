# Blushift

**English** · [简体中文](README.zh-CN.md) · [日本語](README.ja.md)

Blushift plays Blu-rays, UHD Blu-rays and DVDs, saves video to MKV, and rips audio CDs to FLAC. Use the desktop app on Windows or Linux, or connect to a Linux machine with an optical drive from your browser. A command-line interface is available for automation.

[Download Blushift for Windows or Linux](https://github.com/fluphus/blushift/releases/latest)

## Start with a disc

Select the drive in the sidebar. Blushift checks for a disc at startup and when you insert one. You can inspect the drive and firmware even with an empty tray. When several drives are working, the sidebar shows the speed and progress of each job.

| What’s on the disc | What to do |
| --- | --- |
| Movie or standalone OVA | Save the main title and choose **Whole Work** to look up the film on TMDB or the anime on Bangumi. |
| Two episodes in one title | Save the video, then open **Lossless Split**. Check the chapter boundary between episodes. For episodes 5 and 6, start at 5 and review both matches before writing metadata. |
| A concert | Keep the full performance in one file. Open **Chapter / Track Naming** to paste the set list or read names from a menu image. Reordering names leaves the chapter times intact. |
| Audio CD | Check the drive’s read offset before the first rip. Calibrate it or enter a known value, then choose a single FLAC with a CUE sheet or separate tracks. |
| PlayStation game | Back up [PS1 / PS2](docs/PS-DISC-WORKFLOW.md) or [PS3](docs/PS3-WORKFLOW.md) discs on the desktop or CLI. PS3 decryption checks the built-in key database offline by default. |

Open **Components** to check installed tools. Blushift can install MKVToolNix when you need it or use your existing copy. Video extraction requires a separate [MakeMKV](https://www.makemkv.com/) installation. Drive, firmware and disc compatibility vary, especially for UHD.

The interface follows the system or browser language. Change it under **Settings → Language**. English is the fallback.

## Choose titles and finish later

Blushift compares the title list with an [offline snapshot of TheDiscDB](docs/DISC-GUIDE.md). On a matching edition, the list can show episode numbers and distinguish individual episodes from a continuous cut. Check the selection before saving. Disc matching keeps the disc details on your machine.

After ejecting the disc, open **Rip history** to work on the saved MKV. For a concert, start with the embedded chapter names and fill gaps from the disc listing or OCR. For a continuous episode cut, check the suggested boundaries against the actual chapters. You decide when to write names or split the file. Each split has its own history entry. Match regular episodes and specials separately and add NFO files on desktop, in a writable WebUI or with the [CLI](linux-headless/README.md#episode-lookup-and-corrections).

For multiple drives, enable **Auto Backup** and choose an action on each drive. One can wait for your selection while another keeps saving. Smart MKV Backup asks you to review uncertain choices and recognized duplicates.

**Linux x64 NAS** · Run `docker compose up -d --build` from the repository root. The [Docker guide](docs/DOCKER.md) covers signing in, mounting output folders and passing through a drive. The default WebUI listens on the host at `127.0.0.1:17890`. No drives are passed through by default. Install MakeMKV separately for video extraction.

**Splitting an MKV with FLAC audio** works on desktop, in the WebUI and from the CLI. Blushift copies the video, cuts FLAC at the actual video boundaries and verifies the lossless audio. A subtitle that spans a cut continues in the next episode, including Blu-ray PGS. Use the built-in installer on Windows x64. On Linux, install `flac` and MKVToolNix with `mkvextract` on the host. The Docker image includes both. See [tools and setup](docs/DEPENDENCIES.md).

**Concerts and manual cuts.** Start with the disc or MKV chapters. In **Manual cuts**, drag a marker, use the arrow keys or enter a time. An MKV without chapters opens on a blank timeline. The [CLI](linux-headless/README.md#manual-cuts-and-truehd) accepts repeated `split --cut` times. Video cuts follow keyframes.

**Preserve the start of TrueHD audio** is on by default. When a cut falls between sync points, Blushift copies a short stretch of the original audio for the decoder, keeping any Atmos data intact. In mpv, open the MKV directly. In VLC, open the **.m3u8 playlist** beside the files or download a track’s **.m3u** from the WebUI. Players that ignore pre-roll markers may play the end of the previous track. To rejoin the original audio packets without overlap, turn the option off or use `--no-truehd-preroll`.

## Build from source

Use current stable Rust, Node.js 22.18 or later in the 22.x line, and npm. The desktop app also needs the [Tauri 2 prerequisites](https://v2.tauri.app/start/prerequisites/) for your platform. Run each example from the repository root.

**Desktop development**

```sh
cd app
npm ci
npm run tauri dev
```

**Linux server** · No graphical session or desktop keyring required. Build the frontend first so the server can embed it.

```sh
(cd app && npm ci && npm run build)
cargo build --locked --release --manifest-path linux-headless/Cargo.toml
./linux-headless/target/release/blushift-linux-headless serve --bind local --no-daemon
```

Open the address printed at startup (default `http://127.0.0.1:17890/`). Sign in with the `token` from the indicated `webui-settings.json`. For a remote server, [forward the port over SSH](docs/LINUX-HEADLESS.md). The example starts the WebUI with automatic disc jobs disabled.

## Menu recognition and privacy

Local OCR is the default. Under **OCR Settings → AI vision model**, you can choose a compatible provider, fetch its models and save a key. Only an explicit recognition request sends the current menu image and chapter count to the provider. Charges may apply.

The desktop app uses the OS credential store. The WebUI encrypts saved keys on the server and keeps a reference in the original browser. Use the same browser and address after restarting. [OCR setup and WebUI restrictions](docs/CHAPTER-OCR.md#webui)

## Documentation

[CLI reference](linux-headless/README.md) · [Linux builds](docs/LINUX-BUILD.md) · [Windows packaging](docs/PACKAGING.md) · [Dependencies](docs/DEPENDENCIES.md) · [Interface reference](docs/COMMAND-CONTRACT.md)

Use Blushift only with media you are authorized to access and copy. Blushift is licensed under [GPL-3.0-or-later](LICENSE). See [NOTICE](NOTICE) for third-party terms and source availability.
