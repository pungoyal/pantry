use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

use pantry::http::{HttpClient, HttpError, HttpMethod, HttpRequest, HttpResponse};
use pantry::intent::{GEMINI_API_BASE, MAX_RESPONSE_BYTES};
use pantry::speech::{
    GeminiTranscriber, MAX_AUDIO_BYTES, MAX_VOCAB_ITEMS, MODEL, SpeechError, TRANSCRIBE_ATTEMPTS,
    Transcribe, audio_mime_type, build_vocabulary, check_with_retry_delay,
};

struct MockHttp {
    responses: Mutex<VecDeque<Result<HttpResponse, HttpError>>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl MockHttp {
    fn new(responses: Vec<Result<HttpResponse, HttpError>>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpClient for MockHttp {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.requests.lock().unwrap().push(req.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(HttpError::transport("mock", "no mock response")))
    }
}

fn json_resp(status: u16, body: Value) -> Result<HttpResponse, HttpError> {
    Ok(HttpResponse {
        status,
        headers: HashMap::from([("content-type".to_string(), "application/json".to_string())]),
        body: serde_json::to_vec(&body).unwrap(),
    })
}

fn ok_transcript(parts: Value) -> Result<HttpResponse, HttpError> {
    json_resp(
        200,
        json!({
            "candidates": [
                {
                    "content": { "role": "model", "parts": parts },
                    "finishReason": "STOP"
                }
            ],
            "usageMetadata": {
                "promptTokenCount": 75,
                "candidatesTokenCount": 6
            }
        }),
    )
}

#[test]
fn transcribe_sends_expected_wire_request_and_joins_code_switched_parts() {
    let dir = tempfile::tempdir().unwrap();
    let audio = dir.path().join("voice.oga");
    let raw_bytes = b"OggS\x00fake-opus-voice-note";
    fs::write(&audio, raw_bytes).unwrap();

    let http = MockHttp::new(vec![ok_transcript(json!([
        {
            "text": "bread aur",
            "audioTranscription": { "text": "bread aur" }
        },
        {
            "text": "do anda",
            "audioTranscription": { "text": "do anda" }
        }
    ]))]);
    let transcriber =
        GeminiTranscriber::with_http("secret-key", http.clone()).with_retry_delay(Duration::ZERO);

    let vocab = vec!["anda".to_string(), "doodh".to_string()];
    let text = transcriber.transcribe(&audio, &vocab).unwrap();
    assert_eq!(text, "bread aur do anda");

    let reqs = http.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, HttpMethod::Post);
    assert_eq!(
        reqs[0].url,
        format!("{GEMINI_API_BASE}/models/{MODEL}:generateContent")
    );
    assert!(
        reqs[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-goog-api-key" && v == "secret-key")
    );

    let payload: Value = serde_json::from_slice(reqs[0].body.as_deref().unwrap()).unwrap();
    let inline = &payload["contents"][0]["parts"][0]["inlineData"];
    assert_eq!(inline["mimeType"], "audio/ogg");
    assert_eq!(inline["data"], STANDARD.encode(raw_bytes));
    assert_eq!(
        payload["generationConfig"]["audioTranscriptionConfig"]["customVocabulary"],
        json!(["anda", "doodh"])
    );
}

#[test]
fn transcribe_falls_back_to_part_text_and_skips_thoughts() {
    let dir = tempfile::tempdir().unwrap();
    let audio = dir.path().join("clip.mp3");
    fs::write(&audio, b"ID3fake-mp3").unwrap();

    let http = MockHttp::new(vec![ok_transcript(json!([
        { "thought": true, "text": "internal thought" },
        { "text": "  ek doodh  " }
    ]))]);
    let transcriber =
        GeminiTranscriber::with_http("k", http.clone()).with_retry_delay(Duration::ZERO);

    let text = transcriber.transcribe(&audio, &[]).unwrap();
    assert_eq!(text, "ek doodh");

    let payload: Value =
        serde_json::from_slice(http.requests()[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(
        payload["contents"][0]["parts"][0]["inlineData"]["mimeType"],
        "audio/mpeg"
    );
    assert!(payload.get("generationConfig").is_none());
}

#[test]
fn audio_mime_type_maps_supported_extensions_and_defaults_to_ogg() {
    let cases = [
        ("note.oga", "audio/ogg"),
        ("note.OGG", "audio/ogg"),
        ("track.mp3", "audio/mpeg"),
        ("memo.m4a", "audio/m4a"),
        ("memo.mp4", "audio/m4a"),
        ("clip.wav", "audio/wav"),
        ("clip.flac", "audio/flac"),
        ("clip.aac", "audio/aac"),
        ("clip.webm", "audio/webm"),
        ("clip.opus", "audio/opus"),
        ("clip.aiff", "audio/aiff"),
        ("clip.aif", "audio/aiff"),
        ("clip.unknown", "audio/ogg"),
        ("no_extension", "audio/ogg"),
    ];
    for (name, expected) in cases {
        assert_eq!(audio_mime_type(Path::new(name)), expected, "for {name}");
    }
}

#[test]
fn build_vocabulary_trims_deduplicates_and_caps_at_limit() {
    let input = vec![
        "  anda  ".to_string(),
        "".to_string(),
        "   ".to_string(),
        "doodh".to_string(),
        "anda".to_string(),
        "kela".to_string(),
    ];
    assert_eq!(build_vocabulary(&input), vec!["anda", "doodh", "kela"]);

    let large: Vec<String> = (1..=(MAX_VOCAB_ITEMS + 50))
        .map(|i| format!("item{i}"))
        .collect();
    let built = build_vocabulary(&large);
    assert_eq!(built.len(), MAX_VOCAB_ITEMS);
    assert_eq!(built.first().unwrap(), "item1");
    assert_eq!(built.last().unwrap(), &format!("item{MAX_VOCAB_ITEMS}"));
}

#[test]
fn empty_file_and_silence_responses_return_empty_string() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.oga");
    fs::write(&empty, b"").unwrap();

    let http = MockHttp::new(vec![]);
    let transcriber =
        GeminiTranscriber::with_http("k", http.clone()).with_retry_delay(Duration::ZERO);
    assert_eq!(transcriber.transcribe(&empty, &[]).unwrap(), "");
    assert!(http.requests().is_empty());

    let audio = dir.path().join("silence.oga");
    fs::write(&audio, b"silent-bytes").unwrap();
    let http = MockHttp::new(vec![
        json_resp(200, json!({ "candidates": [] })),
        ok_transcript(json!([{ "text": "   " }])),
    ]);
    let transcriber = GeminiTranscriber::with_http("k", http).with_retry_delay(Duration::ZERO);
    assert_eq!(transcriber.transcribe(&audio, &[]).unwrap(), "");
    assert_eq!(transcriber.transcribe(&audio, &[]).unwrap(), "");
}

#[test]
fn rejects_non_stop_finish_reason() {
    let dir = tempfile::tempdir().unwrap();
    let audio = dir.path().join("voice.oga");
    fs::write(&audio, b"bytes").unwrap();

    let http = MockHttp::new(vec![json_resp(
        200,
        json!({
            "candidates": [{ "finishReason": "SAFETY" }]
        }),
    )]);
    let transcriber = GeminiTranscriber::with_http("k", http).with_retry_delay(Duration::ZERO);
    let err = transcriber.transcribe(&audio, &[]).unwrap_err();
    assert!(matches!(err, SpeechError::InvalidReply(ref r) if r == "SAFETY"));
}

#[test]
fn rejects_audio_exceeding_max_size_without_calling_api() {
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("huge.oga");
    let file = File::create(&big).unwrap();
    file.set_len(MAX_AUDIO_BYTES as u64 + 1).unwrap();

    let http = MockHttp::new(vec![]);
    let transcriber =
        GeminiTranscriber::with_http("k", http.clone()).with_retry_delay(Duration::ZERO);
    let err = transcriber.transcribe(&big, &[]).unwrap_err();
    assert!(matches!(
        err,
        SpeechError::TooLarge {
            size,
            limit: MAX_AUDIO_BYTES
        } if size == MAX_AUDIO_BYTES as u64 + 1
    ));
    assert!(http.requests().is_empty());
}

#[test]
fn retries_transient_errors_and_does_not_retry_client_4xx() {
    let dir = tempfile::tempdir().unwrap();
    let audio = dir.path().join("voice.oga");
    fs::write(&audio, b"audio-data").unwrap();

    // Transient 503 -> transport error -> 200 succeeds on attempt 3.
    let http = MockHttp::new(vec![
        json_resp(503, json!({ "error": { "message": "unavailable" } })),
        Err(HttpError::transport("timeout", "timed out")),
        ok_transcript(json!([{ "audioTranscription": { "text": "2 milk" } }])),
    ]);
    let transcriber =
        GeminiTranscriber::with_http("k", http.clone()).with_retry_delay(Duration::ZERO);
    assert_eq!(transcriber.transcribe(&audio, &[]).unwrap(), "2 milk");
    assert_eq!(http.requests().len(), TRANSCRIBE_ATTEMPTS);

    // Non-retryable 400 fails immediately on attempt 1.
    let http = MockHttp::new(vec![
        json_resp(400, json!({ "error": { "message": "bad audio" } })),
        ok_transcript(json!([{ "text": "never reached" }])),
    ]);
    let transcriber =
        GeminiTranscriber::with_http("k", http.clone()).with_retry_delay(Duration::ZERO);
    let err = transcriber.transcribe(&audio, &[]).unwrap_err();
    assert!(matches!(err, SpeechError::Api { status: 400, .. }));
    assert_eq!(http.requests().len(), 1);
}

#[test]
fn check_probes_speech_model_and_retries_transient_5xx() {
    let http = MockHttp::new(vec![
        json_resp(503, json!({ "error": "unavailable" })),
        json_resp(200, json!({ "name": format!("models/{MODEL}") })),
    ]);
    check_with_retry_delay("secret-key", http.as_ref(), Duration::ZERO).unwrap();
    let reqs = http.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, HttpMethod::Get);
    assert_eq!(reqs[0].url, format!("{GEMINI_API_BASE}/models/{MODEL}"));
    assert!(
        reqs[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-goog-api-key" && v == "secret-key")
    );

    let http = MockHttp::new(vec![json_resp(403, json!({ "error": "forbidden" }))]);
    let err = check_with_retry_delay("bad-key", http.as_ref(), Duration::ZERO).unwrap_err();
    assert!(matches!(err, SpeechError::Api { status: 403, .. }));
    assert_eq!(http.requests().len(), 1);
}

#[test]
fn logs_and_errors_never_contain_transcript_or_api_key() {
    use std::cell::RefCell;

    thread_local! {
        static EVENTS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }
    struct ThreadLocalCapture;
    struct RecordAll(String);
    impl Visit for RecordAll {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(&format!(" {}={value:?}", field.name()));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.push_str(&format!(" {}={value}", field.name()));
        }
    }
    impl<S: Subscriber> Layer<S> for ThreadLocalCapture {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            EVENTS.with(|cell| {
                if let Some(buf) = cell.borrow_mut().as_mut() {
                    let mut rec = RecordAll(String::new());
                    event.record(&mut rec);
                    buf.push(rec.0);
                }
            });
        }
    }

    static INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let subscriber = tracing_subscriber::registry().with(ThreadLocalCapture);
        let _ = tracing::subscriber::set_global_default(subscriber);
    });

    let dir = tempfile::tempdir().unwrap();
    let audio = dir.path().join("voice.oga");
    fs::write(&audio, b"voice-bytes").unwrap();

    let api_key = "SUPER_SECRET_GEMINI_KEY_98765";
    let secret_transcript = "private household paneer order xyzzy";

    let http = MockHttp::new(vec![
        ok_transcript(json!([{ "audioTranscription": { "text": secret_transcript } }])),
        json_resp(401, json!({ "error": { "message": "API key invalid" } })),
    ]);
    let transcriber = GeminiTranscriber::with_http(api_key, http).with_retry_delay(Duration::ZERO);

    EVENTS.with(|cell| *cell.borrow_mut() = Some(Vec::new()));
    let heard = transcriber.transcribe(&audio, &[]).unwrap();
    let err = transcriber.transcribe(&audio, &[]).unwrap_err();
    let logged = EVENTS
        .with(|cell| cell.borrow_mut().take().unwrap_or_default())
        .join("\n");

    assert_eq!(heard, secret_transcript);
    assert!(logged.contains("audio transcribed"), "got {logged}");
    assert!(
        !logged.contains(secret_transcript),
        "leaked transcript: {logged}"
    );
    assert!(!logged.contains(api_key), "leaked key: {logged}");
    assert!(
        !err.to_string().contains(api_key),
        "leaked key in error: {err}"
    );
}

