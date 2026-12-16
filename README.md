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
