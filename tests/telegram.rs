use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use url::form_urlencoded;

use pantry::http::{
    HttpClient, HttpError, HttpMethod, HttpRequest, HttpResponse, MAX_API_BODY_BYTES,
};
use pantry::speech::MAX_AUDIO_BYTES;
use pantry::telegram::{
    MAX_PHOTO_BYTES, PHOTO_PREFETCH_TIMEOUT, PrefetchedPhoto, Telegram, TelegramApi,
    is_safe_photo_url, keyboard, strikethrough,
};

type Handler = Box<dyn Fn(&HttpRequest) -> Result<HttpResponse, HttpError> + Send + Sync>;

struct MockHttp {
    requests: Mutex<Vec<HttpRequest>>,
    handler: Handler,
}

impl MockHttp {
    fn new(
        handler: impl Fn(&HttpRequest) -> Result<HttpResponse, HttpError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            handler: Box::new(handler),
        })
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpClient for MockHttp {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let resp = (self.handler)(req);
        self.requests.lock().unwrap().push(req.clone());
        resp
    }
}

fn json_ok(result: Value) -> Result<HttpResponse, HttpError> {
    Ok(HttpResponse {
        status: 200,
        headers: HashMap::new(),
        body: serde_json::to_vec(&json!({ "ok": true, "result": result })).unwrap(),
    })
}

fn json_err(description: &str) -> Result<HttpResponse, HttpError> {
    Ok(HttpResponse {
        status: 200,
        headers: HashMap::new(),
        body: serde_json::to_vec(&json!({ "ok": false, "description": description })).unwrap(),
    })
}

fn method_of(req: &HttpRequest) -> &str {
    req.url.rsplit('/').next().unwrap_or("")
}

