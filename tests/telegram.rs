use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use url::form_urlencoded;

use pantry::http::{HttpClient, HttpError, HttpMethod, HttpRequest, HttpResponse};
use pantry::telegram::{Telegram, TelegramApi, keyboard, strikethrough};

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
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        let resp = (self.handler)(&req);
        self.requests.lock().unwrap().push(req);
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
    struct MsgCapture(Arc<Mutex<Vec<String>>>);
    struct MsgVisitor(String);
    impl Visit for MsgVisitor {
        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "message" {
                self.0 = value.to_string();
            }
        }
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }
    impl<S: Subscriber> Layer<S> for MsgCapture {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut v = MsgVisitor(String::new());
            event.record(&mut v);
            self.0.lock().unwrap().push(v.0);
        }
    }

    let http = MockHttp::new(|req| match method_of(req) {
        "sendPhoto" => json_err("Bad Request: failed to get HTTP URL content"),
        "sendMessage" => json_ok(json!({ "message_id": 99 })),
        _ => json_ok(json!(true)),
    });
    let tg = Telegram::with_http("tok123", http.clone());
    let buttons = vec![("✅ Pick".to_string(), "p1:0:0".to_string())];
    let entity = strikethrough("Milk ₹30 ₹35", "₹35");

    let logged = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(MsgCapture(Arc::clone(&logged)));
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
            .any(|m| m == "photo not shown"),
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