#[test]
fn transcribe_uses_send_limited_and_rejects_oversized_response_without_retry() {
    struct LimitedMock {
        limits: Mutex<Vec<usize>>,
        responses: Mutex<VecDeque<Result<HttpResponse, HttpError>>>,
    }
    impl HttpClient for LimitedMock {
        fn send(&self, _req: &HttpRequest) -> Result<HttpResponse, HttpError> {
            panic!("expected send_limited, not unbounded send");
        }
        fn send_limited(
            &self,
            _req: &HttpRequest,
            max_bytes: usize,
        ) -> Result<HttpResponse, HttpError> {
            self.limits.lock().unwrap().push(max_bytes);
            self.responses.lock().unwrap().pop_front().unwrap()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let audio = dir.path().join("voice.oga");
    fs::write(&audio, b"voice-bytes").unwrap();

    let http = Arc::new(LimitedMock {
        limits: Mutex::new(Vec::new()),
        responses: Mutex::new(
            vec![Ok(HttpResponse {
                status: 200,
                headers: HashMap::new(),
                body: vec![b'a'; MAX_RESPONSE_BYTES + 1],
            })]
            .into(),
        ),
    });
    let transcriber =
        GeminiTranscriber::with_http("k", http.clone()).with_retry_delay(Duration::ZERO);
    let err = transcriber.transcribe(&audio, &[]).unwrap_err();
    assert!(matches!(err, SpeechError::InvalidReply(_)), "got {err:?}");
    assert_eq!(*http.limits.lock().unwrap(), vec![MAX_RESPONSE_BYTES]);
}

#[test]
fn transcribe_reuses_same_body_buffer_without_cloning_across_retries() {
    struct PtrTrackingHttp {
        body_ptrs: Mutex<Vec<usize>>,
        responses: Mutex<VecDeque<Result<HttpResponse, HttpError>>>,
    }
    impl HttpClient for PtrTrackingHttp {
        fn send(&self, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
            let ptr = req.body.as_deref().expect("audio payload").as_ptr() as usize;
            self.body_ptrs.lock().unwrap().push(ptr);
            self.responses.lock().unwrap().pop_front().unwrap()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let audio = dir.path().join("voice.oga");
    fs::write(&audio, b"OggS-audio-data").unwrap();

    let http = Arc::new(PtrTrackingHttp {
        body_ptrs: Mutex::new(Vec::new()),
        responses: Mutex::new(
            vec![
                json_resp(503, json!({"error": "busy"})),
                ok_transcript(json!([{ "text": "2 milk" }])),
            ]
            .into(),
        ),
    });
    let transcriber =
        GeminiTranscriber::with_http("k", http.clone()).with_retry_delay(Duration::ZERO);
    let text = transcriber.transcribe(&audio, &[]).unwrap();
    assert_eq!(text, "2 milk");

    let ptrs = http.body_ptrs.lock().unwrap();
    assert_eq!(ptrs.len(), 2);
    assert_eq!(
        ptrs[0], ptrs[1],
        "request body must be borrowed, not cloned"
    );
}
