//! The bot's settings, from the environment (see `.env.example`).
//! Accounts keep their own settings in `households.json`.

use std::env;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub telegram_token: String,
    pub admin_id: i64,
    pub whisper_model: String,
    pub whisper_dir: PathBuf,
    pub data_dir: PathBuf,
    pub health_hour: u32,
    pub gemini_api_key: String,
}

fn required<F>(lookup: &F, names: &[&str]) -> Result<String, String>
where
    F: Fn(&str) -> Option<String>,
{
    for name in names {
        if let Some(value) = lookup(name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
    }
    Err(format!("{} is not set (see .env.example)", names[0]))
}

pub fn load_from<F>(lookup: F) -> Result<Config, String>
where
    F: Fn(&str) -> Option<String>,
{
    let telegram_token = required(&lookup, &["TELEGRAM_BOT_TOKEN"])?;
    let admin_raw = required(&lookup, &["TELEGRAM_ADMIN_ID"])?;
    let admin_id = admin_raw
        .parse::<i64>()
        .map_err(|_| format!("TELEGRAM_ADMIN_ID is not an integer: {admin_raw}"))?;
    let whisper_model = lookup("WHISPER_MODEL").unwrap_or_else(|| "small".to_string());
    let whisper_dir =
        PathBuf::from(lookup("WHISPER_DIR").unwrap_or_else(|| "/opt/whisper".to_string()));
    let data_dir = PathBuf::from(lookup("DATA_DIR").unwrap_or_else(|| "/data".to_string()));
    let health_raw = lookup("HEALTH_CHECK_HOUR").unwrap_or_else(|| "9".to_string());
    let health_hour = health_raw
        .parse::<u32>()
        .map_err(|_| format!("HEALTH_CHECK_HOUR is not an integer: {health_raw}"))?;
    let gemini_api_key = required(&lookup, &["GEMINI_API_KEY", "GOOGLE_API_KEY"])?;

    Ok(Config {
        telegram_token,
        admin_id,
        whisper_model,
        whisper_dir,
        data_dir,
        health_hour,
        gemini_api_key,
    })
}

pub fn load() -> Result<Config, String> {
    load_from(|k| env::var(k).ok())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn map_lookup<'a>(map: &'a HashMap<&str, &str>) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| map.get(k).map(|v| (*v).to_string())
    }

    #[test]
    fn accepts_gemini_or_google_api_key() {
        let mut env = HashMap::from([("TELEGRAM_BOT_TOKEN", "tok"), ("TELEGRAM_ADMIN_ID", "1")]);
        let err = load_from(map_lookup(&env)).unwrap_err();
        assert!(err.contains("GEMINI_API_KEY"), "got {err}");

        env.insert("GEMINI_API_KEY", "   ");
        let err = load_from(map_lookup(&env)).unwrap_err();
        assert!(err.contains("GEMINI_API_KEY"), "got {err}");

        env.insert("GOOGLE_API_KEY", "gkey");
        assert_eq!(load_from(map_lookup(&env)).unwrap().gemini_api_key, "gkey");

        env.insert("GEMINI_API_KEY", "gemkey");
        let cfg = load_from(map_lookup(&env)).unwrap();
        assert_eq!(cfg.gemini_api_key, "gemkey");
        assert_eq!(cfg.whisper_model, "small");
        assert_eq!(cfg.data_dir, PathBuf::from("/data"));
        assert_eq!(cfg.health_hour, 9);
    }
}
