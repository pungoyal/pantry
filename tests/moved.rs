use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

use pantry::moved::announce;
use pantry::telegram::{Button, TelegramApi, TelegramError};

struct FakeTelegram {
    username: String,
    fail_methods: HashSet<String>,
    fail_chats: HashSet<i64>,
    calls: Mutex<Vec<(String, Option<i64>, Value)>>,
}

impl FakeTelegram {
    fn new(username: &str, fail_methods: &[&str], fail_chats: &[i64]) -> Self {
        Self {
            username: username.to_string(),
            fail_methods: fail_methods.iter().map(|s| (*s).to_string()).collect(),
            fail_chats: fail_chats.iter().copied().collect(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, Option<i64>, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

impl TelegramApi for FakeTelegram {
    fn call(
        &self,
        method: &str,
        _http_timeout: Duration,
        params: Value,
    ) -> Result<Value, TelegramError> {
        let chat_id = params.get("chat_id").and_then(Value::as_i64);
        self.calls
            .lock()
            .unwrap()
            .push((method.to_string(), chat_id, params));
        if self.fail_methods.contains(method)
            || chat_id.is_some_and(|id| self.fail_chats.contains(&id))
        {
            return Err(TelegramError(format!("{method}: Forbidden")));
        }
        match method {
            "getMe" => Ok(json!({ "username": self.username })),
            "sendMessage" => Ok(json!({ "message_id": 1 })),
            _ => Ok(json!(true)),
        }
    }

    fn send(
        &self,
        chat_id: i64,
        text: &str,
        _buttons: Option<&[Button]>,
        markup: Option<&Value>,
        _entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError> {
        let params = json!({
            "chat_id": chat_id,
            "text": text,
            "reply_markup": markup,
        });
        let res = self.call("sendMessage", Duration::from_secs(40), params)?;
        Ok(res["message_id"].as_i64().unwrap())
    }

    fn delete(&self, _chat_id: i64, _message_id: i64) {}

    fn send_photo(
        &self,
        _chat_id: i64,
        _url: &str,
        _caption: &str,
        _buttons: &[Button],
        _entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError> {
        Ok(1)
    }

    fn edit_text(&self, _chat_id: i64, _message_id: i64, _text: &str) {}

    fn remove_buttons(&self, _chat_id: i64, _message_id: i64) {}

    fn answer(&self, _callback_id: &str, _text: Option<&str>) {}

    fn updates(&self, _offset: Option<i64>) -> Result<Vec<Value>, TelegramError> {
        Ok(Vec::new())
    }

    fn download(&self, _file_id: &str) -> Result<PathBuf, TelegramError> {
        Ok(PathBuf::new())
    }

    fn setup(
        &self,
        _name: &str,
        _commands: &[(&str, &str)],
        _description: &str,
        _short: &str,
    ) -> Result<String, TelegramError> {
        Ok(self.username.clone())
    }
}

// --- Ported from tests/test_moved.py ---

#[test]
fn everyone_is_told_once_and_the_old_bot_points_to_the_new_one() {
    let old = FakeTelegram::new("joey_butler_bot", &[], &[3]);
    let new = FakeTelegram::new("pantry_home_bot", &[], &[]);

    let result = announce(&old, &new, &[1, 2, 3, 1]).unwrap();
    assert_eq!(result, "moved to @pantry_home_bot; told 2 of 3");

    let calls = old.calls();
    let sent_to: Vec<i64> = calls
        .iter()
        .filter(|(m, _, _)| m == "sendMessage")
        .filter_map(|(_, c, _)| *c)
        .collect();
    assert_eq!(sent_to, vec![1, 2, 3]);

    let methods: HashSet<&str> = calls.iter().map(|(m, _, _)| m.as_str()).collect();
    assert!(methods.contains("setMyDescription"));
    assert!(methods.contains("setMyShortDescription"));
    assert!(methods.contains("deleteMyCommands"));

    // Verify URL button and message body on the first sendMessage call.
    let first_send = calls.iter().find(|(m, _, _)| m == "sendMessage").unwrap();
    assert!(
        first_send.2["text"]
            .as_str()
            .unwrap()
            .contains("📦 I've moved to @pantry_home_bot.")
    );
    assert_eq!(
        first_send.2["reply_markup"],
        json!({
            "inline_keyboard": [[{
                "text": "Open @pantry_home_bot",
                "url": "https://t.me/pantry_home_bot",
            }]]
        })
    );
}

#[test]
fn bad_new_token_stops_the_move_before_the_old_bot_changes() {
    let old = FakeTelegram::new("joey_butler_bot", &[], &[]);
    let new = FakeTelegram::new("", &["getMe"], &[]);

    assert!(announce(&old, &new, &[1]).is_err());
    assert!(old.calls().is_empty());
}

#[test]
fn unreachable_old_bot_does_not_stop_the_move() {
    let old = FakeTelegram::new("", &["getMe"], &[]);
    let new = FakeTelegram::new("pantry_home_bot", &[], &[]);

    let summary = announce(&old, &new, &[1]).unwrap();
    assert!(summary.contains("nobody was told"), "got: {summary}");
    let calls: Vec<(String, Option<i64>)> =
        old.calls().into_iter().map(|(m, c, _)| (m, c)).collect();
    assert_eq!(calls, vec![("getMe".to_string(), None)]);
}

#[test]
fn refused_profile_change_still_tells_everyone() {
    let old = FakeTelegram::new("joey_butler_bot", &["setMyShortDescription"], &[]);
    let new = FakeTelegram::new("pantry_home_bot", &[], &[]);

    let summary = announce(&old, &new, &[1]).unwrap();
    assert_eq!(summary, "moved to @pantry_home_bot; told 1 of 1");
}
