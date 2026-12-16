use super::*;

#[test]
fn providers_accept_origins_prefixes_and_complete_routes() {
    for (protocol, base, expected) in [
        (
            Protocol::Chat,
            "https://api.example.com",
            "https://api.example.com/v1",
        ),
        (
            Protocol::Responses,
            "https://api.example.com/v1/responses",
            "https://api.example.com/v1",
        ),
        (
            Protocol::Anthropic,
            "https://api.example.com/anthropic/",
            "https://api.example.com/anthropic/v1",
        ),
        (
            Protocol::Anthropic,
            "https://api.example.com/gw/v1/messages",
            "https://api.example.com/gw/v1",
        ),
        (
            Protocol::Chat,
            "http://[::1]:8080/my_proxy/chat/completions",
            "http://[::1]:8080/my_proxy",
        ),
        (
            Protocol::Chat,
            "http://127.0.0.1:8008/v1/",
            "http://127.0.0.1:8008/v1",
        ),
        (
            Protocol::Responses,
            "http://localhost:8888",
            "http://localhost:8888/v1",
        ),
    ] {
        let provider = Provider {
            protocol,
            base_url: base.into(),
            api_key: None,
        };
        assert_eq!(provider.endpoint().unwrap().root, expected);
    }
}

fn provider(protocol: Protocol, base: &str) -> Provider {
    Provider {
        protocol,
        base_url: base.into(),
        api_key: Some("mock-credential".into()),
    }
}

#[test]
fn invalid_destinations_and_header_injection_fail_before_network() {
    for url in [
        "",
        "not-an-address",
        "file:///etc",
        "http://api.example.invalid",
        "http://localhost.example",
        "http://127.0.0.1.example",
        "http://[::2]",
        "https://name@host",
        "https://host/a?token=xxx",
        "https://host/a#id",
        "https://host/../v1",
        "https://host/%2e%2e/",
        "https://host\\a",
        "https://host/a//b",
        "https://host/line\nbreak",
    ] {
        assert!(
            provider(Protocol::Chat, url).endpoint().is_err(),
            "accepted {url}"
        );
    }
    let mut p = provider(Protocol::Chat, "https://example.invalid");
    p.api_key = Some("abc\r\nx: bad".into());
    assert!(p.endpoint().is_err());
    assert!(!valid_id("x\ty"));
    assert!(!valid_id("  "));
    assert!(!valid_id(&"a".repeat(201)));
}

fn sample() -> Value {
    json!({"kind":"chapters","entries":[
        {"number":4,"title":" Finale  "},{"number":2,"title":"夜明けの空"},
        {"number":1,"title":"Blue Hour"}
    ]})
}

fn envelope(protocol: Protocol, text: &str) -> Value {
    match protocol {
        Protocol::Chat => {
            json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":text}}]})
        }
        Protocol::Responses => {
            json!({"status":"completed","output":[{"type":"reasoning"},{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]}]})
        }
        Protocol::Anthropic => {
            json!({"type":"message","role":"assistant","stop_reason":"end_turn","content":[{"type":"thinking","thinking":"not a title"},{"type":"text","text":text}]})
        }
    }
}

fn parse(protocol: Protocol, payload: Value) -> Result<MenuPage, &'static str> {
    parse_response(protocol, payload.to_string().as_bytes(), 4)
}

#[test]
fn rejects_incomplete_ambiguous_or_refused_results_even_if_text_looks_valid() {
    for (protocol, path, change) in [
        (Protocol::Chat, "/choices/0/finish_reason", json!("length")),
        (Protocol::Chat, "/choices/0/message/role", json!("user")),
        (Protocol::Responses, "/status", json!("incomplete")),
        (Protocol::Responses, "/output/1/status", json!("incomplete")),
        (
            Protocol::Responses,
            "/output/1/content/0/type",
            json!("refusal"),
        ),
        (Protocol::Anthropic, "/stop_reason", json!("max_tokens")),
        (Protocol::Anthropic, "/content/0/type", json!("tool_use")),
    ] {
        let mut reply = envelope(protocol, &sample().to_string());
        *reply.pointer_mut(path).unwrap() = change;
        assert_eq!(parse(protocol, reply).err(), Some(INVALID));
    }
    let mut reply = envelope(Protocol::Chat, &sample().to_string());
    reply["choices"][0]["message"]["refusal"] = json!("declined");
    assert!(parse(Protocol::Chat, reply).is_err());
    for (protocol, key) in [
        (Protocol::Responses, "output"),
        (Protocol::Chat, "choices"),
        (Protocol::Anthropic, "content"),
    ] {
        let mut reply = envelope(protocol, &sample().to_string());
        reply[key].as_array_mut().unwrap().push(json!({}));
        assert!(parse(protocol, reply).is_err());
    }
}

