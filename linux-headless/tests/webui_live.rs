#![cfg(unix)]
//! LIVE loopback WebUI integration test for the unified Linux headless server.
//!
//! The test runs in a child process with a hermetic `HOME` / XDG tree so the
//! real user Blushift settings directory is never read or written. Inside the
//! child it calls the production seam directly:
//!
//! ```text
//! EngineRuntime::new()
//!   + webui::start_with_override(rt, Some(BindMode::Local), Some(port), None)
//! ```
//!
//! and then speaks HTTP/1.1 over a real loopback TCP socket (no test HTTP
//! dependency, no mocking of the server). This proves, without Tauri:
//!
//! - `GET /` serves the **embedded React `app/dist`** with the injected
//!   `/__webui/bridge.js` browser bridge;
//! - `GET /__webui/bridge.js` serves the bridge;
//! - `GET /api/v1/health` authenticates with the Bearer token and reports
//!   `{ ok: true, mode: "webui" }`;
//! - `POST /api/v1/ipc` (`app_info`) works, and (`host_capabilities`) reports
//!   `host: "webui"` with **`archive_list.available == false`** — proving
//!   Archive is quarantined out of the headless host;
//! - `GET /api/v1/archive` returns **HTTP 501 `archive_disabled`**;
//! - `EventBus` -> `GET /api/v1/events?after=0` delivers a whitelisted event in
//!   real time and drops a non-whitelisted one.
//!
//! If `app/dist` was not embedded at compile time, the test prints an explicit
//! SKIP instead of pretending the UI was verified. Hardware note: this is a
//! loopback server test only; it does not read discs or verify physical BD/UHD
//! Linux support.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use blushift_engine::EngineRuntime;
use blushift_engine::webui::{self, BindMode};

/// Marker set for the child process (prevents recursive spawning).
const CHILD_ENV: &str = "BLUSHIFT_LINUX_HEADLESS_WEBUI_CHILD";
/// Exact libtest name of this test (integration test crate root, no module).
const TEST_NAME: &str = "webui_live_embedded_shell_health_archive_and_events";
/// Child prints this after every assertion succeeds.
const CHILD_OK: &str = "BLUSHIFT_WEBUI_LIVE_CHILD_OK";