fn parse_form(req: &HttpRequest) -> HashMap<String, String> {
    let bytes = req.body.as_deref().unwrap_or_default();
    form_urlencoded::parse(bytes)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn recording_http(current_name: &'static str, refuse: &'static str) -> Arc<MockHttp> {
    MockHttp::new(move |req| {
        let method = method_of(req);
        if method == refuse {
            return json_err("Too Many Requests: retry after 600");
        }
        match method {
            "getMyName" => json_ok(json!({ "name": current_name })),
            "getMe" => json_ok(json!({ "username": "pantry_bot" })),
            _ => json_ok(json!(true)),
        }
    })
}

// --- Ported from tests/test_telegram.py ---

#[test]
fn setup_names_the_bot_only_when_its_name_differs() {
    for (current, renamed) in [("Joey Butler", true), ("Pantry", false)] {
        let http = recording_http(current, "");
        let tg = Telegram::with_http("token", http.clone());
        let username = tg
            .setup(
                "Pantry",
                &[("help", "How to order")],
                "description",
                "short",
            )
            .unwrap();
        assert_eq!(username, "pantry_bot");

        let methods: Vec<String> = http
            .requests()
            .iter()
            .map(|r| method_of(r).to_string())
            .collect();
        assert_eq!(methods.iter().any(|m| m == "setMyName"), renamed);
    }
}

#[test]
fn refused_rename_does_not_stop_the_bot() {
    let http = recording_http("Joey Butler", "setMyName");
    let tg = Telegram::with_http("token", http.clone());
    let username = tg
        .setup(
            "Pantry",
            &[("help", "How to order")],
            "description",
            "short",
        )
        .unwrap();
    assert_eq!(username, "pantry_bot");

    let methods: Vec<String> = http
        .requests()
        .iter()
        .map(|r| method_of(r).to_string())
        .collect();
    assert!(methods.iter().any(|m| m == "setMyCommands"));
    assert!(methods.iter().any(|m| m == "setMyDescription"));
    assert!(methods.iter().any(|m| m == "setMyShortDescription"));
}

#[test]
fn tap_too_old_to_answer_is_still_handled() {
    let http = recording_http("Pantry", "answerCallbackQuery");
    let tg = Telegram::with_http("token", http.clone());
    tg.answer("q", None);
    let reqs = http.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(method_of(&reqs[0]), "answerCallbackQuery");
    let form = parse_form(&reqs[0]);
    assert_eq!(form.get("callback_query_id").map(String::as_str), Some("q"));
    assert!(!form.contains_key("text"));
}

// --- Additional unit & wire-contract tests ---

#[test]
fn strikethrough_counts_utf16_code_units_from_last_occurrence() {
    // Emoji 🛒 is a surrogate pair (2 UTF-16 code units); ₹ is 1 UTF-16 code unit.
    // "🛒 Milk ₹30 " = 2 + 1 + 4 + 1 + 3 + 1 = 12 UTF-16 code units.
    let text = "🛒 Milk ₹30 ₹35";
    assert_eq!(
        strikethrough(text, "₹35"),
        json!({ "type": "strikethrough", "offset": 12, "length": 3 })
    );

    // Repeated substring uses the last occurrence (matching Python str.rindex).
    let repeated = "₹30 · ₹30";
    assert_eq!(
        strikethrough(repeated, "₹30"),
        json!({ "type": "strikethrough", "offset": 6, "length": 3 })
    );

    // Emoji inside the struck-through part itself.
    let emoji_part = "a 🛒 b";
    assert_eq!(
        strikethrough(emoji_part, "🛒"),
        json!({ "type": "strikethrough", "offset": 2, "length": 2 })
    );
}

#[test]
fn keyboard_one_button_per_row_and_truncates_label_to_64_unicode_chars() {
    assert_eq!(keyboard(None), None);
    assert_eq!(keyboard(Some(&[])), None);

    let long_label: String = "₹".repeat(70);
    let buttons = vec![
        ("✅ Pick".to_string(), "p1:0:0".to_string()),
        (long_label, "p1:0:1".to_string()),
    ];
    let kb = keyboard(Some(&buttons)).unwrap();
    let expected_truncated: String = "₹".repeat(64);
    assert_eq!(
        kb,
        json!({
            "inline_keyboard": [
                [{ "text": "✅ Pick", "callback_data": "p1:0:0" }],
                [{ "text": expected_truncated, "callback_data": "p1:0:1" }],
            ]
        })
    );
}

#[test]
fn send_updates_and_suppressed_methods_match_wire_contract() {
    let http = MockHttp::new(|req| match method_of(req) {
        "sendMessage" => json_ok(json!({ "message_id": 42 })),
        "getUpdates" => json_ok(json!([{ "update_id": 100 }])),
        "deleteMessage" | "editMessageText" | "editMessageReplyMarkup" => {
            json_err("Bad Request: message to edit not found")
        }
        _ => json_ok(json!(true)),
    });
    let tg = Telegram::with_http("tok123", http.clone());

    let entity = strikethrough("Milk ₹30 ₹35", "₹35");
    let buttons = vec![("Order now".to_string(), "now:h1".to_string())];
    let msg_id = tg
        .send(7, "Milk ₹30 ₹35", Some(&buttons), None, Some(&[entity]))
        .unwrap();
    assert_eq!(msg_id, 42);

    let updates = tg.updates(None).unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["update_id"], 100);

    let updates_with_offset = tg.updates(Some(101)).unwrap();
    assert_eq!(updates_with_offset.len(), 1);

    // These must suppress TelegramError silently.
    tg.delete(7, 42);
    tg.edit_text(7, 42, "updated");
    tg.remove_buttons(7, 42);

    let reqs = http.requests();
    assert_eq!(reqs.len(), 6);

    // sendMessage
    assert_eq!(reqs[0].method, HttpMethod::Post);
    assert_eq!(
        reqs[0].url,
        "https://api.telegram.org/bottok123/sendMessage"
    );
    assert_eq!(reqs[0].timeout, Duration::from_secs(40));
    let send_form = parse_form(&reqs[0]);
    assert_eq!(send_form["chat_id"], "7");
    assert_eq!(send_form["text"], "Milk ₹30 ₹35");
    let rm: Value = serde_json::from_str(&send_form["reply_markup"]).unwrap();
    assert_eq!(
        rm,
        json!({ "inline_keyboard": [[{ "text": "Order now", "callback_data": "now:h1" }]] })
    );
    let ents: Value = serde_json::from_str(&send_form["entities"]).unwrap();
    assert_eq!(
        ents,
        json!([{ "type": "strikethrough", "offset": 9, "length": 3 }])
    );

    // getUpdates without offset
    assert_eq!(reqs[1].timeout, Duration::from_secs(40));
    let u1 = parse_form(&reqs[1]);
    assert_eq!(u1["timeout"], "30");
    assert!(!u1.contains_key("offset"));
    let allowed: Value = serde_json::from_str(&u1["allowed_updates"]).unwrap();
    assert_eq!(allowed, json!(["message", "callback_query"]));

    // getUpdates with offset
    let u2 = parse_form(&reqs[2]);
    assert_eq!(u2["offset"], "101");

    // editMessageReplyMarkup clears inline keyboard
    let rm_clear: Value = serde_json::from_str(&parse_form(&reqs[5])["reply_markup"]).unwrap();
    assert_eq!(rm_clear, json!({ "inline_keyboard": [] }));
}