#[test]
fn menu_data_must_be_unambiguous_and_cannot_change_chapter_times() {
    let check = |page: Value| parse(Protocol::Chat, envelope(Protocol::Chat, &page.to_string()));
    for entry in [
        json!({"title":"missing number"}),
        json!({"number":2}),
        json!({"number":0,"title":"zero"}),
        json!({"number":5,"title":"out of range"}),
        json!({"number":2,"title":"duplicate"}),
        json!({"number":null,"title":"mixed labels"}),
        json!({"number":3,"title":"text","startNs":999}),
        json!({"number":3,"title":"line\nbreak"}),
        json!({"number":3,"title":"\u{0000}"}),
        json!({"number":3,"title":"    "}),
        json!({"number":3,"title":"🎵".repeat(61)}),
    ] {
        let mut page = sample();
        page["entries"][0] = entry;
        assert_eq!(check(page).err(), Some(INVALID));
    }
    let mut page = sample();
    page["kind"] = json!("episodes");
    assert!(check(page.clone()).is_err());
    page["entries"] =
        json!([{"number":null,"title":"Episode 1: Opening"},{"number":null,"title":null}]);
    assert!(check(page.clone()).unwrap().kind == MenuKind::Episodes);
    page["entries"] = json!([{"number":null,"title":null}]);
    assert_eq!(check(page.clone()).err(), Some(EMPTY));
    page["entries"] = json!([]);
    assert_eq!(check(page).err(), Some(EMPTY));
    let text = sample().to_string();
    assert!(
        parse(
            Protocol::Anthropic,
            envelope(Protocol::Anthropic, &format!("{}{}", text, text))
        )
        .is_err()
    );
    assert!(
        parse(
            Protocol::Anthropic,
            envelope(Protocol::Anthropic, &format!("```json\n{text}\n```"))
        )
        .is_ok()
    );
}

fn png() -> String {
    let mut bytes = Cursor::new(Vec::new());
    image::RgbImage::new(32, 16)
        .write_to(&mut bytes, ImageFormat::Png)
        .unwrap();
    let mut bytes = bytes.into_inner();
    bytes.extend_from_slice(b"PRIVATE_METADATA");
    format!("data:image/png;base64,{}", STANDARD.encode(bytes))
}

#[test]
fn reencodes_preview_and_rejects_links_or_unsupported_images() {
    let image = STANDARD.decode(menu_image(&png()).unwrap()).unwrap();
    assert_eq!(image::guess_format(&image).unwrap(), ImageFormat::Jpeg);
    assert_eq!(image::load_from_memory(&image).unwrap().width(), 32);
    assert!(!String::from_utf8_lossy(&image).contains("PRIVATE_METADATA"));
    for data in [
        "https://example.invalid/image.png",
        "file:///a.png",
        "data:image/bmp;base64,AABB",
        "data:image/png;base64,AAA=",
        "data:image/png;base64,%%%%",
    ] {
        assert_eq!(menu_image(data).err(), Some(IMAGE));
    }
    let mut bytes = Cursor::new(Vec::new());
    image::RgbImage::new(8193, 1)
        .write_to(&mut bytes, ImageFormat::Png)
        .unwrap();
    assert_eq!(
        menu_image(&format!(
            "data:image/png;base64,{}",
            STANDARD.encode(bytes.into_inner())
        ))
        .err(),
        Some(IMAGE)
    );
}

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

type CapturedRequests = std::thread::JoinHandle<Vec<(String, Vec<u8>)>>;

fn serve(replies: Vec<(u16, String)>) -> (String, CapturedRequests) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let mut received = vec![];
        for (status, body) in replies {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
                assert!(headers.len() < 16 * 1024);
            }
            let size = headers
                .lines()
                .find_map(|line| {
                    line.to_lowercase()
                        .strip_prefix("content-length:")?
                        .trim()
                        .parse::<usize>()
                        .ok()
                })
                .unwrap_or(0);
            let mut contents = vec![0u8; size];
            reader.read_exact(&mut contents).unwrap();
            received.push((headers, contents));
            let location = if status == 307 {
                "Location: /unexpected\r\n"
            } else {
                ""
            };
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 {status} test\r\n{location}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
        received
    });
    (base, worker)
}

