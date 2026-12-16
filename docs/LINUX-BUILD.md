# Building Blushift on Linux

Run the following commands from the repository root. Use stable Rust with Cargo, Node.js 22.18 or later in the 22.x line, npm and a C toolchain. The commands below target Ubuntu 24.04 on x86-64.

## Embedded WebUI and standalone server

```sh
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libssl-dev
(cd app && npm ci && npm run build)
cargo build --locked --release --manifest-path linux-headless/Cargo.toml
./linux-headless/target/release/blushift-linux-headless --version
```

The server embeds `app/dist` at compile time. Build the frontend first, including on a headless host. With a custom `CARGO_TARGET_DIR`, look for the executable in that directory's `release` subdirectory.

[Start the WebUI and sign in](LINUX-HEADLESS.md) or use the [CLI](../linux-headless/README.md). GTK and WebKit are unnecessary for this binary.

## Desktop app and CLI

Install the [Tauri 2 prerequisites](https://v2.tauri.app/start/prerequisites/) in addition to the build tools above.

```sh
sudo apt-get install -y libwebkit2gtk-4.1-dev libxdo-dev libayatana-appindicator3-dev librsvg2-dev curl wget file
(cd app && npm ci && npm run tauri build -- --no-bundle)
cargo build --locked --release --manifest-path app/src-tauri/Cargo.toml --bin blushift-cli
```

The default output directory is `app/src-tauri/target/release/`. For a development session, use `npm run tauri dev` from `app/`. Without `DISPLAY` or `WAYLAND_DISPLAY`, the desktop executable starts in headless mode. The desktop key store requires an available Secret Service session for saved model keys.

## Optional musl build

Build the frontend as above, install a musl C compiler and run Cargo from the crate directory so it reads [the target configuration](../linux-headless/.cargo/config.toml). The static non-PIE setting applies only to this target.

```sh
sudo apt-get install -y musl-tools
rustup target add x86_64-unknown-linux-musl
(cd linux-headless && cargo build --locked --release --target x86_64-unknown-linux-musl)
```

The C and assembly dependencies require a working cross toolchain. Check the resulting executable and the external tools separately on the intended host.

## Checks

After installing the desktop dependencies and building the frontend, run the [Linux check script](../scripts/check-linux.sh).

```sh
bash scripts/check-linux.sh ci
```

The script covers the Rust core, engine, standalone server, CLI, desktop shell and frontend tests. `platform` and `full` run the corresponding subsets. The loopback tests start a local WebUI with isolated settings. A passing build does not verify physical BD, UHD, DVD or CD reads, drive controls, eject or GUI playback.

For a server-only change you can also run `cargo test --locked --manifest-path linux-headless/Cargo.toml`. A missing frontend prevents the live WebUI tests from exercising the complete interface.
