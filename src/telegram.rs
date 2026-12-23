//! Telegram Bot API over long polling: no public URL or open ports.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::http::{HttpClient, UreqHttpClient};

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
    _api: String,
    _files: String,
    _http: Arc<dyn HttpClient>,
}

impl Telegram {
    pub fn new(token: impl Into<String>) -> Self {
        Self::with_http(token, Arc::new(UreqHttpClient::new()))
    }

    pub fn with_http(token: impl Into<String>, http: Arc<dyn HttpClient>) -> Self {
        let token = token.into();
        Self {
            _api: format!("https://api.telegram.org/bot{token}"),
            _files: format!("https://api.telegram.org/file/bot{token}"),
            _http: http,
        }
    }
}

impl TelegramApi for Telegram {
    fn call(
        &self,
        _method: &str,
        _http_timeout: Duration,
        _params: Value,
    ) -> Result<Value, TelegramError> {
        todo!("implemented by telegram-speech worker")
    }

    fn send(
        &self,
        _chat_id: i64,
        _text: &str,
        _buttons: Option<&[Button]>,
        _markup: Option<&Value>,
        _entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError> {
        todo!("implemented by telegram-speech worker")
    }

    fn delete(&self, _chat_id: i64, _message_id: i64) {
        todo!("implemented by telegram-speech worker")
    }

    fn send_photo(
        &self,
        _chat_id: i64,
        _url: &str,
        _caption: &str,
        _buttons: &[Button],
        _entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError> {
        todo!("implemented by telegram-speech worker")
    }

    fn edit_text(&self, _chat_id: i64, _message_id: i64, _text: &str) {
        todo!("implemented by telegram-speech worker")
    }

    fn remove_buttons(&self, _chat_id: i64, _message_id: i64) {
        todo!("implemented by telegram-speech worker")
    }

    fn answer(&self, _callback_id: &str, _text: Option<&str>) {
        todo!("implemented by telegram-speech worker")
    }

    fn updates(&self, _offset: Option<i64>) -> Result<Vec<Value>, TelegramError> {
        todo!("implemented by telegram-speech worker")
    }

    fn download(&self, _file_id: &str) -> Result<PathBuf, TelegramError> {
        todo!("implemented by telegram-speech worker")
    }

    fn setup(
        &self,
        _name: &str,
        _commands: &[(&str, &str)],
        _description: &str,
        _short: &str,
    ) -> Result<String, TelegramError> {
        todo!("implemented by telegram-speech worker")
    }
}

pub fn strikethrough(_text: &str, _part: &str) -> Value {
    todo!("implemented by telegram-speech worker")
}

pub fn keyboard(_buttons: Option<&[Button]>) -> Option<Value> {
    todo!("implemented by telegram-speech worker")
}