#[test]
fn list_and_recognize_use_each_wire_format_without_disclosing_any_extra_data() {
    for protocol in [Protocol::Chat, Protocol::Responses, Protocol::Anthropic] {
        let list = json!({"data":[
            {"id":"text","input_modalities":["text"]},
            {"id":"unknown"},
            {"id":"image","input_modalities":["text","image"]},
            {"id":"image"},{"id":"bad\nid"}
        ],"has_more":true,"last_id":"image","next":"https://example.invalid/not-allowed"});
        let last = json!({"data":[{"id":"photo","capabilities":{"image_input":{"supported":true}}}],"has_more":false});
        let response = envelope(protocol, &sample().to_string());
        let (base, worker) = serve(vec![
            (200, list.to_string()),
            (200, last.to_string()),
            (200, response.to_string()),
        ]);
        let models = list_models(provider(protocol, &base)).unwrap();
        assert_eq!(
            models
                .iter()
                .map(|m| (m.id.as_str(), m.image_input))
                .collect::<Vec<_>>(),
            vec![
                ("image", Some(true)),
                ("photo", Some(true)),
                ("unknown", None),
                ("text", Some(false))
            ]
        );
        let data = recognize(provider(protocol, &base), "vision-demo".into(), png(), 4).unwrap();
        assert_eq!(data.entries[0].number, Some(4));
        assert_eq!(data.entries[0].title.as_deref(), Some("Finale"));
        assert_eq!(data.entries[1].title.as_deref(), Some("夜明けの空"));
        assert!(data.entries.iter().all(|e| e.number != Some(3)));
        let calls = worker.join().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[0].0.starts_with("GET /v1/models HTTP/"));
        assert!(
            calls[1]
                .0
                .starts_with("GET /v1/models?after_id=image HTTP/")
        );
        assert!(calls[0].1.is_empty() && calls[1].1.is_empty());
        for (head, _) in &calls {
            let header = head.to_ascii_lowercase();
            if protocol == Protocol::Anthropic {
                assert!(header.contains("x-api-key: mock-credential\r\n"));
                assert!(header.contains("anthropic-version: 2023-06-01\r\n"));
                assert!(!header.contains("authorization:"));
            } else {
                assert!(header.contains("authorization: bearer mock-credential\r\n"));
                assert!(!header.contains("x-api-key:"));
            }
        }
        assert!(
            calls[2]
                .0
                .starts_with(&format!("POST /v1{} HTTP/", protocol.route()))
        );
        let contents = &calls[2].1;
        assert!(!String::from_utf8_lossy(contents).contains("mock-credential"));
        let body: Value = serde_json::from_slice(contents).unwrap();
        assert_eq!(body["model"], "vision-demo");
        assert_eq!(body["stream"], false);
        let jpeg = menu_image(&png()).unwrap();
        let uri = format!("data:image/jpeg;base64,{jpeg}");
        match protocol {
            Protocol::Chat => {
                assert_eq!(body["messages"][0]["content"], PROMPT);
                assert_eq!(body["messages"][1]["content"][1]["image_url"]["url"], uri);
                assert_eq!(body["response_format"]["type"], "json_object");
                assert_eq!(body["store"], false);
            }
            Protocol::Responses => {
                assert_eq!(body["instructions"], PROMPT);
                assert_eq!(body["input"][0]["content"][1]["image_url"], uri);
                assert_eq!(body["text"]["format"]["type"], "json_object");
                assert_eq!(body["store"], false);
            }
            Protocol::Anthropic => {
                assert_eq!(body["system"], PROMPT);
                assert_eq!(body["messages"][0]["content"][0]["source"]["data"], jpeg);
                assert_eq!(
                    body["messages"][0]["content"][0]["source"]["media_type"],
                    "image/jpeg"
                );
                assert_eq!(body["max_tokens"], 8192);
            }
        }
    }
}

#[test]
fn model_list_and_http_failures_stay_bounded_and_do_not_echo_service_text() {
    for (status, error) in [
        (401, "AUTH"),
        (403, "AUTH"),
        (502, "HTTP"),
        (307, "HTTP"),
        (429, "LIMIT"),
        (402, "CREDIT"),
        (408, "TIMEOUT"),
        (404, "MODELS"),
        (200, "MODELS"),
    ] {
        let (base, server) = serve(vec![(
            status,
            r#"{"data":[{"id":"mock-credential"}],"private":"secret-reflection"}"#.into(),
        )]);
        let e = list_models(provider(Protocol::Chat, &base)).err().unwrap();
        assert!(e.starts_with(&format!("[OCR_AI_{error}]")));
        assert!(!e.contains("mock-credential") && !e.contains("secret-reflection"));
        assert_eq!(server.join().unwrap().len(), 1);
    }
    let (base, server) = serve(vec![(
        200,
        json!({"data":[{"id":"test"}],"has_more":true,"last_id":"evil?query"}).to_string(),
    )]);
    assert_eq!(
        list_models(provider(Protocol::Anthropic, &base))
            .err()
            .as_deref(),
        Some(MODELS)
    );
    server.join().unwrap();
    let (base, server) = serve(vec![(200, "x".repeat(MAX_REPLY_BYTES as usize + 1))]);
    assert_eq!(
        provider(Protocol::Chat, &base)
            .request(base, true, Some(json!({})))
            .err()
            .as_deref(),
        Some(INVALID)
    );
    server.join().unwrap();
}