#[test]
fn send_photo_falls_back_to_send_message_on_failure() {
    let http = MockHttp::new(|req| match method_of(req) {
        "sendPhoto" => json_err("Bad Request: failed to get HTTP URL content"),
        "sendMessage" => json_ok(json!({ "message_id": 99 })),
        _ => json_ok(json!(true)),
    });
    let tg = Telegram::with_http("tok123", http.clone());
    let buttons = vec![("✅ Pick".to_string(), "p1:0:0".to_string())];
    let entity = strikethrough("Milk ₹30 ₹35", "₹35");

    let logged = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(LogCapture(Arc::clone(&logged)));
    let id = tracing::subscriber::with_default(subscriber, || {
        tg.send_photo(
            10,
            "https://cdn.example/bad.jpg",
            "Milk ₹30 ₹35",
            &buttons,
            Some(&[entity]),
        )
        .unwrap()
    });
    assert_eq!(id, 99);
    assert!(
        logged
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| m == "photo not shown"),
        "expected 'photo not shown' log, got {:?}",
        *logged.lock().unwrap()
    );

    let reqs = http.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(method_of(&reqs[0]), "sendPhoto");
    assert_eq!(method_of(&reqs[1]), "sendMessage");

    let photo_form = parse_form(&reqs[0]);
    assert_eq!(photo_form["photo"], "https://cdn.example/bad.jpg");
    assert_eq!(photo_form["caption"], "Milk ₹30 ₹35");
    assert!(photo_form.contains_key("caption_entities"));

    let fallback_form = parse_form(&reqs[1]);
    assert_eq!(fallback_form["chat_id"], "10");
    assert_eq!(fallback_form["text"], "Milk ₹30 ₹35");
    assert!(fallback_form.contains_key("entities"));
    assert!(fallback_form.contains_key("reply_markup"));
}

#[test]
fn download_preserves_suffix_or_defaults_to_oga() {
    for (file_path, expected_ext) in [("voice/file_1.mp3", "mp3"), ("voice/file_no_ext", "oga")] {
        let fp = file_path.to_string();
        let http = MockHttp::new(move |req| {
            if req.method == HttpMethod::Post && method_of(req) == "getFile" {
                json_ok(json!({ "file_path": fp }))
            } else {
                Ok(HttpResponse {
                    status: 200,
                    headers: HashMap::new(),
                    body: b"OggS-audio-bytes".to_vec(),
                })
            }
        });
        let tg = Telegram::with_http("tok123", http.clone());
        let downloaded = tg.download("fid-1").unwrap();
        assert_eq!(
            downloaded.extension().and_then(|e| e.to_str()),
            Some(expected_ext)
        );
        assert_eq!(fs::read(&downloaded).unwrap(), b"OggS-audio-bytes");
        let _ = fs::remove_file(&downloaded);

        let reqs = http.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[1].method, HttpMethod::Get);
        assert_eq!(
            reqs[1].url,
            format!("https://api.telegram.org/file/bottok123/{file_path}")
        );
        assert_eq!(reqs[1].timeout, Duration::from_secs(60));
    }
}

#[test]
fn token_never_leaks_in_errors_or_debug() {
    let secret = "987654321:SUPER_SECRET_TOKEN_ABC";

    // 1. Transport error whose detail contains the token-bearing URL.
    let http_transport = MockHttp::new(move |req| {
        Err(HttpError::transport(
            "Timeout",
            format!("request to {} timed out", req.url),
        ))
    });
    let tg = Telegram::with_http(secret, http_transport);
    let err = tg
        .call("getUpdates", Duration::from_secs(40), json!({}))
        .unwrap_err()
        .to_string();
    assert!(
        !err.contains(secret),
        "token leaked in transport error: {err}"
    );
    assert!(!err.contains("api.telegram.org"), "URL leaked: {err}");
    assert!(err.contains("getUpdates") && err.contains("Timeout"));

    // 2. Non-2xx response whose body contains the token-bearing URL.
    let http_status = MockHttp::new(move |req| {
        Ok(HttpResponse {
            status: 502,
            headers: HashMap::new(),
            body: format!("Bad Gateway for {}", req.url).into_bytes(),
        })
    });
    let tg_status = Telegram::with_http(secret, http_status);
    let err = tg_status
        .call("sendMessage", Duration::from_secs(40), json!({}))
        .unwrap_err()
        .to_string();
    assert!(!err.contains(secret), "token leaked in HTTP error: {err}");
    assert_eq!(err, "sendMessage: HTTPError 502");

    // 3. Invalid JSON body containing the token.
    let http_bad_json = MockHttp::new(move |req| {
        Ok(HttpResponse {
            status: 200,
            headers: HashMap::new(),
            body: format!("not-json {}", req.url).into_bytes(),
        })
    });
    let tg_bad_json = Telegram::with_http(secret, http_bad_json);
    let err = tg_bad_json
        .call("getMe", Duration::from_secs(40), json!({}))
        .unwrap_err()
        .to_string();
    assert!(!err.contains(secret), "token leaked in JSON error: {err}");
    assert_eq!(err, "getMe: JSONDecodeError");

    // 4. API ok:false description echoing the token is redacted.
    let http_desc = MockHttp::new(move |_| json_err(&format!("Bad Request with {secret}")));
    let tg_desc = Telegram::with_http(secret, http_desc);
    let err = tg_desc
        .call("getMe", Duration::from_secs(40), json!({}))
        .unwrap_err()
        .to_string();
    assert!(!err.contains(secret), "token leaked in description: {err}");

    // 5. File download transport error never leaks the token-bearing URL.
    let http_dl = MockHttp::new(move |req| {
        if req.method == HttpMethod::Post {
            json_ok(json!({ "file_path": "voice/a.oga" }))
        } else {
            Err(HttpError::transport(
                "ConnectionFailed",
                format!("failed to fetch {}", req.url),
            ))
        }
    });
    let tg_dl = Telegram::with_http(secret, http_dl);
    let err = tg_dl.download("fid").unwrap_err().to_string();
    assert!(
        !err.contains(secret),
        "token leaked in download error: {err}"
    );
    assert!(!err.contains("api.telegram.org"), "URL leaked: {err}");

    // 6. Debug output never contains the token.
    let dbg = format!("{tg:?}");
    assert!(!dbg.contains(secret), "token leaked in Debug: {dbg}");
}

