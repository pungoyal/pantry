//! Telegram Bot API over long polling: no public URL or open ports.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use url::form_urlencoded;

use crate::http::{HttpClient, HttpMethod, HttpRequest, UreqHttpClient};

/// Default HTTP timeout for Telegram Bot API calls (seconds).
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(40);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct TelegramError(pub String);

pub type Button = (String, String);

pub trait TelegramApi: Send + Sync {
    fn call(
        &self,
        method: &str,
        http_timeout: Duration,
        params: Value,
    ) -> Result<Value, TelegramError>;

    fn send(
        &self,
        chat_id: i64,
        text: &str,
        buttons: Option<&[Button]>,
        markup: Option<&Value>,
        entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError>;

    fn delete(&self, chat_id: i64, message_id: i64);

    fn send_photo(
        &self,
        chat_id: i64,
        url: &str,
        caption: &str,
        buttons: &[Button],
        entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError>;

    fn edit_text(&self, chat_id: i64, message_id: i64, text: &str);

    fn remove_buttons(&self, chat_id: i64, message_id: i64);

    fn answer(&self, callback_id: &str, text: Option<&str>);

    fn updates(&self, offset: Option<i64>) -> Result<Vec<Value>, TelegramError>;

    fn download(&self, file_id: &str) -> Result<PathBuf, TelegramError>;

    fn setup(
        &self,
        name: &str,
        commands: &[(&str, &str)],
        description: &str,
        short: &str,
    ) -> Result<String, TelegramError>;
}

pub struct Telegram {
    token: String,
    api: String,
    files: String,
    http: Arc<dyn HttpClient>,
}

impl fmt::Debug for Telegram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Telegram").finish_non_exhaustive()
    }
}

impl Telegram {
    pub fn new(token: impl Into<String>) -> Self {
        Self::with_http(token, Arc::new(UreqHttpClient::new()))
    }

    pub fn with_http(token: impl Into<String>, http: Arc<dyn HttpClient>) -> Self {
        let token = token.into();
        Self {
            api: format!("https://api.telegram.org/bot{token}"),
            files: format!("https://api.telegram.org/file/bot{token}"),
            token,
            http,
        }
    }

    fn redact(&self, text: &str) -> String {
        if self.token.is_empty() {
            text.to_string()
        } else {
            text.replace(&self.token, "<redacted>")
        }
    }
}

fn encode_form_params(params: &Value) -> Vec<u8> {
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    if let Value::Object(map) = params {
        for (k, v) in map {
            match v {
                Value::Null => continue,
                Value::Object(_) | Value::Array(_) => {
                    if let Ok(encoded) = serde_json::to_string(v) {
                        serializer.append_pair(k, &encoded);
                    }
                }
                Value::String(s) => {
                    serializer.append_pair(k, s);
                }
                Value::Bool(b) => {
                    serializer.append_pair(k, if *b { "true" } else { "false" });
                }
                Value::Number(n) => {
                    serializer.append_pair(k, &n.to_string());
                }
            }
        }
    }
    serializer.finish().into_bytes()
}

