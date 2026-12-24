//! Cloud voice transcription via Gemini Transcribe (`gemini-transcribe-1`).

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

use crate::fmt::round_decimals;
use crate::http::{HttpClient, HttpMethod, HttpRequest};
use crate::intent::{
    GEMINI_API_BASE, IntentError, check_model, gemini_post_headers, send_with_retries,
};

pub const MODEL: &str = "gemini-transcribe-1";
/// 14 MiB raw audio stays safely under Gemini's 20 MB inline JSON payload ceiling after base64.
pub const MAX_AUDIO_BYTES: usize = 14 * 1024 * 1024;
/// Official `gemini-transcribe-1` `customVocabulary` limit.
pub const MAX_VOCAB_ITEMS: usize = 1_000;
pub const TRANSCRIBE_TIMEOUT_SECS: u64 = 30;
pub const TRANSCRIBE_ATTEMPTS: usize = 3;

const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum SpeechError {
    #[error("audio read failed: {0}")]
    Io(String),
    #[error("audio exceeds maximum size ({size} bytes > {limit} bytes)")]
    TooLarge { size: u64, limit: usize },
    #[error("HTTP {status}: {detail}")]
    Api { status: u16, detail: String },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("invalid reply: {0}")]
    InvalidReply(String),
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
}

impl SpeechError {
    pub fn kind(&self) -> &'static str {
        match self {
            SpeechError::Io(_) => "IoError",
            SpeechError::TooLarge { .. } => "AudioTooLarge",
            SpeechError::Api { .. } => "ApiError",
            SpeechError::Transport(_) => "TransportError",
            SpeechError::InvalidReply(_) => "ValueError",
            SpeechError::Json(_) => "JSONDecodeError",
        }
    }
}

pub trait Transcribe: Send + Sync {
    fn transcribe(&self, audio: &Path, vocabulary: &[String]) -> Result<String, SpeechError>;
}

/// Maps a Telegram audio file extension to a Gemini Transcribe-supported audio MIME type.
pub fn audio_mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("oga" | "ogg") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        Some("m4a" | "mp4") => "audio/m4a",
        Some("wav") => "audio/wav",
        Some("flac") => "audio/flac",
        Some("aac") => "audio/aac",
        Some("webm") => "audio/webm",
        Some("opus") => "audio/opus",
        Some("aif" | "aiff") => "audio/aiff",
        _ => "audio/ogg",
    }
}

/// Cleans, deduplicates (preserving order), and caps household vocabulary for `customVocabulary`.
pub fn build_vocabulary(vocabulary: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for term in vocabulary {
        let trimmed = term.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
            if out.len() == MAX_VOCAB_ITEMS {
                break;
            }
        }
    }
    out
}

fn map_http_err(err: IntentError) -> SpeechError {
    match err {
        IntentError::Api { status, detail } => SpeechError::Api { status, detail },
        IntentError::Transport(detail) => SpeechError::Transport(detail),
        IntentError::InvalidReply(detail) => SpeechError::InvalidReply(detail),
        IntentError::Json(err) => SpeechError::Json(err),
    }
}

/// Verifies the Gemini API key and configured speech model without spending transcription tokens.
pub fn check(api_key: &str, http: &dyn HttpClient) -> Result<(), SpeechError> {
    check_with_retry_delay(api_key, http, DEFAULT_RETRY_DELAY)
}

/// Like [`check`], with a configurable initial retry delay (used by tests to avoid sleeping).
pub fn check_with_retry_delay(
    api_key: &str,
    http: &dyn HttpClient,
    initial_backoff: Duration,
) -> Result<(), SpeechError> {
    check_model(
        api_key,
        MODEL,
        http,
        Duration::from_secs(TRANSCRIBE_TIMEOUT_SECS),
        TRANSCRIBE_ATTEMPTS,
        initial_backoff,
    )
    .map_err(map_http_err)
}