#[test]
fn non_2xx_http_error_includes_redacted_json_description_when_present() {
    let secret = "987654321:SUPER_SECRET_HTTP_ERR_TOKEN";

    // Standard Telegram Bot API non-2xx JSON error surfaces its description.
    let http_json_err = MockHttp::new(|_| {
        Ok(HttpResponse {
            status: 400,
            headers: HashMap::new(),
            body: serde_json::to_vec(&json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: chat not found",
            }))
            .unwrap(),
        })
    });
    let tg = Telegram::with_http(secret, http_json_err);
    let err = tg
        .call("sendMessage", Duration::from_secs(40), json!({}))
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "sendMessage: HTTPError 400: Bad Request: chat not found"
    );

    // Token echoed inside a non-2xx JSON description is redacted.
    let http_secret_desc = MockHttp::new(move |_| {
        Ok(HttpResponse {
            status: 401,
            headers: HashMap::new(),
            body: serde_json::to_vec(&json!({
                "ok": false,
                "error_code": 401,
                "description": format!("Unauthorized for bot{secret}"),
            }))
            .unwrap(),
        })
    });
    let tg = Telegram::with_http(secret, http_secret_desc);
    let err = tg
        .call("getMe", Duration::from_secs(40), json!({}))
        .unwrap_err()
        .to_string();
    assert!(!err.contains(secret), "token leaked in HTTP error: {err}");
    assert_eq!(err, "getMe: HTTPError 401: Unauthorized for bot<redacted>");

    // Non-JSON body (e.g. HTML 502 gateway page) preserves plain HTTPError status.
    let http_html = MockHttp::new(move |req| {
        Ok(HttpResponse {
            status: 502,
            headers: HashMap::new(),
            body: format!("<html><body>502 Bad Gateway {}</body></html>", req.url).into_bytes(),
        })
    });
    let tg = Telegram::with_http(secret, http_html);
    let err = tg
        .call("sendMessage", Duration::from_secs(40), json!({}))
        .unwrap_err()
        .to_string();
    assert!(!err.contains(secret), "token leaked in HTML error: {err}");
    assert_eq!(err, "sendMessage: HTTPError 502");

    // JSON body without a non-empty string description preserves plain HTTPError status.
    for body in [
        json!({ "ok": false, "error_code": 500 }),
        json!({ "ok": false, "description": "" }),
        json!({ "ok": false, "description": 123 }),
    ] {
        let http_no_desc = MockHttp::new(move |_| {
            Ok(HttpResponse {
                status: 500,
                headers: HashMap::new(),
                body: serde_json::to_vec(&body).unwrap(),
            })
        });
        let tg = Telegram::with_http(secret, http_no_desc);
        let err = tg
            .call("getUpdates", Duration::from_secs(40), json!({}))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "getUpdates: HTTPError 500");
    }
}

// --- Photo prefetch & multipart sendPhoto tests ---

struct LogCapture(Arc<Mutex<Vec<(String, String)>>>);

struct LogVisitor {
    message: String,
    error: String,
}

impl Visit for LogVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message = value.to_string(),
            "error" => self.error = value.to_string(),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            "error" => self.error = format!("{value:?}"),
            _ => {}
        }
    }
}

impl<S: Subscriber> Layer<S> for LogCapture {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut v = LogVisitor {
            message: String::new(),
            error: String::new(),
        };
        event.record(&mut v);
        self.0.lock().unwrap().push((v.message, v.error));
    }
}

