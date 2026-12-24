//! When the bot's token changes, the bot people know tells them, and anyone who opens it later,
//! where the new one is. Telegram ids carry over, so accounts, baskets and picks are there as
//! soon as they press Start.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::telegram::{DEFAULT_HTTP_TIMEOUT, TelegramApi, TelegramError};

pub const MESSAGE: &str = "📦 I've moved to @{handle}.\n\n\
Tap below and press Start. Your account, basket and picks are all there, with nothing to set up again. \
Ordering in a group? Add @{handle} to it.\n\n\
This chat stops answering in a few minutes.";

/// Announces the bot move to deduplicated `people` via `old`, pointing them to `new`.
/// Returns `Err` only if `new` is unusable, so a bad token never replaces a working one.
pub fn announce(
    old: &dyn TelegramApi,
    new: &dyn TelegramApi,
    people: &[i64],
) -> Result<String, TelegramError> {
    let me = new.call("getMe", DEFAULT_HTTP_TIMEOUT, json!({}))?;
    let handle = me
        .get("username")
        .and_then(Value::as_str)
        .ok_or_else(|| TelegramError("getMe: missing username".to_string()))?;

    if let Err(e) = old.call("getMe", DEFAULT_HTTP_TIMEOUT, json!({})) {
        return Ok(format!(
            "moved to @{handle}; the old bot is unreachable ({e}), so nobody was told"
        ));
    }

    let _ = old.call(
        "setMyShortDescription",
        DEFAULT_HTTP_TIMEOUT,
        json!({ "short_description": format!("Pantry has moved to @{handle}.") }),
    );
    let _ = old.call(
        "setMyDescription",
        DEFAULT_HTTP_TIMEOUT,
        json!({ "description": format!("Pantry has moved to @{handle}. Open t.me/{handle} and press Start.") }),
    );
    let _ = old.call("deleteMyCommands", DEFAULT_HTTP_TIMEOUT, json!({}));

    let button = json!({
        "inline_keyboard": [[{
            "text": format!("Open @{handle}"),
            "url": format!("https://t.me/{handle}"),
        }]]
    });
    let text = MESSAGE.replace("{handle}", handle);

    let mut seen = HashSet::new();
    let unique: Vec<i64> = people
        .iter()
        .copied()
        .filter(|uid| seen.insert(*uid))
        .collect();

    let mut told = 0usize;
    for uid in &unique {
        if old.send(*uid, &text, None, Some(&button), None).is_ok() {
            told += 1;
        }
    }

    Ok(format!(
        "moved to @{handle}; told {told} of {}",
        unique.len()
    ))
}
