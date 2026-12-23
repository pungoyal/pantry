//! Announces a bot token move on the old bot so users switch seamlessly.

use crate::telegram::{TelegramApi, TelegramError};

pub fn announce(
    _old: &dyn TelegramApi,
    _new: &dyn TelegramApi,
    _people: &[i64],
) -> Result<String, TelegramError> {
    todo!("implemented by telegram-speech worker")
}