struct MultipartPart {
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn parse_multipart(req: &HttpRequest) -> (String, Vec<MultipartPart>) {
    let ct = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str())
        .expect("missing content-type header");
    let boundary = ct
        .strip_prefix("multipart/form-data; boundary=")
        .expect("expected multipart/form-data boundary")
        .to_string();
    let body = req.body.as_deref().expect("missing multipart body");
    let delim = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut pos = 0;

    let mut closed = false;
    while let Some(rel) = body[pos..].windows(delim.len()).position(|w| w == delim) {
        let after = pos + rel + delim.len();
        if body[after..].starts_with(b"--") {
            assert_eq!(
                &body[after..],
                b"--\r\n",
                "expected closing boundary to end with --\\r\\n"
            );
            closed = true;
            break;
        }
        assert!(
            body[after..].starts_with(b"\r\n"),
            "expected CRLF after boundary"
        );
        let part_start = after + 2;
        let next_rel = body[part_start..]
            .windows(delim.len())
            .position(|w| w == delim)
            .expect("missing closing boundary");
        let part_end = part_start + next_rel;
        assert!(
            part_end >= 2 && &body[part_end - 2..part_end] == b"\r\n",
            "expected CRLF before next boundary"
        );
        let raw_part = &body[part_start..part_end - 2];
        let header_end = raw_part
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("missing header/body separator");
        let header_str = std::str::from_utf8(&raw_part[..header_end]).unwrap();
        let mut headers = HashMap::new();
        for line in header_str.split("\r\n") {
            let (k, v) = line.split_once(": ").expect("malformed part header");
            headers.insert(k.to_ascii_lowercase(), v.to_string());
        }
        parts.push(MultipartPart {
            headers,
            body: raw_part[header_end + 4..].to_vec(),
        });
        pos = part_end;
    }

    assert!(closed, "missing closing multipart boundary");
    (boundary, parts)
}

#[test]
fn prefetch_photos_runs_in_parallel_and_infers_content_type() {
    let gate = Arc::new((Mutex::new((0usize, 0usize)), Condvar::new()));
    let gate_clone = Arc::clone(&gate);
    let http = MockHttp::new(move |req| {
        assert_eq!(req.method, HttpMethod::Get);
        assert_eq!(req.timeout, PHOTO_PREFETCH_TIMEOUT);
        let (lock, cvar) = &*gate_clone;
        let mut st = lock.lock().unwrap();
        st.0 += 1;
        if st.0 > st.1 {
            st.1 = st.0;
        }
        cvar.notify_all();
        let (mut st, _) = cvar
            .wait_timeout_while(st, Duration::from_secs(2), |s| s.1 < 4)
            .unwrap();
        st.0 -= 1;
        drop(st);

        let mut headers = HashMap::new();
        let body = match req.url.as_str() {
            "https://cdn.example/1" => {
                headers.insert(
                    "content-type".to_string(),
                    "image/webp; charset=utf-8".to_string(),
                );
                b"WEBP-BYTES".to_vec()
            }
            "https://cdn.example/2.png?tr=w-400" => {
                headers.insert(
                    "content-type".to_string(),
                    "application/octet-stream".to_string(),
                );
                b"PNG-BYTES".to_vec()
            }
            "https://cdn.example/3.GIF" => b"GIF-BYTES".to_vec(),
            "https://cdn.example/no-ext" => b"JPG-DEFAULT".to_vec(),
            other => panic!("unexpected url {other}"),
        };
        Ok(HttpResponse {
            status: 200,
            headers,
            body,
        })
    });

    let tg = Telegram::with_http("tok123", http);
    let urls = [
        "https://cdn.example/1",
        "https://cdn.example/2.png?tr=w-400",
        "https://cdn.example/3.GIF",
        "https://cdn.example/no-ext",
    ];
    let photos = tg.prefetch_photos(&urls);
    assert_eq!(
        gate.0.lock().unwrap().1,
        4,
        "expected all 4 photo fetches to overlap concurrently"
    );
    assert_eq!(photos.len(), 4);

    let p0 = photos[0].as_ref().unwrap();
    assert_eq!(p0.bytes, b"WEBP-BYTES");
    assert_eq!(p0.content_type, "image/webp");
    assert_eq!(p0.filename, "photo.webp");

    let p1 = photos[1].as_ref().unwrap();
    assert_eq!(p1.bytes, b"PNG-BYTES");
    assert_eq!(p1.content_type, "image/png");
    assert_eq!(p1.filename, "photo.png");

    let p2 = photos[2].as_ref().unwrap();
    assert_eq!(p2.bytes, b"GIF-BYTES");
    assert_eq!(p2.content_type, "image/gif");
    assert_eq!(p2.filename, "photo.gif");

    let p3 = photos[3].as_ref().unwrap();
    assert_eq!(p3.bytes, b"JPG-DEFAULT");
    assert_eq!(p3.content_type, "image/jpeg");
    assert_eq!(p3.filename, "photo.jpg");
}

