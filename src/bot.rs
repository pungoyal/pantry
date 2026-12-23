//! Telegram front end: long polling, single FIFO worker thread, hold timers, `/setup`, and graceful drain.

use std::sync::Arc;
use std::time::Duration;

use crate::config::Config;
use crate::http::UreqHttpClient;
use crate::intent::{GeminiDecider, GeminiReader, IntentDecider, IntentReader};
use crate::shop::{LoginFactory, ShopFactory, ZeptoFactory, ZeptoLoginFactory};
use crate::speech::{Transcribe, WhisperTranscriber};
use crate::telegram::{Telegram, TelegramApi};

pub const COMMANDS: &[(&str, &str)] = &[
    ("basket", "What is waiting to be ordered"),
    ("clear", "Empty the waiting basket"),
    ("usual", "What we usually need around now"),
    ("reset", "Reset saved product for an item"),
    ("settings", "Address, limits, ordering on/off"),
    ("members", "Who orders with this account"),
    ("invite", "Let someone order with your account"),
    ("setup", "Connect your shop account"),
    ("leave", "Stop ordering with this account"),
    ("help", "How to order"),
];

pub const SETTINGS_SPEC: &[(&str, &str)] =
    &[("/limit", "1500"), ("/minimum", "99"), ("/ordering", "on")];

pub const NAME: &str = "Pantry";
pub const SHORT: &str = "Groceries from a voice note.";
pub const DESCRIPTION: &str = "🛒 Groceries from a voice note.\n\nSay \"bread aur do anda\" and I'll order it on your shop account, paid from its wallet or cash on delivery. No app to open, no browsing, no upsells.";
pub const HELP: &str = "🛒 Just tell me what you need, by voice or text:\n• \"bread aur do anda\"\n• \"2 milk, bananas\"\n\nSomething new? I'll show you options with photos: tap ✅ Pick and I'll remember it next time.\nSmall lists wait in the /basket until they reach the smallest order (/settings); then I order 3 minutes later, so you can still add something.";
pub const TRY: &str =
    "Try it now 👉 send a voice note saying \"bread aur do anda\", or type \"2 milk, bananas\".";
pub const CONNECT: &str = "🛒 Connect my shop account";
pub const RECONNECT: &str = "🔌 I now order through Zepto's own connection for assistants. Send /setup once to reconnect your account.";
pub const NOT_SET_UP: &str = "Connect your shop account to start ordering: it takes a minute. Or open an invite link from family.";
pub const ALERT_REPEAT_SECS: i64 = 6 * 3600;
pub const ANSWER_WAIT_SECS: u64 = 600;
pub const OTP_WAIT_SECS: u64 = 300;
pub const HOLD_SECS: u64 = 180;
pub const CARDS: usize = 4;
pub const PICK_CANDIDATES: usize = 12;
pub const PICK_HOLD_SECS: u64 = 60;
pub const PICK_WAIT_SECS: u64 = 600;
pub const STALE_SECS: i64 = 300;
pub const KEPT: &str = "Still in the /basket: tap Order now to try again, or /clear to empty it.";
pub const KEPT_LIMIT: &str = "Still in the /basket: raise today's limit with /limit, then tap Order now; or /clear to empty it.";
pub const HEARTBEAT_PATH: &str = "/tmp/heartbeat";
pub const RESTARTING: &str = "I'm restarting for an update and will be back in a minute";
pub const NOT_REACHED: &str =
    "⏸ I restarted for an update before getting to your last request; please send it again.";
pub const KEEP_SECS: f64 = 86400.0;

pub struct BotDeps {
    pub tg: Arc<dyn TelegramApi>,
    pub shop: Arc<dyn ShopFactory>,
    pub login: Arc<dyn LoginFactory>,
    pub transcribe: Arc<dyn Transcribe>,
    pub read: Arc<dyn IntentReader>,
    pub decide: Arc<dyn IntentDecider>,
    pub hold_duration: Duration,
    pub pick_hold_duration: Duration,
    pub pick_wait_duration: Duration,
}

impl BotDeps {
    pub fn production(cfg: &Config) -> Self {
        let http = Arc::new(UreqHttpClient::new());
        Self {
            tg: Arc::new(Telegram::with_http(
                cfg.telegram_token.clone(),
                http.clone(),
            )),
            shop: Arc::new(ZeptoFactory::new(http.clone())),
            login: Arc::new(ZeptoLoginFactory::new(http.clone())),
            transcribe: Arc::new(WhisperTranscriber::new(
                cfg.whisper_model.clone(),
                cfg.whisper_dir.clone(),
            )),
            read: Arc::new(GeminiReader::with_http(
                cfg.gemini_api_key.clone(),
                http.clone(),
            )),
            decide: Arc::new(GeminiDecider::with_http(cfg.gemini_api_key.clone(), http)),
            hold_duration: Duration::from_secs(HOLD_SECS),
            pick_hold_duration: Duration::from_secs(PICK_HOLD_SECS),
            pick_wait_duration: Duration::from_secs(PICK_WAIT_SECS),
        }
    }
}

pub struct Bot {
    _cfg: Config,
    _deps: BotDeps,
}

impl Bot {
    pub fn new(cfg: Config) -> Self {
        let deps = BotDeps::production(&cfg);
        Self::with_deps(cfg, deps)
    }

    pub fn with_deps(cfg: Config, deps: BotDeps) -> Self {
        Self {
            _cfg: cfg,
            _deps: deps,
        }
    }

    pub fn run(&self) {
        todo!("implemented by bot-core worker")
    }
}