#[test]
fn webui_live_embedded_shell_health_archive_and_events() {
    if std::env::var_os(CHILD_ENV).is_some() {
        live_checks();
        println!("{CHILD_OK}");
        return;
    }

    // Hermetic child: HOME/XDG_* all point inside the test temp tree, so
    // `webui-settings.json` (and the generated token) never touch a real user
    // data directory. `std::env::set_var` is unnecessary (and unsafe in
    // edition 2024); command-scoped environment is enough.
    let root = temp_root("webui-live");
    for dir in ["home", "data", "config", "cache", "state", "runtime", "tmp"] {
        std::fs::create_dir_all(root.join(dir)).expect("create hermetic XDG dir");
    }
    let exe = std::env::current_exe().expect("current test executable");
    let output = Command::new(exe)
        .arg("--exact")
        .arg(TEST_NAME)
        .arg("--nocapture")
        .env(CHILD_ENV, "1")
        .env_remove("BLUSHIFT_WEBUI_AI_BASE_URLS")
        .env("HOME", root.join("home"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env("TMPDIR", root.join("tmp"))
        .output()
        .expect("spawn live WebUI child test");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "live WebUI child failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status.code()
    );
    assert!(
        stdout.contains(CHILD_OK),
        "live WebUI child did not reach the completion marker\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("1 passed") && !stdout.contains("0 passed"),
        "expected exactly one live WebUI test to run\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

fn live_checks() {
    if !blushift_engine::embedded_dist::has_assets() {
        let message = "live WebUI requires the compile-time embedded app/dist; run \
                       `(cd app && npm ci && npm run build)` and rebuild the test";
        if std::env::var_os("BLUSHIFT_REQUIRE_WEBUI_ASSETS").is_some() {
            panic!("{message}");
        }
        eprintln!("SKIP live WebUI: {message}");
        return;
    }

    // `start_with_override` enforces the WebUI 1024..=65535 port range (port 0 is
    // rejected), and `ServerHandle::start` (which supports port 0) is crate-private.
    // Reserve a free high loopback port through the same public production seam.
    let port = free_loopback_port();
    let runtime = EngineRuntime::new();
    let status = webui::start_with_override(
        Arc::clone(&runtime),
        Some(BindMode::Local),
        Some(port),
        None,
    )
    .expect("start unified WebUI on loopback");
    assert!(status.running, "WebUI status must report running");
    assert_eq!(status.port, port, "WebUI must bind the requested port");
    assert_eq!(status.bind_mode, "local");
    assert!(status.url.is_some(), "WebUI status must expose a URL");

    let token = read_generated_token();
    assert_eq!(token.len(), 32, "WebUI token must be 32 hex chars");
    assert!(token.chars().all(|ch| ch.is_ascii_hexdigit()));

    // ── Embedded React shell + injected browser bridge ─────────────────────
    let shell = http(port, "GET", "/", None, None);
    assert_eq!(shell.status, 200, "GET / must return HTTP 200");
    assert!(
        shell.content_type.starts_with("text/html"),
        "GET / content type: {}",
        shell.content_type
    );
    let html = String::from_utf8_lossy(&shell.body);
    assert!(
        html.contains("/__webui/bridge.js"),
        "embedded index.html must include the injected bridge script:\n{html}"
    );
    assert!(
        html.contains("data-blushift-webui=\"bridge\""),
        "bridge injection marker missing:\n{html}"
    );
    assert!(
        html.contains("<div id=\"root\"></div>") || html.contains("id=\"root\""),
        "embedded React shell must keep its root mount point:\n{html}"
    );

    let bridge = http(port, "GET", "/__webui/bridge.js", None, None);
    assert_eq!(bridge.status, 200, "GET /__webui/bridge.js must return 200");
    assert!(
        bridge.content_type.contains("javascript"),
        "bridge content type: {}",
        bridge.content_type
    );
    let bridge_js = String::from_utf8_lossy(&bridge.body);
    assert!(
        bridge_js.contains("__BLUSHIFT_WEBUI__"),
        "bridge JS is not the Blushift browser bridge"
    );

    // ── Health (Bearer auth) ───────────────────────────────────────────────
    let unauthorized = http(port, "GET", "/api/v1/health", None, None);
    assert_eq!(
        unauthorized.status, 401,
        "health must require the Bearer token"
    );

    let health = http(port, "GET", "/api/v1/health", Some(&token), None);
    assert_eq!(health.status, 200, "GET /api/v1/health must return 200");
    let health_json = json_body(&health);
    assert_eq!(health_json["ok"], true);
    assert_eq!(health_json["mode"], "webui");
    assert_eq!(health_json["platform"], std::env::consts::OS);

    // ── IPC: host capabilities + app info ──────────────────────────────────
    let caps = ipc(port, &token, "host_capabilities", json!({}));
    assert_eq!(caps.status, 200, "host_capabilities IPC must return 200");
    let caps_json = json_body(&caps);
    assert_eq!(caps_json["ok"], true);
    assert_eq!(caps_json["data"]["host"], "webui");
    assert_eq!(
        caps_json["data"]["commands"]["archive_list"]["available"], false,
        "headless host must report archive_list as unavailable: {caps_json}"
    );

    for (command, mutating) in [
        ("capture_history_list", false),
        ("capture_history_check", false),
        ("capture_history_forget", true),
        ("capture_history_write_nfos", true),
        ("headless_resolve_review", true),
    ] {
        let capability = &caps_json["data"]["commands"][command];
        assert_eq!(capability["available"], true, "{command}");
        assert_eq!(capability["mutating"], mutating, "{command}");
        assert_eq!(ipc(port, "invalid", command, json!({})).status, 401);
    }
    check_history_and_policies(port, &token);

    // WebUI uses an independent, browser-bound vault. These calls never
    // contact a model provider and do not require a desktop keyring.
    for command in [
        "chapter_ai_save_key",
        "chapter_ai_forget_key",
        "chapter_ai_models",
        "chapter_ai_ocr",
    ] {
        assert_eq!(caps_json["data"]["commands"][command]["available"], true);
        assert_eq!(caps_json["data"]["commands"][command]["mutating"], true);
        assert_eq!(ipc(port, "invalid", command, json!({})).status, 401);
    }
    let model = json!({"protocol": "chat", "baseUrl": "https://api.openai.com/v1"});
    let mut inline = model.clone();
    let sample = "isolated-vision-test";
    inline["apiKey"] = json!(sample);
    let saved = ipc(
        port,
        &token,
        "chapter_ai_save_key",
        json!({"provider": inline}),
    );
    assert_eq!(saved.status, 200);
    assert!(!String::from_utf8_lossy(&saved.body).contains(sample));
    let saved_json = json_body(&saved);
    assert_eq!(saved_json["ok"], true, "{}", saved_json["error"]["code"]);
    let reference = saved_json["data"]
        .as_str()
        .expect("key reference")
        .to_owned();
    assert_eq!(reference.len(), 64);
    let mismatched = ipc(
        port,
        &token,
        "chapter_ai_models",
        json!({
            "provider": {"protocol":"responses", "baseUrl":"https://api.openai.com/v1"},
            "keyRef":reference
        }),
    );
    assert_eq!(
        json_body(&mismatched)["error"]["code"],
        "ocr_ai_key_missing"
    );
    let denied = ipc(
        port,
        &token,
        "chapter_ai_models",
        json!({
            "provider": {"protocol":"chat", "baseUrl":"https://unconfigured.invalid", "apiKey":sample}
        }),
    );
    assert_eq!(json_body(&denied)["error"]["code"], "ocr_ai_web_provider");
    assert!(!String::from_utf8_lossy(&denied.body).contains(sample));
    let removed = ipc(
        port,
        &token,
        "chapter_ai_forget_key",
        json!({"provider":model, "keyRef":reference}),
    );
    assert_eq!(json_body(&removed)["ok"], true);
    let missing = ipc(
        port,
        &token,
        "chapter_ai_models",
        json!({"provider":model, "keyRef":reference}),
    );
    assert_eq!(json_body(&missing)["error"]["code"], "ocr_ai_key_missing");

    let app_info = ipc(port, &token, "app_info", json!({}));
    assert_eq!(app_info.status, 200, "app_info IPC must return 200");
    let app_info_json = json_body(&app_info);
    assert_eq!(app_info_json["ok"], true);
    assert_eq!(app_info_json["data"]["name"], "Blushift");
    assert!(
        app_info_json["data"]["version"]
            .as_str()
            .is_some_and(|version| !version.is_empty()),
        "app_info must report a version: {app_info_json}"
    );

    // ── Archive is quarantined out of headless ─────────────────────────────
    let archive = http(port, "GET", "/api/v1/archive", Some(&token), None);
    assert_eq!(
        archive.status, 501,
        "GET /api/v1/archive must be HTTP 501 without an Archive hook"
    );
    let archive_json = json_body(&archive);
    assert_eq!(archive_json["ok"], false);
    assert_eq!(archive_json["error"]["code"], "archive_disabled");

    // ── EventBus -> HTTP event bridge (no Tauri, real time) ────────────────
    runtime.emit_value(
        "bdrip://event",
        &json!({ "stage": "live-loopback", "title": "Wave E3-B" }),
    );
    runtime.emit_value(
        "not-whitelisted://event",
        &json!({ "must": "be dropped by the WebUI event whitelist" }),
    );
    let events = http(port, "GET", "/api/v1/events?after=0", Some(&token), None);
    assert_eq!(events.status, 200);
    let events_json = json_body(&events);
    let batch = &events_json["data"];
    let list = batch["events"].as_array().expect("events array");
    assert!(
        list.iter().any(|event| {
            event["event"] == "bdrip://event"
                && event["payload"]["stage"] == "live-loopback"
                && event["payload"]["title"] == "Wave E3-B"
        }),
        "whitelisted EventBus event was not delivered by /api/v1/events: {events_json}"
    );
    assert!(
        !list
            .iter()
            .any(|event| event["event"] == "not-whitelisted://event"),
        "non-whitelisted event must be dropped: {events_json}"
    );
    assert!(
        batch["latestSeq"].as_u64().unwrap_or(0) >= 1,
        "event cursor must advance: {events_json}"
    );

    webui::shutdown();
    println!("live WebUI loopback checks passed on 127.0.0.1:{port}");
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn check_history_and_policies(port: u16, token: &str) {
    let call = |command, args| json_body(&ipc(port, token, command, args));
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    let root = data.join("Blushift").join("capture-history");
    assert_eq!(call("capture_history_list", json!({}))["data"], json!([]));
    assert!(!root.exists());
    std::fs::create_dir_all(&root).unwrap();
    let movie = data.join("kept.mkv");
    std::fs::write(&movie, b"fixture").unwrap();
    let modified = movie
        .metadata()
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let receipt = root.join("capture-bd-42.json");
    std::fs::write(
        &receipt,
        json!({
            "version":1, "jobId":"bd-42", "finishedAt":"2026-01-02T03:04:05Z",
            "mode":"mkv", "origin":"insert", "outcome":"success", "name":"Demo",
            "destination":data, "files":[{"path":movie,"sizeBytes":7,"modifiedMs":modified,"titleId":2}], "titleIds":[2]
        })
        .to_string(),
    )
    .unwrap();
    let checked = call(
        "capture_history_check",
        json!({"query":{"kind":"job","jobId":"bd-42"}}),
    );
    assert_eq!(checked["data"]["available"], json!([true]));
    assert_eq!(checked["data"]["record"]["files"][0]["titleId"], 2);
    for (command, args) in [
        (
            "capture_history_check",
            json!({"query":{"kind":"job","jobId":"bd-42","path":movie}}),
        ),
        ("capture_history_forget", json!({"jobId":"../kept.mkv"})),
        ("headless_resolve_review", json!({"reviewId":"expired"})),
        (
            "headless_resolve_review",
            json!({"reviewId":"expired","titleIds":[3]}),
        ),
    ] {
        assert_eq!(call(command, args)["ok"], false, "{command}");
    }
    assert!(receipt.is_file());
    let write = |entry| {
        call(
            "capture_history_write_nfos",
            json!({"jobId":"bd-42","entries":[entry]}),
        )
    };
    let episode =
        json!({"fileIndex":0, "showTitle":"Series", "episode":17, "season":1, "title":"A & B"});
    let mut untrusted = episode.clone();
    untrusted["path"] = json!(movie);
    assert_eq!(write(untrusted)["ok"], false);
    assert!(!movie.with_extension("nfo").exists());
    assert_eq!(write(episode.clone())["ok"], true);
    assert_eq!(write(episode)["ok"], false);
    let xml = std::fs::read_to_string(movie.with_extension("nfo")).unwrap();
    assert!(xml.contains("<title>A &amp; B</title>") && xml.contains("<episode>17</episode>"));
    assert_eq!(
        call("capture_history_forget", json!({"jobId":"bd-42"}))["ok"],
        true
    );
    assert!(!receipt.exists());
    assert_eq!(std::fs::read(movie).unwrap(), b"fixture");

    // An older client that knows only the global settings cannot clear
    // an observe override by leaving out the new map.
    let before = call("headless_settings_get", json!({}));
    let revision = before["data"]["settingsRevision"].as_str().unwrap();
    let mut settings = before["data"]["settings"].clone();
    settings["enabled"] = json!(false);
    settings["mkvScope"] = json!("smart");
    settings["drivePolicies"] = json!({"slot:sr10":"observe"});
    let saved = call(
        "headless_settings_set",
        json!({"settings":settings,"expectedRevision":revision}),
    );
    assert_eq!(saved["ok"], true, "{saved}");
    let stale = call(
        "headless_settings_set",
        json!({"settings":before["data"]["settings"],"expectedRevision":revision}),
    );
    assert_eq!(stale["ok"], false);
    assert!(
        stale["error"]
            .to_string()
            .to_uppercase()
            .contains("HEADLESS_SETTINGS_CONFLICT")
    );
    settings.as_object_mut().unwrap().remove("drivePolicies");
    settings["mkvScope"] = json!("main");
    let legacy = call("headless_settings_set", json!({"settings":settings}));
    assert_eq!(legacy["ok"], true, "{legacy}");
    let current = call("headless_settings_get", json!({}));
    assert_eq!(current["data"]["settings"]["mkvScope"], "main");
    assert_eq!(
        current["data"]["settings"]["drivePolicies"]["slot:sr10"],
        "observe"
    );
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral loopback port");
    listener
        .local_addr()
        .expect("read ephemeral loopback address")
        .port()
}

/// Read the token persisted by `start_with_override` in the hermetic XDG tree.
fn read_generated_token() -> String {
    let env = blushift_engine::deps::env::ProbeEnv::from_process();
    let root = env
        .blushift_root()
        .expect("test child must have an XDG data root");
    let settings_path = root.join("webui-settings.json");
    let text = std::fs::read_to_string(&settings_path)
        .unwrap_or_else(|error| panic!("read WebUI settings {}: {error}", settings_path.display()));
    let settings: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!("parse WebUI settings {}: {error}", settings_path.display())
    });
    settings["token"]
        .as_str()
        .expect("WebUI settings missing token")
        .to_string()
}

fn temp_root(tag: &str) -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    // Cargo's target directory can be on a host mount without POSIX modes.
    // Use the system temporary filesystem so the real vault checks still run.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "linux-headless-{tag}-{}-{nonce}",
        std::process::id()
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .expect("create test root");
    root
}

struct HttpResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

fn json_body(response: &HttpResponse) -> Value {
    serde_json::from_slice(&response.body).unwrap_or_else(|error| {
        panic!(
            "response body is not JSON: {error}\nstatus={}\nbody={}",
            response.status,
            String::from_utf8_lossy(&response.body)
        )
    })
}

fn ipc(port: u16, token: &str, command: &str, args: Value) -> HttpResponse {
    let body = json!({ "cmd": command, "args": args }).to_string();
    http(port, "POST", "/api/v1/ipc", Some(token), Some(&body))
}

fn http(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> HttpResponse {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .unwrap_or_else(|error| panic!("connect 127.0.0.1:{port}: {error}"));
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .expect("set write timeout");

    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if method == "POST" {
        request.push_str("Content-Type: application/json\r\nX-Blushift-Confirm: true\r\n");
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");

    let mut raw_request = request.into_bytes();
    if let Some(body) = body {
        raw_request.extend_from_slice(body.as_bytes());
    }
    stream.write_all(&raw_request).expect("write HTTP request");
    let mut raw_response = Vec::new();
    stream
        .read_to_end(&mut raw_response)
        .expect("read HTTP response");
    parse_response(&raw_response)
}

fn parse_response(raw: &[u8]) -> HttpResponse {
    let Some(header_end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
        panic!(
            "HTTP response has no header terminator: {}",
            String::from_utf8_lossy(raw)
        );
    };
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid HTTP status line: {status_line}"));

    let mut content_type = String::new();
    let mut content_length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-type" => content_type = value.trim().to_string(),
            "content-length" => {
                content_length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .unwrap_or_else(|error| panic!("invalid Content-Length: {error}")),
                )
            }
            _ => {}
        }
    }

    let body = raw[header_end + 4..].to_vec();
    if let Some(content_length) = content_length {
        assert_eq!(
            body.len(),
            content_length,
            "truncated HTTP body for status {status}: declared {content_length}, got {}",
            body.len()
        );
    }
    HttpResponse {
        status,
        content_type,
        body,
    }
}