#[test]
fn prefetch_photos_guards_https_size_limit_and_errors() {
    let http = MockHttp::new(|req| match req.url.as_str() {
        "https://cdn.example/exact.jpg" => Ok(HttpResponse {
            status: 200,
            headers: HashMap::new(),
            body: vec![0xAB; MAX_PHOTO_BYTES],
        }),
        "https://cdn.example/too-big.jpg" => Ok(HttpResponse {
            status: 200,
            headers: HashMap::new(),
            body: vec![0xCD; MAX_PHOTO_BYTES + 1],
        }),
        "https://cdn.example/empty.jpg" => Ok(HttpResponse {
            status: 200,
            headers: HashMap::new(),
            body: Vec::new(),
        }),
        "https://cdn.example/not-found.jpg" => Ok(HttpResponse {
            status: 404,
            headers: HashMap::new(),
            body: b"not found".to_vec(),
        }),
        "https://cdn.example/html-page.jpg" => Ok(HttpResponse {
            status: 200,
            headers: HashMap::from([(
                "content-type".to_string(),
                "text/html; charset=utf-8".to_string(),
            )]),
            body: b"<html>blocked</html>".to_vec(),
        }),
        "https://cdn.example/avif-photo.jpg" => Ok(HttpResponse {
            status: 200,
            headers: HashMap::from([("content-type".to_string(), "image/avif".to_string())]),
            body: b"avif-bytes".to_vec(),
        }),
        "https://cdn.example/timeout.jpg" => Err(HttpError::transport("Timeout", "timed out")),
        other => panic!("non-https or unexpected url fetched: {other}"),
    });

    let tg = Telegram::with_http("tok123", http.clone());
    let urls = [
        "http://cdn.example/insecure.jpg",
        "file:///etc/passwd",
        "",
        "https://cdn.example/exact.jpg",
        "https://cdn.example/too-big.jpg",
        "https://cdn.example/empty.jpg",
        "https://cdn.example/not-found.jpg",
        "https://cdn.example/html-page.jpg",
        "https://cdn.example/avif-photo.jpg",
        "https://cdn.example/timeout.jpg",
    ];
    let results = tg.prefetch_photos(&urls);
    assert_eq!(results.len(), urls.len());
    assert!(results[0].is_none());
    assert!(results[1].is_none());
    assert!(results[2].is_none());
    assert_eq!(results[3].as_ref().unwrap().bytes.len(), MAX_PHOTO_BYTES);
    assert!(results[4].is_none());
    assert!(results[5].is_none());
    assert!(results[6].is_none());
    assert!(results[7].is_none());
    assert!(results[8].is_none());
    assert!(results[9].is_none());

    // Non-HTTPS / empty URLs must never reach the HTTP client.
    let fetched: Vec<String> = http.requests().into_iter().map(|r| r.url).collect();
    assert_eq!(fetched.len(), 7);
    assert!(fetched.iter().all(|u| u.starts_with("https://")));
}

#[test]
fn send_photo_bytes_encodes_multipart_wire_format() {
    let http = MockHttp::new(|req| {
        assert_eq!(method_of(req), "sendPhoto");
        json_ok(json!({ "message_id": 77 }))
    });
    let tg = Telegram::with_http("tok123", http.clone());

    let raw_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'\r', b'\n', 0xFF, 0xD9];
    let photo = PrefetchedPhoto {
        bytes: raw_bytes.clone(),
        content_type: "image/webp".to_string(),
        filename: "photo.webp".to_string(),
    };
    let buttons = vec![("✅ Pick".to_string(), "p1:0:0".to_string())];
    let entity = strikethrough("Milk ₹30 ₹35", "₹35");

    let id = tg
        .send_photo_bytes(10, &photo, "Milk ₹30 ₹35", &buttons, Some(&[entity]))
        .unwrap();
    assert_eq!(id, 77);

    // Second call with empty buttons and no entities should omit optional fields & use fresh boundary.
    let id2 = tg
        .send_photo_bytes(10, &photo, "Plain caption", &[], None)
        .unwrap();
    assert_eq!(id2, 77);

    let reqs = http.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, HttpMethod::Post);
    assert_eq!(reqs[0].url, "https://api.telegram.org/bottok123/sendPhoto");

    let (b1, parts) = parse_multipart(&reqs[0]);
    assert!(b1.starts_with("pantry-"));
    assert_eq!(parts.len(), 5);

    assert_eq!(
        parts[0].headers["content-disposition"],
        "form-data; name=\"chat_id\""
    );
    assert_eq!(parts[0].body, b"10");

    assert_eq!(
        parts[1].headers["content-disposition"],
        "form-data; name=\"caption\""
    );
    assert_eq!(std::str::from_utf8(&parts[1].body).unwrap(), "Milk ₹30 ₹35");

    assert_eq!(
        parts[2].headers["content-disposition"],
        "form-data; name=\"reply_markup\""
    );
    let rm: Value = serde_json::from_slice(&parts[2].body).unwrap();
    assert_eq!(rm, keyboard(Some(&buttons)).unwrap());

    assert_eq!(
        parts[3].headers["content-disposition"],
        "form-data; name=\"caption_entities\""
    );
    let ents: Value = serde_json::from_slice(&parts[3].body).unwrap();
    assert_eq!(
        ents,
        json!([{ "type": "strikethrough", "offset": 9, "length": 3 }])
    );

    assert_eq!(
        parts[4].headers["content-disposition"],
        "form-data; name=\"photo\"; filename=\"photo.webp\""
    );
    assert_eq!(parts[4].headers["content-type"], "image/webp");
    assert_eq!(parts[4].body, raw_bytes);

    let (b2, parts2) = parse_multipart(&reqs[1]);
    assert_ne!(b1, b2, "each multipart call should use a fresh boundary");
    assert_eq!(parts2.len(), 3);
    assert_eq!(
        parts2[2].headers["content-disposition"],
        "form-data; name=\"photo\"; filename=\"photo.webp\""
    );
}