/// Joins transcript parts with spaces because code-switched turns span multiple `parts`
/// without trailing whitespace between them.
fn extract_transcript(candidate: &Value) -> String {
    let Some(parts) = candidate
        .get("content")
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array)
    else {
        return String::new();
    };
    parts
        .iter()
        .filter(|part| {
            !part
                .get("thought")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .filter_map(|part| {
            part.get("audioTranscription")
                .and_then(|t| t.get("text"))
                .and_then(Value::as_str)
                .or_else(|| part.get("text").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub struct GeminiTranscriber {
    api_key: String,
    http: Arc<dyn HttpClient>,
    retry_delay: Duration,
}

impl GeminiTranscriber {
    pub fn with_http(api_key: impl Into<String>, http: Arc<dyn HttpClient>) -> Self {
        Self {
            api_key: api_key.into(),
            http,
            retry_delay: DEFAULT_RETRY_DELAY,
        }
    }

    pub fn with_retry_delay(mut self, retry_delay: Duration) -> Self {
        self.retry_delay = retry_delay;
        self
    }
}

impl Transcribe for GeminiTranscriber {
    fn transcribe(&self, audio: &Path, vocabulary: &[String]) -> Result<String, SpeechError> {
        let started = Instant::now();
        let meta = fs::metadata(audio).map_err(|e| SpeechError::Io(e.to_string()))?;
        if meta.len() > MAX_AUDIO_BYTES as u64 {
            return Err(SpeechError::TooLarge {
                size: meta.len(),
                limit: MAX_AUDIO_BYTES,
            });
        }
        let bytes = fs::read(audio).map_err(|e| SpeechError::Io(e.to_string()))?;
        let byte_len = bytes.len();
        if byte_len > MAX_AUDIO_BYTES {
            return Err(SpeechError::TooLarge {
                size: byte_len as u64,
                limit: MAX_AUDIO_BYTES,
            });
        }
        if byte_len == 0 {
            return Ok(String::new());
        }

        let mime_type = audio_mime_type(audio);
        let encoded = STANDARD.encode(&bytes);
        drop(bytes);

        let vocab = build_vocabulary(vocabulary);
        let mut body = Map::new();
        body.insert(
            "contents".to_string(),
            json!([
                {
                    "role": "user",
                    "parts": [
                        {
                            "inlineData": {
                                "mimeType": mime_type,
                                "data": encoded,
                            }
                        }
                    ]
                }
            ]),
        );
        if !vocab.is_empty() {
            body.insert(
                "generationConfig".to_string(),
                json!({
                    "audioTranscriptionConfig": {
                        "customVocabulary": vocab,
                    }
                }),
            );
        }

        let payload = serde_json::to_vec(&Value::Object(body))?;
        let req = HttpRequest {
            method: HttpMethod::Post,
            url: format!("{GEMINI_API_BASE}/models/{MODEL}:generateContent"),
            headers: gemini_post_headers(&self.api_key),
            body: Some(payload),
            timeout: Duration::from_secs(TRANSCRIBE_TIMEOUT_SECS),
        };
        let resp = send_with_retries(
            self.http.as_ref(),
            &req,
            TRANSCRIBE_ATTEMPTS,
            self.retry_delay,
        )
        .map_err(map_http_err)?;
        drop(req);
        let outer: Value = serde_json::from_slice(&resp.body)?;
        let text = match outer
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        {
            None => String::new(),
            Some(candidate) => {
                if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str)
                    && reason != "STOP"
                {
                    return Err(SpeechError::InvalidReply(reason.to_string()));
                }
                extract_transcript(candidate)
            }
        };

        let usage = outer.get("usageMetadata");
        let tokens_in = usage
            .and_then(|u| u.get("promptTokenCount"))
            .and_then(Value::as_i64);
        let tokens_out = usage
            .and_then(|u| u.get("candidatesTokenCount"))
            .and_then(Value::as_i64);
        tracing::info!(
            model = MODEL,
            mime = mime_type,
            bytes = byte_len,
            seconds = round_decimals(started.elapsed().as_secs_f64(), 1),
            words = text.split_whitespace().count(),
            tokens_in,
            tokens_out,
            "audio transcribed",
        );
        Ok(text)
    }
}