fn file_suffix(file_path: &str) -> String {
    Path::new(file_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .map(|ext| format!(".{ext}"))
        .unwrap_or_else(|| ".oga".to_string())
}

impl TelegramApi for Telegram {
    fn call(
        &self,
        method: &str,
        http_timeout: Duration,
        params: Value,
    ) -> Result<Value, TelegramError> {
        let body = encode_form_params(&params);
        let req = HttpRequest {
            method: HttpMethod::Post,
            url: format!("{}/{method}", self.api),
            headers: vec![(
                "content-type".to_string(),
                "application/x-www-form-urlencoded".to_string(),
            )],
            body: Some(body),
            timeout: http_timeout,
        };

        // Never let the token-bearing URL or transport error detail reach errors or logs.
        let resp = self
            .http
            .send(req)
            .map_err(|e| TelegramError(format!("{method}: {}", e.kind)))?;

        if !(200..300).contains(&resp.status) {
            return Err(TelegramError(format!(
                "{method}: HTTPError {}",
                resp.status
            )));
        }

        let data: Value = serde_json::from_slice(&resp.body)
            .map_err(|_| TelegramError(format!("{method}: JSONDecodeError")))?;

        if data.get("ok").and_then(Value::as_bool) != Some(true) {
            let desc = data
                .get("description")
                .and_then(Value::as_str)
                .map(|s| self.redact(s))
                .unwrap_or_else(|| "None".to_string());
            return Err(TelegramError(format!("{method}: {desc}")));
        }

        Ok(data.get("result").cloned().unwrap_or(Value::Null))
    }

    fn send(
        &self,
        chat_id: i64,
        text: &str,
        buttons: Option<&[Button]>,
        markup: Option<&Value>,
        entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError> {
        let mut params = Map::new();
        params.insert("chat_id".to_string(), json!(chat_id));
        params.insert("text".to_string(), json!(text));
        if let Some(rm) = markup.cloned().or_else(|| keyboard(buttons)) {
            params.insert("reply_markup".to_string(), rm);
        }
        if let Some(ents) = entities {
            params.insert("entities".to_string(), Value::Array(ents.to_vec()));
        }

        let result = self.call("sendMessage", DEFAULT_HTTP_TIMEOUT, Value::Object(params))?;
        result
            .get("message_id")
            .and_then(Value::as_i64)
            .ok_or_else(|| TelegramError("sendMessage: missing message_id".to_string()))
    }

    fn delete(&self, chat_id: i64, message_id: i64) {
        let _ = self.call(
            "deleteMessage",
            DEFAULT_HTTP_TIMEOUT,
            json!({ "chat_id": chat_id, "message_id": message_id }),
        );
    }

    fn send_photo(
        &self,
        chat_id: i64,
        url: &str,
        caption: &str,
        buttons: &[Button],
        entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError> {
        let mut params = Map::new();
        params.insert("chat_id".to_string(), json!(chat_id));
        params.insert("photo".to_string(), json!(url));
        params.insert("caption".to_string(), json!(caption));
        if let Some(rm) = keyboard(Some(buttons)) {
            params.insert("reply_markup".to_string(), rm);
        }
        if let Some(ents) = entities {
            params.insert("caption_entities".to_string(), Value::Array(ents.to_vec()));
        }

        let photo_result = self
            .call("sendPhoto", DEFAULT_HTTP_TIMEOUT, Value::Object(params))
            .and_then(|res| {
                res.get("message_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| TelegramError("sendPhoto: missing message_id".to_string()))
            });

        match photo_result {
            Ok(id) => Ok(id),
            Err(e) => {
                tracing::info!(to_chat_id = chat_id, error = %e, "photo not shown");
                self.send(chat_id, caption, Some(buttons), None, entities)
            }
        }
    }

    fn edit_text(&self, chat_id: i64, message_id: i64, text: &str) {
        let _ = self.call(
            "editMessageText",
            DEFAULT_HTTP_TIMEOUT,
            json!({ "chat_id": chat_id, "message_id": message_id, "text": text }),
        );
    }

    fn remove_buttons(&self, chat_id: i64, message_id: i64) {
        let _ = self.call(
            "editMessageReplyMarkup",
            DEFAULT_HTTP_TIMEOUT,
            json!({
                "chat_id": chat_id,
                "message_id": message_id,
                "reply_markup": { "inline_keyboard": [] },
            }),
        );
    }

    fn answer(&self, callback_id: &str, text: Option<&str>) {
        // Too old after a restart; the tap still counts.
        let mut params = Map::new();
        params.insert("callback_query_id".to_string(), json!(callback_id));
        if let Some(text) = text {
            params.insert("text".to_string(), json!(text));
        }
        let _ = self.call(
            "answerCallbackQuery",
            DEFAULT_HTTP_TIMEOUT,
            Value::Object(params),
        );
    }

    fn updates(&self, offset: Option<i64>) -> Result<Vec<Value>, TelegramError> {
        let mut params = Map::new();
        params.insert("timeout".to_string(), json!(POLL_TIMEOUT_SECS));
        if let Some(offset) = offset {
            params.insert("offset".to_string(), json!(offset));
        }
        params.insert(
            "allowed_updates".to_string(),
            json!(["message", "callback_query"]),
        );

        let result = self.call("getUpdates", DEFAULT_HTTP_TIMEOUT, Value::Object(params))?;
        result
            .as_array()
            .cloned()
            .ok_or_else(|| TelegramError("getUpdates: expected array result".to_string()))
    }

    fn download(&self, file_id: &str) -> Result<PathBuf, TelegramError> {
        let info = self.call(
            "getFile",
            DEFAULT_HTTP_TIMEOUT,
            json!({ "file_id": file_id }),
        )?;
        let file_path = info
            .get("file_path")
            .and_then(Value::as_str)
            .ok_or_else(|| TelegramError("getFile: missing file_path".to_string()))?;

        let req = HttpRequest {
            method: HttpMethod::Get,
            url: format!("{}/{file_path}", self.files),
            headers: Vec::new(),
            body: None,
            timeout: DOWNLOAD_TIMEOUT,
        };
        let resp = self
            .http
            .send(req)
            .map_err(|e| TelegramError(format!("download: {}", e.kind)))?;
        if !(200..300).contains(&resp.status) {
            return Err(TelegramError(format!(
                "download: HTTPError {}",
                resp.status
            )));
        }

        let suffix = file_suffix(file_path);
        let mut temp = tempfile::Builder::new()
            .suffix(&suffix)
            .tempfile()
            .map_err(|e| TelegramError(format!("download: {e}")))?;
        temp.write_all(&resp.body)
            .and_then(|()| temp.flush())
            .map_err(|e| TelegramError(format!("download: {e}")))?;
        let (_, path) = temp
            .keep()
            .map_err(|e| TelegramError(format!("download: {}", e.error)))?;
        Ok(path)
    }

    fn setup(
        &self,
        name: &str,
        commands: &[(&str, &str)],
        description: &str,
        short: &str,
    ) -> Result<String, TelegramError> {
        let current = self.call("getMyName", DEFAULT_HTTP_TIMEOUT, json!({}))?;
        if current.get("name").and_then(Value::as_str) != Some(name) {
            // setMyName is rate limited; a refusal must not stop the bot.
            let _ = self.call("setMyName", DEFAULT_HTTP_TIMEOUT, json!({ "name": name }));
        }
        let cmds: Vec<Value> = commands
            .iter()
            .map(|(command, desc)| json!({ "command": command, "description": desc }))
            .collect();
        self.call(
            "setMyCommands",
            DEFAULT_HTTP_TIMEOUT,
            json!({ "commands": cmds }),
        )?;
        self.call(
            "setMyDescription",
            DEFAULT_HTTP_TIMEOUT,
            json!({ "description": description }),
        )?;
        self.call(
            "setMyShortDescription",
            DEFAULT_HTTP_TIMEOUT,
            json!({ "short_description": short }),
        )?;
        let me = self.call("getMe", DEFAULT_HTTP_TIMEOUT, json!({}))?;
        me.get("username")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| TelegramError("getMe: missing username".to_string()))
    }
}

/// The entity crossing out the last occurrence of `part` in `text`; Telegram counts in UTF-16 code units.
pub fn strikethrough(text: &str, part: &str) -> Value {
    let start = text
        .rfind(part)
        .expect("strikethrough: part not found in text");
    let offset = text[..start].encode_utf16().count();
    let length = part.encode_utf16().count();
    json!({
        "type": "strikethrough",
        "offset": offset,
        "length": length,
    })
}

/// Builds a Telegram inline keyboard with one button per row, labels truncated to 64 Unicode chars.
pub fn keyboard(buttons: Option<&[Button]>) -> Option<Value> {
    let buttons = buttons.filter(|b| !b.is_empty())?;
    let rows: Vec<Value> = buttons
        .iter()
        .map(|(label, data)| {
            let truncated: String = label.chars().take(64).collect();
            json!([{ "text": truncated, "callback_data": data }])
        })
        .collect();
    Some(json!({ "inline_keyboard": rows }))
}