#[test]
fn send_photo_bytes_redacts_token_and_falls_back_to_send_message() {
    let secret = "987654321:SUPER_SECRET_MULTIPART_TOKEN";
    let http = MockHttp::new(move |req| match method_of(req) {
        "sendPhoto" => json_err(&format!("Bad Request with {secret}")),
        "sendMessage" => json_ok(json!({ "message_id": 88 })),
        _ => json_ok(json!(true)),
    });
    let tg = Telegram::with_http(secret, http.clone());
    let photo = PrefetchedPhoto {
        bytes: b"jpeg-bytes".to_vec(),
        content_type: "image/jpeg".to_string(),
        filename: "photo.jpg".to_string(),
    };
    let buttons = vec![("✅ Pick".to_string(), "p1:0:0".to_string())];
    let entity = strikethrough("Milk ₹30 ₹35", "₹35");

    let logged = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(LogCapture(Arc::clone(&logged)));
    let id = tracing::subscriber::with_default(subscriber, || {
        tg.send_photo_bytes(10, &photo, "Milk ₹30 ₹35", &buttons, Some(&[entity]))
            .unwrap()
    });
    assert_eq!(id, 88);

    let events = logged.lock().unwrap();
    let photo_err = events
        .iter()
        .find(|(msg, _)| msg == "photo not shown")
        .expect("expected 'photo not shown' log");
    assert!(
        !photo_err.1.contains(secret),
        "token leaked in fallback log: {}",
        photo_err.1
    );
    assert!(photo_err.1.contains("<redacted>"));

    let reqs = http.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(method_of(&reqs[0]), "sendPhoto");
    assert_eq!(method_of(&reqs[1]), "sendMessage");
    let fallback_form = parse_form(&reqs[1]);
    assert_eq!(fallback_form["chat_id"], "10");
    assert_eq!(fallback_form["text"], "Milk ₹30 ₹35");
    assert!(fallback_form.contains_key("entities"));
    assert!(fallback_form.contains_key("reply_markup"));

    // Transport failure on both sendPhoto and fallback sendMessage must never leak the token.
    let http_fail = MockHttp::new(|req| {
        Err(HttpError::transport(
            "Timeout",
            format!("request to {} timed out", req.url),
        ))
    });
    let tg_fail = Telegram::with_http(secret, http_fail);
    let err = tg_fail
        .send_photo_bytes(10, &photo, "Milk", &buttons, None)
        .unwrap_err()
        .to_string();
    assert!(!err.contains(secret), "token leaked in error: {err}");
    assert!(!err.contains("api.telegram.org"), "URL leaked: {err}");
}

#[test]
fn is_safe_photo_url_and_prefetch_block_ssrf_targets() {
    let blocked = [
        "http://cdn.zeptonow.com/milk.jpg",
        "file:///etc/passwd",
        "https://127.0.0.1/a.jpg",
        "https://[::1]/a.jpg",
        "https://169.254.169.254/latest/meta-data/",
        "https://10.0.0.1/a.jpg",
        "https://172.17.0.1/a.jpg",
        "https://192.168.1.1/a.jpg",
        "https://100.64.0.1/a.jpg",
        "https://[fc00::1]/a.jpg",
        "https://[fe80::1]/a.jpg",
        "https://[::ffff:127.0.0.1]/a.jpg",
        "https://2130706433/a.jpg",
        "https://localhost/a.jpg",
        "https://sub.localhost/a.jpg",
        "https://loki/metrics",
        "https://grafana.internal/img.png",
        "https://printer.local/img.png",
        "https://user:pass@cdn.zeptonow.com/a.jpg",
    ];
    for url in blocked {
        assert!(!is_safe_photo_url(url), "expected unsafe: {url}");
    }
    assert!(is_safe_photo_url("https://cdn.zeptonow.com/milk.jpg"));
    assert!(is_safe_photo_url("https://1.1.1.1/milk.jpg"));

    let http = MockHttp::new(|req| panic!("unsafe URL reached HTTP client: {}", req.url));
    let tg = Telegram::with_http("tok123", http.clone());
    let results = tg.prefetch_photos(&blocked);
    assert_eq!(results.len(), blocked.len());
    assert!(results.iter().all(Option::is_none));
    assert!(http.requests().is_empty());
}

#[test]
fn send_photo_skips_unsafe_url_and_falls_back_to_send_message() {
    let http = MockHttp::new(|req| {
        assert_eq!(
            method_of(req),
            "sendMessage",
            "unsafe URL must not call sendPhoto"
        );
        json_ok(json!({ "message_id": 55 }))
    });
    let tg = Telegram::with_http("tok123", http.clone());
    let buttons = vec![("✅ Pick".to_string(), "p1:0:0".to_string())];
    let id = tg
        .send_photo(
            10,
            "https://169.254.169.254/latest/meta-data/",
            "Milk",
            &buttons,
            None,
        )
        .unwrap();
    assert_eq!(id, 55);
    assert_eq!(http.requests().len(), 1);
}

struct LimitRecordingHttp {
    limits: Mutex<Vec<(String, usize)>>,
    handler: Handler,
}

impl HttpClient for LimitRecordingHttp {
    fn send(&self, _req: &HttpRequest) -> Result<HttpResponse, HttpError> {
        panic!("expected send_limited rather than unbounded send");
    }

    fn send_limited(&self, req: &HttpRequest, max_bytes: usize) -> Result<HttpResponse, HttpError> {
        self.limits
            .lock()
            .unwrap()
            .push((req.url.clone(), max_bytes));
        (self.handler)(req)
    }
}

#[test]
fn download_checks_file_size_and_uses_send_limited_caps() {
    // 1. Oversized file_size in getFile is rejected before any file GET.
    let http_precheck = Arc::new(LimitRecordingHttp {
        limits: Mutex::new(Vec::new()),
        handler: Box::new(|req| {
            assert_eq!(method_of(req), "getFile");
            json_ok(json!({
                "file_path": "voice/huge.oga",
                "file_size": MAX_AUDIO_BYTES as u64 + 1,
            }))
        }),
    });
    let tg = Telegram::with_http("tok123", http_precheck.clone());
    let err = tg.download("fid-huge").unwrap_err().to_string();
    assert!(err.contains("file too large"), "{err}");
    let limits = http_precheck.limits.lock().unwrap();
    assert_eq!(limits.len(), 1);
    assert_eq!(limits[0].1, MAX_API_BODY_BYTES);

    // 2. Oversized streaming download body (when file_size omitted) is rejected with MAX_AUDIO_BYTES cap.
    let http_stream = Arc::new(LimitRecordingHttp {
        limits: Mutex::new(Vec::new()),
        handler: Box::new(|req| {
            if req.method == HttpMethod::Post {
                json_ok(json!({ "file_path": "voice/stream.oga" }))
            } else {
                Ok(HttpResponse {
                    status: 200,
                    headers: HashMap::new(),
                    body: vec![0u8; MAX_AUDIO_BYTES + 1],
                })
            }
        }),
    });
    let tg = Telegram::with_http("tok123", http_stream.clone());
    let err = tg.download("fid-stream").unwrap_err().to_string();
    assert!(err.contains("file too large"), "{err}");
    let limits = http_stream.limits.lock().unwrap();
    assert_eq!(limits.len(), 2);
    assert_eq!(limits[0].1, MAX_API_BODY_BYTES);
    assert_eq!(limits[1].1, MAX_AUDIO_BYTES);

    // 3. Oversized JSON API reply is rejected before JSON decoding.
    let http_big_api = Arc::new(LimitRecordingHttp {
        limits: Mutex::new(Vec::new()),
        handler: Box::new(|_| {
            Ok(HttpResponse {
                status: 200,
                headers: HashMap::new(),
                body: vec![b' '; MAX_API_BODY_BYTES + 1],
            })
        }),
    });
    let tg = Telegram::with_http("tok123", http_big_api);
    let err = tg
        .call("getMe", Duration::from_secs(5), json!({}))
        .unwrap_err()
        .to_string();
    assert!(err.contains("ResponseTooLarge"), "{err}");
}
