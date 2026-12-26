//! Telegram front end: long polling, single FIFO worker thread, hold timers, `/setup`, and graceful drain.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chrono::{Local, NaiveDateTime};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::accounts::{Accounts, Household, HouseholdUpdate};
use crate::catalog::{
    Choice, Product, Qty, add_qty, combine, grouped, measure, normalize, plan, shown, size_of,
    strip_quantity,
};
use crate::config::Config;
use crate::fmt::{capitalize_first, fmt_g, now_epoch_secs, round_decimals};
use crate::http::UreqHttpClient;
use crate::intent::{
    GeminiDecider, GeminiReader, IntentDecider, IntentError, IntentReader, Request,
};
use crate::logs::{self, LogContext};
use crate::orders;
use crate::shop::{
    self, Address, LoginFactory, ShopError, ShopFactory, ShopSession, ZeptoFactory,
    ZeptoLoginFactory,
};
use crate::speech::{GeminiTranscriber, SpeechError, Transcribe};
use crate::store;
use crate::telegram::{
    Button, PrefetchedPhoto, Telegram, TelegramApi, TelegramError, strikethrough,
};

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
pub const MAX_QUEUED_PER_HOUSEHOLD: usize = 8;
pub const KEPT: &str = "Still in the /basket: tap Order now to try again, or /clear to empty it.";
pub const KEPT_LIMIT: &str = "Still in the /basket: raise today's limit with /limit, then tap Order now; or /clear to empty it.";
pub const HEARTBEAT_PATH: &str = "/tmp/heartbeat";
pub const RESTARTING: &str = "I'm restarting for an update and will be back in a minute";
pub const NOT_REACHED: &str =
    "⏸ I restarted for an update before getting to your last request; please send it again.";
pub const KEEP_SECS: f64 = 86400.0;

const PAST_ORDERS_LIMIT: usize = 20;
const PAST_ORDERS_PAGES: usize = 3;
const SEARCH_FETCH_LIMIT: usize = 24;
const MAX_ALERTED: usize = 1024;
const MAX_WANTS_SETUP: usize = 512;
const WANTS_SETUP_TTL_SECS: i64 = 24 * 3600;
const UNAPPROVED_ID_COOLDOWN_SECS: i64 = 60;
const UNAPPROVED_INVITE_COOLDOWN_SECS: i64 = 60;

/// One-time reply keyboard offering to connect a shop account.
pub fn connect_button() -> Value {
    json!({
        "keyboard": [[{"text": CONNECT}]],
        "resize_keyboard": true,
        "one_time_keyboard": true,
    })
}

/// Persistent reply keyboard requesting the user's phone number during `/setup`.
pub fn share_phone() -> Value {
    json!({
        "keyboard": [[{"text": "📱 Share my phone number", "request_contact": true}]],
        "resize_keyboard": true,
        "is_persistent": true,
    })
}

/// Reply markup removing any open custom keyboard.
pub fn no_keyboard() -> Value {
    json!({ "remove_keyboard": true })
}

/// Inline button to place a household's waiting basket immediately.
pub fn order_now(hh: &Household) -> Vec<Button> {
    vec![("🛒 Order now".to_string(), format!("now:{}", hh.id))]
}

fn round1(secs: f64) -> f64 {
    round_decimals(secs, 1)
}

fn parse_rupees(text: &str) -> Result<f64, ()> {
    let value: f64 = text.trim().parse().map_err(|_| ())?;
    if value > 0.0 && value.is_finite() {
        Ok(value)
    } else {
        Err(())
    }
}

fn format_items(items: &[(String, Qty)]) -> String {
    items
        .iter()
        .map(|(k, q)| format!("{k} {}", shown(q)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn basket_text(hh: &Household) -> String {
    let (rows, total, unpriced) = orders::priced(hh);
    if rows.is_empty() {
        return String::new();
    }
    let mut lines = Vec::with_capacity(rows.len() + 3);
    lines.push("🧺 Your basket".to_string());
    for (text, _) in rows {
        lines.push(format!("• {text}"));
    }
    lines.push(String::new());
    let mut total_line = if unpriced > 0 {
        format!("Total ₹{} + {unpriced} without a price", fmt_g(total))
    } else {
        format!("Total ₹{}", fmt_g(total))
    };
    if unpriced == 0 && total < hh.min_order {
        total_line.push_str(&format!(" (orders start at ₹{})", fmt_g(hh.min_order)));
    }
    if let Some((_, label)) = hh.ledger().address() {
        total_line.push_str(&format!("\nDelivering to {label}"));
    }
    lines.push(total_line);
    lines.join("\n")
}

fn base_name(text: &str) -> String {
    normalize(&strip_quantity(text))
}

fn address_label(address: &str) -> &str {
    match address.split_once(':') {
        Some((label, _)) if !label.trim().is_empty() => label.trim(),
        _ if address.is_empty() => "",
        _ => "saved address",
    }
}

/// Tracks per-key expiry timestamps so entries with different TTLs can share one map
/// without shorter-TTL checks evicting longer-TTL entries.
fn prune_and_insert_ts<K: Eq + std::hash::Hash + Clone>(
    map: &mut HashMap<K, NaiveDateTime>,
    key: K,
    now: NaiveDateTime,
    ttl_secs: i64,
    max_len: usize,
) -> bool {
    map.retain(|_, expires_at| *expires_at > now);
    if map.contains_key(&key) {
        return false;
    }
    if map.len() >= max_len
        && let Some(soonest) = map
            .iter()
            .min_by_key(|(_, expires_at)| *expires_at)
            .map(|(k, _)| k.clone())
    {
        map.remove(&soonest);
    }
    map.insert(key, now + chrono::Duration::seconds(ttl_secs));
    true
}

fn choice_image(choice: &Choice) -> Option<&str> {
    choice
        .sizes
        .iter()
        .find(|p| !p.image.is_empty())
        .map(|p| p.image.as_str())
}

fn touch_heartbeat(path: &Path) {
    if let Ok(file) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
    {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn cb_chat_and_msg_id(cb: &Value) -> (Option<i64>, Option<i64>) {
    let msg = cb.get("message");
    let chat_id = msg
        .and_then(|m| m.get("chat"))
        .and_then(|c| c.get("id"))
        .and_then(Value::as_i64);
    let msg_id = msg
        .and_then(|m| m.get("message_id"))
        .and_then(Value::as_i64);
    (chat_id, msg_id)
}

fn user_first_name(user: Option<&Map<String, Value>>) -> &str {
    user.and_then(|u| u.get("first_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn user_username(user: Option<&Map<String, Value>>) -> Option<&str> {
    user.and_then(|u| u.get("username"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Far more than usual of an item, until the user confirms the quantity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub item: String,
    pub asked: Qty,
    pub usual: Qty,
    pub change: bool,
    pub ids: Vec<Option<i64>>,
}

impl Check {
    pub fn to_value(&self) -> Value {
        json!([self.item, self.asked, self.usual, self.change, self.ids])
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let arr = v.as_array()?;
        if arr.len() != 5 {
            return None;
        }
        let item = arr[0].as_str()?.to_string();
        let asked: Qty = serde_json::from_value(arr[1].clone()).ok()?;
        let usual: Qty = serde_json::from_value(arr[2].clone()).ok()?;
        let change = arr[3].as_bool()?;
        let ids: Vec<Option<i64>> = serde_json::from_value(arr[4].clone()).ok()?;
        Some(Self {
            item,
            asked,
            usual,
            change,
            ids,
        })
    }
}

/// An open product-selection ask within a `Picking` session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub spoken: String,
    pub qty: Qty,
    pub choices: Vec<Choice>,
    pub ids: Vec<Option<i64>>,
}

impl Ask {
    pub fn to_value(&self) -> Value {
        let choices: Vec<Value> = self.choices.iter().map(Choice::to_value).collect();
        json!([self.spoken, self.qty, choices, self.ids])
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let arr = v.as_array()?;
        if arr.len() != 4 {
            return None;
        }
        let spoken = arr[0].as_str()?.to_string();
        let qty: Qty = serde_json::from_value(arr[1].clone()).ok()?;
        let choices: Vec<Choice> = arr[2]
            .as_array()?
            .iter()
            .map(Choice::from_value)
            .collect::<Option<Vec<_>>>()?;
        let ids: Vec<Option<i64>> = serde_json::from_value(arr[3].clone()).ok()?;
        Some(Self {
            spoken,
            qty,
            choices,
            ids,
        })
    }
}

/// Open product picks and quantity checks in a chat; settled items wait until all are answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Picking {
    pub chat_id: i64,
    pub household: String,
    pub asks: IndexMap<usize, Ask>,
    pub checks: IndexMap<usize, Check>,
    pub picked: Vec<(String, Qty)>,
    pub changed: Vec<(String, Qty)>,
    pub started: f64,
    pub when: String,
    pub address: Option<(String, String)>,
    pub numbered: usize,
}

impl Picking {
    pub fn new(chat_id: i64, household: impl Into<String>) -> Self {
        Self {
            chat_id,
            household: household.into(),
            asks: IndexMap::new(),
            checks: IndexMap::new(),
            picked: Vec::new(),
            changed: Vec::new(),
            started: now_epoch_secs(),
            when: "hold".to_string(),
            address: None,
            numbered: 0,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut asks = Map::new();
        for (n, ask) in &self.asks {
            asks.insert(n.to_string(), ask.to_value());
        }
        let mut checks = Map::new();
        for (n, check) in &self.checks {
            checks.insert(n.to_string(), check.to_value());
        }
        let address = match &self.address {
            Some((id, label)) => json!([id, label]),
            None => json!([]),
        };
        json!({
            "chat_id": self.chat_id,
            "household": self.household,
            "asks": asks,
            "checks": checks,
            "picked": self.picked,
            "changed": self.changed,
            "started": self.started,
            "when": self.when,
            "address": address,
            "numbered": self.numbered,
        })
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let chat_id = obj.get("chat_id")?.as_i64()?;
        let household = obj.get("household")?.as_str()?.to_string();
        let asks_obj = obj.get("asks")?.as_object()?;
        let mut asks = IndexMap::with_capacity(asks_obj.len());
        for (k, av) in asks_obj {
            let n: usize = k.parse().ok()?;
            asks.insert(n, Ask::from_value(av)?);
        }
        let checks_obj = obj.get("checks")?.as_object()?;
        let mut checks = IndexMap::with_capacity(checks_obj.len());
        for (k, cv) in checks_obj {
            let n: usize = k.parse().ok()?;
            checks.insert(n, Check::from_value(cv)?);
        }
        let picked: Vec<(String, Qty)> = serde_json::from_value(obj.get("picked")?.clone()).ok()?;
        let changed: Vec<(String, Qty)> =
            serde_json::from_value(obj.get("changed")?.clone()).ok()?;
        let started = obj.get("started")?.as_f64()?;
        let when = obj.get("when")?.as_str()?.to_string();
        let addr_arr = obj.get("address")?.as_array()?;
        let address = match addr_arr.as_slice() {
            [] => None,
            [a, b] => Some((a.as_str()?.to_string(), b.as_str()?.to_string())),
            _ => return None,
        };
        let numbered = obj.get("numbered")?.as_u64()? as usize;
        Some(Self {
            chat_id,
            household,
            asks,
            checks,
            picked,
            changed,
            started,
            when,
            address,
            numbered,
        })
    }
}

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
            transcribe: Arc::new(GeminiTranscriber::with_http(
                cfg.gemini_api_key.clone(),
                http.clone(),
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

enum JobError {
    Shop(ShopError),
    Other { kind: String, status: Option<u16> },
}

impl JobError {
    fn from_panic(_payload: Box<dyn std::any::Any + Send>) -> Self {
        Self::Other {
            kind: "RuntimeError".to_string(),
            status: None,
        }
    }
}

impl From<ShopError> for JobError {
    fn from(err: ShopError) -> Self {
        Self::Shop(err)
    }
}

impl From<IntentError> for JobError {
    fn from(err: IntentError) -> Self {
        let status = match &err {
            IntentError::Api { status, .. } => Some(*status),
            _ => None,
        };
        Self::Other {
            kind: err.kind().to_string(),
            status,
        }
    }
}

impl From<TelegramError> for JobError {
    fn from(_err: TelegramError) -> Self {
        Self::Other {
            kind: "TelegramError".to_string(),
            status: None,
        }
    }
}

impl From<SpeechError> for JobError {
    fn from(err: SpeechError) -> Self {
        let status = match &err {
            SpeechError::Api { status, .. } => Some(*status),
            _ => None,
        };
        Self::Other {
            kind: err.kind().to_string(),
            status,
        }
    }
}

enum SetupError {
    Stopped(String),
    Shop(ShopError),
    Unexpected,
}

impl From<ShopError> for SetupError {
    fn from(err: ShopError) -> Self {
        Self::Shop(err)
    }
}

enum Job {
    Health {
        admin_id: i64,
    },
    Clear {
        chat_id: i64,
        household_id: String,
    },
    ResetCmd {
        chat_id: i64,
        household_id: String,
        arg: String,
    },
    Voice {
        chat_id: i64,
        uid: i64,
        household_id: String,
        file_id: String,
    },
    Handle {
        chat_id: i64,
        uid: i64,
        household_id: String,
        text: String,
    },
    AnswerOthers {
        chat_id: i64,
        by_uid: Option<i64>,
        message_id: i64,
        household_id: String,
        yes: bool,
    },
    ResetButton {
        chat_id: i64,
        message_id: i64,
        household_id: String,
        key: String,
    },
    Order {
        chat_id: i64,
        by_uid: Option<i64>,
        household_id: String,
        items: Vec<(String, Qty)>,
        when: String,
    },
    Settled {
        chat_id: i64,
        by_uid: Option<i64>,
        household_id: String,
        picking: Box<Picking>,
    },
    Release {
        chat_id: i64,
        by_uid: Option<i64>,
        household_id: String,
        token: u64,
    },
    DropMember {
        chat_id: i64,
        household_id: String,
        member: i64,
    },
    Join {
        chat_id: i64,
        uid: i64,
        name: String,
        code: String,
    },
    Custom {
        chat_id: i64,
        name: &'static str,
        func: Box<dyn FnOnce() + Send>,
    },
}

impl Job {
    fn name(&self) -> &'static str {
        match self {
            Job::Health { .. } => "health",
            Job::Clear { .. } => "clear",
            Job::ResetCmd { .. } => "reset_cmd",
            Job::Voice { .. } => "voice",
            Job::Handle { .. } => "handle",
            Job::AnswerOthers { .. } => "answer_others",
            Job::ResetButton { .. } => "reset_button",
            Job::Order { .. } => "order",
            Job::Settled { .. } => "settled",
            Job::Release { .. } => "release",
            Job::DropMember { .. } => "drop",
            Job::Join { .. } => "join",
            Job::Custom { name, .. } => name,
        }
    }

    fn chat_id(&self) -> i64 {
        match self {
            Job::Health { admin_id } => *admin_id,
            Job::Clear { chat_id, .. }
            | Job::ResetCmd { chat_id, .. }
            | Job::Voice { chat_id, .. }
            | Job::Handle { chat_id, .. }
            | Job::AnswerOthers { chat_id, .. }
            | Job::ResetButton { chat_id, .. }
            | Job::Order { chat_id, .. }
            | Job::Settled { chat_id, .. }
            | Job::Release { chat_id, .. }
            | Job::DropMember { chat_id, .. }
            | Job::Join { chat_id, .. }
            | Job::Custom { chat_id, .. } => *chat_id,
        }
    }

    fn household_id(&self) -> Option<&str> {
        match self {
            Job::Health { .. } | Job::Join { .. } | Job::Custom { .. } => None,
            Job::Clear { household_id, .. }
            | Job::ResetCmd { household_id, .. }
            | Job::Voice { household_id, .. }
            | Job::Handle { household_id, .. }
            | Job::AnswerOthers { household_id, .. }
            | Job::ResetButton { household_id, .. }
            | Job::Order { household_id, .. }
            | Job::Settled { household_id, .. }
            | Job::Release { household_id, .. }
            | Job::DropMember { household_id, .. } => Some(household_id.as_str()),
        }
    }
}

struct JobQueueState {
    queue: VecDeque<(Job, LogContext)>,
    running: Option<Option<String>>,
    running_join_uid: Option<i64>,
    unfinished: usize,
    closed: bool,
}

struct JobQueue {
    state: Mutex<JobQueueState>,
    has_item: Condvar,
    all_done: Condvar,
}

impl JobQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(JobQueueState {
                queue: VecDeque::new(),
                running: None,
                running_join_uid: None,
                unfinished: 0,
                closed: false,
            }),
            has_item: Condvar::new(),
            all_done: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, JobQueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push(&self, job: Job, ctx: LogContext) {
        let _ = self.try_push(job, ctx, None);
    }

    fn try_push(&self, job: Job, ctx: LogContext, per_household_limit: Option<usize>) -> bool {
        let mut st = self.lock();
        if let Some(limit) = per_household_limit
            && let Some(hid) = job.household_id()
        {
            let pending = st
                .queue
                .iter()
                .filter(|(j, _)| j.household_id() == Some(hid))
                .count();
            if pending >= limit {
                return false;
            }
        }
        st.queue.push_back((job, ctx));
        st.unfinished += 1;
        self.has_item.notify_one();
        true
    }

    fn try_push_join(&self, job: Job, ctx: LogContext, max_pending_joins: usize) -> bool {
        let Job::Join { uid, .. } = &job else {
            return false;
        };
        let mut st = self.lock();
        let pending_joins = st
            .queue
            .iter()
            .filter(|(j, _)| matches!(j, Job::Join { .. }))
            .count();
        let already_pending = st.running_join_uid == Some(*uid)
            || st
                .queue
                .iter()
                .any(|(j, _)| matches!(j, Job::Join { uid: existing, .. } if existing == uid));
        if already_pending || pending_joins >= max_pending_joins {
            return false;
        }
        st.queue.push_back((job, ctx));
        st.unfinished += 1;
        self.has_item.notify_one();
        true
    }

    fn pop(&self) -> Option<(Job, LogContext)> {
        let mut st = self.lock();
        while st.queue.is_empty() && !st.closed {
            st = self.has_item.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        let item = st.queue.pop_front()?;
        st.running = Some(item.0.household_id().map(str::to_string));
        st.running_join_uid = match &item.0 {
            Job::Join { uid, .. } => Some(*uid),
            _ => None,
        };
        Some(item)
    }

    fn task_done(&self) {
        let mut st = self.lock();
        st.running = None;
        st.running_join_uid = None;
        st.unfinished = st.unfinished.saturating_sub(1);
        if st.unfinished == 0 {
            self.all_done.notify_all();
        }
    }

    fn is_busy_for(&self, hid: &str) -> bool {
        let st = self.lock();
        if let Some(ref active) = st.running
            && active.as_deref().is_none_or(|h| h == hid)
        {
            return true;
        }
        st.queue
            .iter()
            .any(|(j, _)| j.household_id().is_none_or(|h| h == hid))
    }

    fn unfinished_tasks(&self) -> usize {
        self.lock().unfinished
    }

    fn join(&self) {
        let mut st = self.lock();
        while st.unfinished > 0 {
            st = self.all_done.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close(&self) {
        let mut st = self.lock();
        st.closed = true;
        self.has_item.notify_all();
    }
}

struct TaskDoneGuard<'a>(&'a JobQueue);

impl Drop for TaskDoneGuard<'_> {
    fn drop(&mut self) {
        self.0.task_done();
    }
}

struct HoldHandle {
    token: u64,
    cancelled: Arc<(Mutex<bool>, Condvar)>,
}

impl HoldHandle {
    fn cancel(&self) {
        let (lock, cvar) = &*self.cancelled;
        let mut flag = lock.lock().unwrap_or_else(|e| e.into_inner());
        *flag = true;
        cvar.notify_all();
    }
}

struct SetupReplyEntry {
    token: u64,
    tx: Sender<Option<Value>>,
}

struct BotState {
    offset: Option<i64>,
    picking: IndexMap<String, Picking>,
    holds: HashMap<String, HoldHandle>,
    hold_by: BTreeMap<String, i64>,
    replies: HashMap<i64, SetupReplyEntry>,
    wants_setup: HashMap<i64, (String, NaiveDateTime)>,
    alerted: HashMap<(i64, String), NaiveDateTime>,
    unapproved_replied: HashMap<(i64, &'static str), NaiveDateTime>,
    reconnected: BTreeMap<String, i64>,
    username: String,
}

struct BotInner {
    cfg: Config,
    deps: BotDeps,
    accounts: Accounts,
    jobs: JobQueue,
    stopping: Arc<AtomicBool>,
    stop_cvar: (Mutex<bool>, Condvar),
    saved: PathBuf,
    bot_id: String,
    state: Mutex<BotState>,
    next_token: AtomicU64,
    worker_started: AtomicBool,
}

impl BotInner {
    fn new(cfg: Config, deps: BotDeps) -> Self {
        let accounts = Accounts::new(&cfg.data_dir, cfg.admin_id);
        let saved_path = cfg.data_dir.join("bot.json");
        let saved = store::try_read_map(&saved_path).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "saved bot state unreadable");
            Map::new()
        });
        let bot_id = cfg
            .telegram_token
            .split(':')
            .next()
            .unwrap_or("")
            .to_string();
        let now = now_epoch_secs();
        let saved_at = saved.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let same_bot = saved.get("bot").and_then(Value::as_str) == Some(bot_id.as_str());
        let fresh = (now - saved_at) < KEEP_SECS && same_bot;
        let offset = if fresh {
            saved.get("offset").and_then(Value::as_i64)
        } else {
            None
        };
        let mut picking = IndexMap::new();
        if fresh && let Some(map) = saved.get("picking").and_then(Value::as_object) {
            for (pid, pval) in map {
                match Picking::from_value(pval) {
                    Some(p) if (now - p.started) < KEEP_SECS => {
                        picking.insert(pid.clone(), p);
                    }
                    Some(_) => {}
                    None => {
                        tracing::warn!("saved pick dropped");
                    }
                }
            }
        }
        // Survives past `KEEP_SECS` so quiet periods > 24h don't re-send `RECONNECT` on restart.
        let mut reconnected = BTreeMap::new();
        if same_bot && let Some(map) = saved.get("reconnected").and_then(Value::as_object) {
            for (hid, owner) in map {
                if let Some(uid) = owner.as_i64() {
                    reconnected.insert(hid.clone(), uid);
                }
            }
        }
        let mut hold_by = BTreeMap::new();
        if fresh && let Some(map) = saved.get("hold_by").and_then(Value::as_object) {
            for (hid, initiator) in map {
                if let Some(uid) = initiator.as_i64() {
                    hold_by.insert(hid.clone(), uid);
                }
            }
        }
        Self {
            cfg,
            deps,
            accounts,
            jobs: JobQueue::new(),
            stopping: Arc::new(AtomicBool::new(false)),
            stop_cvar: (Mutex::new(false), Condvar::new()),
            saved: saved_path,
            bot_id,
            state: Mutex::new(BotState {
                offset,
                picking,
                holds: HashMap::new(),
                hold_by,
                replies: HashMap::new(),
                wants_setup: HashMap::new(),
                alerted: HashMap::new(),
                unapproved_replied: HashMap::new(),
                reconnected,
                username: String::new(),
            }),
            next_token: AtomicU64::new(1),
            worker_started: AtomicBool::new(false),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, BotState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn alloc_token(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::SeqCst)
    }

    fn cancel_pending(&self) {
        let senders: Vec<Sender<Option<Value>>> = {
            let st = self.lock_state();
            for handle in st.holds.values() {
                handle.cancel();
            }
            st.replies.values().map(|e| e.tx.clone()).collect()
        };
        for tx in senders {
            let _ = tx.send(None);
        }
    }

    fn signal_stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let (lock, cvar) = &self.stop_cvar;
        let mut flag = lock.lock().unwrap_or_else(|e| e.into_inner());
        *flag = true;
        cvar.notify_all();
    }

    fn start_worker(self: &Arc<Self>) {
        if self.worker_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        thread::spawn(move || me.worker_loop());
    }

    fn run_loop(self: &Arc<Self>, install_sigterm: bool) {
        let sig_id = if install_sigterm {
            signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&self.stopping))
                .ok()
        } else {
            None
        };

        let username = self
            .deps
            .tg
            .setup(NAME, COMMANDS, DESCRIPTION, SHORT)
            .expect("telegram setup failed");
        self.lock_state().username = username.clone();
        tracing::info!(
            bot_username = %username,
            households = self.accounts.all().len(),
            "bot started"
        );

        self.resume();

        self.start_worker();
        {
            let me = Arc::clone(self);
            thread::spawn(move || me.daily_loop());
        }

        let heartbeat = Path::new(HEARTBEAT_PATH);
        while !self.stopping.load(Ordering::SeqCst) {
            touch_heartbeat(heartbeat);
            let offset = self.lock_state().offset;
            match self.deps.tg.updates(offset) {
                Ok(updates) => {
                    for update in updates {
                        let Some(update_id) = update.get("update_id").and_then(Value::as_i64)
                        else {
                            continue;
                        };
                        self.lock_state().offset = Some(update_id + 1);
                        logs::clear_context();
                        self.save();
                        logs::bind_context("update_id", update_id);
                        let res = catch_unwind(AssertUnwindSafe(|| {
                            if let Some(msg) = update.get("message") {
                                self.on_message(msg);
                            } else if let Some(cb) = update.get("callback_query") {
                                self.on_button(cb);
                            }
                        }));
                        if res.is_err() {
                            tracing::error!("update failed");
                        }
                    }
                }
                Err(e) => {
                    logs::clear_context();
                    tracing::warn!(error = %e, "telegram polling failed");
                    let (lock, cvar) = &self.stop_cvar;
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = cvar.wait_timeout_while(guard, Duration::from_secs(5), |stopped| {
                        !*stopped && !self.stopping.load(Ordering::SeqCst)
                    });
                }
            }
        }

        self.drain();

        if let Some(id) = sig_id {
            signal_hook::low_level::unregister(id);
        }
    }

    fn drain(&self) {
        logs::clear_context();
        tracing::info!(jobs = self.jobs.unfinished_tasks(), "stopping");
        self.cancel_pending();
        self.jobs.join();
        tracing::info!("stopped");
    }

    /// Holds the state lock through `store::write` so an older state never lands last; never raises.
    fn save(&self) {
        let st = self.lock_state();
        let mut picking = Map::with_capacity(st.picking.len());
        for (pid, p) in &st.picking {
            picking.insert(pid.clone(), p.to_value());
        }
        let payload = json!({
            "bot": self.bot_id,
            "offset": st.offset,
            "at": now_epoch_secs(),
            "picking": picking,
            "reconnected": st.reconnected,
            "hold_by": st.hold_by,
        });
        if let Err(e) = store::write(&self.saved, &payload) {
            tracing::error!(error = %e, "bot state not saved");
        }
    }

    fn resume(self: &Arc<Self>) {
        let households = self.accounts.all();
        let active: HashSet<&str> = households.iter().map(|hh| hh.id.as_str()).collect();
        let mut dirty = {
            let mut st = self.lock_state();
            let before = st.reconnected.len() + st.hold_by.len();
            st.reconnected
                .retain(|hid, _| active.contains(hid.as_str()));
            st.hold_by.retain(|hid, _| active.contains(hid.as_str()));
            st.reconnected.len() + st.hold_by.len() != before
        };

        for hh in households {
            logs::with_bound("household_id", hh.id.clone(), || {
                if hh.address_id.is_empty() {
                    let already =
                        self.lock_state().reconnected.get(&hh.id).copied() == Some(hh.owner);
                    if !already {
                        self.alert(hh.owner, RECONNECT, None);
                        self.lock_state()
                            .reconnected
                            .insert(hh.id.clone(), hh.owner);
                        dirty = true;
                    }
                } else if self.lock_state().reconnected.remove(&hh.id).is_some() {
                    dirty = true;
                }
                for o in hh.ledger().interrupted() {
                    let total = o.total.unwrap_or(0.0);
                    tracing::warn!(total = total, at = %o.at, "interrupted order found");
                    let text = format!(
                        "⚠️ An order (₹{}, {}) was interrupted while being placed. Check the shop's app; it was NOT retried.",
                        fmt_g(total),
                        o.at
                    );
                    if self.tell(hh.owner, &text).is_some() {
                        hh.ledger().finish(&o.id, "unknown");
                    }
                }
                let Some((chat_id, until)) = hh.ledger().hold() else {
                    if self.lock_state().hold_by.remove(&hh.id).is_some() {
                        dirty = true;
                    }
                    return;
                };
                let by_uid = self.lock_state().hold_by.get(&hh.id).copied();
                let now = Local::now().naive_local();
                if now - until < chrono::Duration::seconds(STALE_SECS) {
                    let rem_ms = (until - now).num_milliseconds().max(0) as u64;
                    self.hold(chat_id, by_uid, &hh, Duration::from_millis(rem_ms));
                } else {
                    hh.ledger().set_hold(None);
                    if self.lock_state().hold_by.remove(&hh.id).is_some() {
                        dirty = true;
                    }
                    let text = format!(
                        "⏸ I was offline, so the order due at {} wasn't placed. {KEPT}",
                        until.format("%H:%M")
                    );
                    let to = self.chat_for(&hh, chat_id, by_uid);
                    self.offer_now(to, &hh, &text);
                }
            });
        }

        if dirty {
            self.save();
        }
    }

    fn queue(&self, job: Job) {
        self.jobs.push(job, logs::get_context());
    }

    fn try_queue(&self, chat_id: i64, job: Job) -> bool {
        if self
            .jobs
            .try_push(job, logs::get_context(), Some(MAX_QUEUED_PER_HOUSEHOLD))
        {
            true
        } else {
            tracing::warn!("job queue full");
            self.tell(
                chat_id,
                "Too many requests in progress; please wait a moment.",
            );
            false
        }
    }

    fn worker_loop(self: &Arc<Self>) {
        while let Some((job, ctx)) = self.jobs.pop() {
            let _done = TaskDoneGuard(&self.jobs);
            let name = job.name();
            let chat_id = job.chat_id();
            let is_settled = matches!(job, Job::Settled { .. });
            let is_release = matches!(job, Job::Release { .. });

            logs::clear_context();
            logs::set_context(ctx);
            logs::bind_context("job", name);

            let household = match job.household_id() {
                Some(hid) => match self.accounts.get(hid) {
                    Some(hh) => {
                        logs::bind_context("household_id", hh.id.clone());
                        Some(hh)
                    }
                    None => {
                        tracing::info!(reason = "household gone", "job dropped");
                        continue;
                    }
                },
                None => None,
            };

            if self.stopping.load(Ordering::SeqCst) && !is_settled {
                tracing::info!(reason = "restarting", "job dropped");
                if !is_release {
                    self.tell(chat_id, NOT_REACHED);
                }
                continue;
            }

            let started = Instant::now();
            let outcome = match catch_unwind(AssertUnwindSafe(|| self.run_job(job, household))) {
                Ok(res) => res,
                Err(payload) => Err(JobError::from_panic(payload)),
            };
            match outcome {
                Ok(()) => {
                    tracing::info!(
                        seconds = round1(started.elapsed().as_secs_f64()),
                        "job done"
                    );
                }
                Err(JobError::Shop(e)) => {
                    tracing::warn!(error = %e.logged, "job stopped by the shop");
                    self.tell(chat_id, &format!("❌ Couldn't order: {e}."));
                }
                Err(JobError::Other { kind, status }) => {
                    if let Some(status) = status {
                        tracing::error!(kind = %kind, status = status, "job failed");
                    } else {
                        tracing::error!(kind = %kind, "job failed");
                    }
                    self.tell(
                        chat_id,
                        "Something went wrong. Nothing was ordered unless you got a ✅.",
                    );
                    self.alert(
                        self.cfg.admin_id,
                        &format!("⚠️ Bot error in {name}: {kind}. Check logs."),
                        None,
                    );
                }
            }
        }
    }

    fn run_job(self: &Arc<Self>, job: Job, household: Option<Household>) -> Result<(), JobError> {
        match job {
            Job::Health { .. } => {
                self.health();
                Ok(())
            }
            Job::Clear { chat_id, .. } => {
                let hh = household.expect("household resolved");
                self.clear(chat_id, &hh);
                Ok(())
            }
            Job::ResetCmd { chat_id, arg, .. } => {
                let hh = household.expect("household resolved");
                self.reset_cmd(chat_id, &hh, &arg)
            }
            Job::Voice {
                chat_id,
                uid,
                file_id,
                ..
            } => {
                let hh = household.expect("household resolved");
                self.voice(chat_id, uid, hh, &file_id)
            }
            Job::Handle {
                chat_id, uid, text, ..
            } => {
                let hh = household.expect("household resolved");
                self.handle(chat_id, uid, hh, &text)
            }
            Job::AnswerOthers {
                chat_id,
                by_uid,
                message_id,
                yes,
                ..
            } => {
                let hh = household.expect("household resolved");
                self.answer_others(chat_id, by_uid, message_id, &hh, yes)
            }
            Job::ResetButton {
                chat_id,
                message_id,
                key,
                ..
            } => {
                let hh = household.expect("household resolved");
                self.reset_button(chat_id, message_id, &hh, &key)
            }
            Job::Order {
                chat_id,
                by_uid,
                items,
                when,
                ..
            } => {
                let hh = household.expect("household resolved");
                self.order(chat_id, by_uid, &hh, &items, &when, None)
            }
            Job::Settled {
                chat_id,
                by_uid,
                picking,
                ..
            } => {
                let hh = household.expect("household resolved");
                self.settled(chat_id, by_uid, &hh, *picking)
            }
            Job::Release {
                chat_id,
                by_uid,
                token,
                ..
            } => {
                let hh = household.expect("household resolved");
                self.release(chat_id, by_uid, &hh, token)
            }
            Job::DropMember {
                chat_id, member, ..
            } => {
                let hh = household.expect("household resolved");
                self.drop_member(chat_id, &hh, member);
                Ok(())
            }
            Job::Join {
                chat_id,
                uid,
                name,
                code,
            } => {
                self.complete_join(chat_id, uid, &name, &code);
                Ok(())
            }
            Job::Custom { func, .. } => {
                func();
                Ok(())
            }
        }
    }

    fn daily_loop(&self) {
        let hour = self.cfg.health_hour.min(23);
        let next_after = |now: NaiveDateTime| {
            let today = now
                .date()
                .and_hms_opt(hour, 0, 0)
                .expect("valid health check hour");
            if today > now {
                today
            } else {
                today + chrono::Duration::days(1)
            }
        };
        let mut next_run = next_after(Local::now().naive_local());
        loop {
            loop {
                let now = Local::now().naive_local();
                let Ok(wait) = (next_run - now).to_std() else {
                    break;
                };
                if wait.is_zero() {
                    break;
                }
                let (lock, cvar) = &self.stop_cvar;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let (guard, _) = cvar
                    .wait_timeout_while(guard, wait, |stopped| {
                        !*stopped && !self.stopping.load(Ordering::SeqCst)
                    })
                    .unwrap_or_else(|e| e.into_inner());
                if *guard || self.stopping.load(Ordering::SeqCst) {
                    return;
                }
            }
            self.queue(Job::Health {
                admin_id: self.cfg.admin_id,
            });
            let anchor = Local::now().naive_local().max(next_run);
            next_run = next_after(anchor);
        }
    }

    fn health(&self) {
        self.sweep_expired_picking();
        for hh in self.accounts.all() {
            logs::with_bound("household_id", hh.id.clone(), || {
                if hh.address_id.is_empty() {
                    tracing::info!(reason = "not connected", "health check skipped");
                    return;
                }
                match catch_unwind(AssertUnwindSafe(|| {
                    orders::check(&hh, self.deps.shop.as_ref())
                })) {
                    Ok(Ok(())) => tracing::info!("health check ok"),
                    Ok(Err(e)) if e.text == shop::NOT_CONNECTED => {
                        tracing::info!(reason = "not connected", "health check skipped");
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(error = %e.logged, "health check failed");
                        self.alert(
                            hh.owner,
                            &format!("⚠️ Daily check of your shop account failed: {e}."),
                            None,
                        );
                    }
                    Err(_) => {
                        tracing::error!("health check failed");
                    }
                }
            });
        }
    }

    fn say(
        &self,
        chat_id: i64,
        text: &str,
        buttons: Option<&[Button]>,
        markup: Option<&Value>,
        entities: Option<&[Value]>,
    ) -> Option<i64> {
        match self.deps.tg.send(chat_id, text, buttons, markup, entities) {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::warn!(to_chat_id = chat_id, error = %e, "telegram send failed");
                None
            }
        }
    }

    fn tell(&self, chat_id: i64, text: &str) -> Option<i64> {
        self.say(chat_id, text, None, None, None)
    }

    fn alert(&self, uid: i64, text: &str, buttons: Option<&[Button]>) {
        self.alert_keyed(uid, text, text, buttons);
    }

    fn alert_keyed(&self, uid: i64, key: &str, text: &str, buttons: Option<&[Button]>) {
        let now = Local::now().naive_local();
        let should_send = {
            let mut st = self.lock_state();
            prune_and_insert_ts(
                &mut st.alerted,
                (uid, key.to_string()),
                now,
                ALERT_REPEAT_SECS,
                MAX_ALERTED,
            )
        };
        if should_send {
            self.say(uid, text, buttons, None, None);
        }
    }

    fn allow_unapproved_reply(&self, uid: i64, kind: &'static str, window_secs: i64) -> bool {
        let now = Local::now().naive_local();
        let mut st = self.lock_state();
        prune_and_insert_ts(
            &mut st.unapproved_replied,
            (uid, kind),
            now,
            window_secs,
            MAX_ALERTED,
        )
    }

    fn record_wants_setup(&self, uid: i64, name: &str) {
        let now = Local::now().naive_local();
        let ttl = chrono::Duration::seconds(WANTS_SETUP_TTL_SECS);
        let mut st = self.lock_state();
        st.wants_setup.retain(|_, (_, ts)| now - *ts < ttl);
        if st.wants_setup.contains_key(&uid) || st.wants_setup.len() < MAX_WANTS_SETUP {
            st.wants_setup.insert(uid, (name.to_string(), now));
        }
    }

    fn take_wants_setup(&self, uid: i64) -> Option<String> {
        let now = Local::now().naive_local();
        let ttl = chrono::Duration::seconds(WANTS_SETUP_TTL_SECS);
        let mut st = self.lock_state();
        st.wants_setup.retain(|_, (_, ts)| now - *ts < ttl);
        st.wants_setup.remove(&uid).map(|(name, _)| name)
    }

    fn on_message(self: &Arc<Self>, msg: &Value) {
        let Some(chat) = msg.get("chat").and_then(Value::as_object) else {
            return;
        };
        let Some(chat_id) = chat.get("id").and_then(Value::as_i64) else {
            return;
        };
        let user = msg.get("from").and_then(Value::as_object);
        let Some(uid) = user.and_then(|u| u.get("id")).and_then(Value::as_i64) else {
            return;
        };
        let text = msg.get("text").and_then(Value::as_str).unwrap_or("").trim();
        let private = chat.get("type").and_then(Value::as_str) == Some("private");

        logs::bind_context("user_id", uid);
        logs::bind_context("chat_id", chat_id);
        if let Some(mid) = msg.get("message_id").and_then(Value::as_i64) {
            logs::bind_context("message_id", mid);
        }

        if private {
            let reply_tx = self.lock_state().replies.get(&uid).map(|e| e.tx.clone());
            if let Some(tx) = reply_tx {
                tracing::info!("setup answer received");
                let _ = tx.send(Some(msg.clone()));
                return;
            }
        }

        let (cmd_raw, arg) = if text == CONNECT {
            ("/setup", "")
        } else if let Some((c, a)) = text.split_once(' ') {
            (c, a)
        } else {
            (text, "")
        };
        let command = if cmd_raw.starts_with('/') {
            cmd_raw.split('@').next().unwrap_or("")
        } else {
            ""
        };

        let voice = msg
            .get("voice")
            .filter(|v| !v.is_null())
            .or_else(|| msg.get("audio").filter(|v| !v.is_null()));
        let kind = if voice.is_some() {
            "voice"
        } else if command.is_empty() {
            if !text.is_empty() { "text" } else { "other" }
        } else if COMMANDS.iter().any(|(c, _)| *c == &command[1..])
            || command == "/start"
            || command == "/id"
            || SETTINGS_SPEC.iter().any(|(c, _)| *c == command)
        {
            command
        } else {
            "unknown command"
        };
        tracing::info!(kind = kind, private = private, "message received");

        if command == "/id" {
            if self.accounts.allowed(uid)
                || self.allow_unapproved_reply(uid, "id", UNAPPROVED_ID_COOLDOWN_SECS)
            {
                self.tell(chat_id, &format!("Your Telegram id is {uid}."));
            }
            return;
        }
        if command == "/start" && !arg.is_empty() {
            self.join(chat_id, uid, user_first_name(user), arg, false);
            return;
        }
        if !self.accounts.allowed(uid) {
            if private {
                let first_name = user_first_name(user);
                if command == "/setup" {
                    self.record_wants_setup(uid, first_name);
                }
                if self.allow_unapproved_reply(uid, "welcome", ALERT_REPEAT_SECS) {
                    let display_name = if first_name.is_empty() {
                        "there"
                    } else {
                        first_name
                    };
                    self.tell(
                        chat_id,
                        &format!(
                            "👋 Hi {display_name}! I order groceries from a voice note or a quick text.\n\nI'm invite-only, so I've asked the admin to let you in. I'll message you right here when you're in."
                        ),
                    );
                }
                self.request_access(uid, user);
            }
            return;
        }

        let hh = self.accounts.household_of(uid);
        if let Some(ref h) = hh {
            logs::bind_context("household_id", h.id.clone());
        }

        if matches!(command, "/start" | "/help") {
            if hh.is_some() {
                self.tell(chat_id, HELP);
            } else {
                self.not_set_up(chat_id, &format!("{HELP}\n\n"));
            }
            return;
        }
        if command == "/setup" {
            if !private {
                self.tell(
                    chat_id,
                    "Send /setup in a private chat with me: it needs your phone number and OTP.",
                );
            } else if !self.accounts.can_setup(uid) {
                if self.allow_unapproved_reply(uid, "setup_denied", ALERT_REPEAT_SECS) {
                    self.tell(
                        chat_id,
                        "Only admin-approved users can connect their own shop account. I've asked the admin to let you in.",
                    );
                }
                self.record_wants_setup(uid, user_first_name(user));
                self.request_access(uid, user);
            } else {
                self.start_setup(uid, user_first_name(user).to_string());
            }
            return;
        }
        let Some(hh) = hh else {
            self.not_set_up(chat_id, "");
            return;
        };

        match command {
            "/leave" => self.leave(chat_id, uid, &hh, arg),
            "/members" => self.members(chat_id, uid, &hh),
            "/settings" => self.settings(chat_id, &hh),
            "/invite" => {
                if self.owner(chat_id, uid, &hh) {
                    if private {
                        self.invite(chat_id, &hh);
                    } else {
                        self.tell(
                            chat_id,
                            "Send /invite in a private chat with me: the link lets anyone who opens it order from your account.",
                        );
                    }
                }
            }
            "/limit" | "/minimum" | "/ordering" => {
                if self.owner(chat_id, uid, &hh) {
                    self.change(chat_id, &hh, command, arg);
                }
            }
            "/basket" => {
                if self.jobs.is_busy_for(&hh.id) {
                    self.tell(
                        chat_id,
                        "An order is in progress; send /basket again once it's done.",
                    );
                } else {
                    self.show_basket(chat_id, &hh);
                }
            }
            "/clear" => {
                self.try_queue(
                    chat_id,
                    Job::Clear {
                        chat_id,
                        household_id: hh.id,
                    },
                );
            }
            "/usual" => {
                let due = hh.ledger().due(None);
                let text = if !due.is_empty() {
                    format!(
                        "Due now: {}\nSend that back to order it.",
                        format_items(&due)
                    )
                } else {
                    "Nothing is due.".to_string()
                };
                self.tell(chat_id, &text);
            }
            "/reset" => {
                self.try_queue(
                    chat_id,
                    Job::ResetCmd {
                        chat_id,
                        household_id: hh.id,
                        arg: arg.to_string(),
                    },
                );
            }
            _ => {
                if let Some(file_id) = voice.and_then(|v| v.get("file_id")).and_then(Value::as_str)
                {
                    self.try_queue(
                        chat_id,
                        Job::Voice {
                            chat_id,
                            uid,
                            household_id: hh.id,
                            file_id: file_id.to_string(),
                        },
                    );
                } else if !text.is_empty() && command.is_empty() {
                    let busy = self.jobs.unfinished_tasks() > 0;
                    if self.try_queue(
                        chat_id,
                        Job::Handle {
                            chat_id,
                            uid,
                            household_id: hh.id,
                            text: text.to_string(),
                        },
                    ) && busy
                    {
                        self.tell(chat_id, "Another order is in progress; yours is next.");
                    }
                }
            }
        }
    }

    fn on_button(self: &Arc<Self>, cb: &Value) {
        let from = cb.get("from").and_then(Value::as_object);
        let Some(uid) = from.and_then(|u| u.get("id")).and_then(Value::as_i64) else {
            return;
        };
        let Some(data) = cb.get("data").and_then(Value::as_str) else {
            return;
        };
        let (kind, arg) = match data.split_once(':') {
            Some((k, a)) => (k, a),
            None => (data, ""),
        };
        let (msg_chat_id, msg_id) = cb_chat_and_msg_id(cb);

        logs::bind_context("user_id", uid);
        if let Some(cid) = msg_chat_id {
            logs::bind_context("chat_id", cid);
        }
        let hh = self.accounts.household_of(uid);
        if let Some(ref h) = hh {
            logs::bind_context("household_id", h.id.clone());
        }

        let log_kind = if matches!(
            kind,
            "allow" | "remove" | "now" | "more" | "join" | "reset" | "reset_all"
        ) {
            kind
        } else {
            "pick"
        };
        tracing::info!(kind = log_kind, "button pressed");

        if kind == "now" {
            self.now(cb, uid, hh.as_ref(), arg);
            return;
        }
        let cb_id = cb.get("id").and_then(Value::as_str).unwrap_or("");
        self.deps.tg.answer(cb_id, None);

        if kind == "join" && msg_chat_id == Some(uid) {
            if let (Some(cid), Some(mid)) = (msg_chat_id, msg_id) {
                self.deps.tg.remove_buttons(cid, mid);
                self.join(cid, uid, user_first_name(from), arg, true);
            }
            return;
        }
        if matches!(kind, "allow" | "remove") {
            let Ok(target_uid) = arg.parse::<i64>() else {
                return;
            };
            let done = if kind == "allow" {
                self.allow(uid, target_uid)
            } else {
                self.remove(uid, target_uid)
            };
            if done && let (Some(cid), Some(mid)) = (msg_chat_id, msg_id) {
                self.deps.tg.remove_buttons(cid, mid);
            }
            return;
        }
        let Some(hh) = hh else {
            return;
        };
        let prefix = format!("{}:", hh.id);
        if kind == "more"
            && let (Some(cid), Some(mid)) = (msg_chat_id, msg_id)
            && arg.starts_with(&prefix)
        {
            self.try_queue(
                cid,
                Job::AnswerOthers {
                    chat_id: cid,
                    by_uid: Some(uid),
                    message_id: mid,
                    household_id: hh.id,
                    yes: arg.ends_with(":y"),
                },
            );
        } else if kind == "reset"
            && let (Some(cid), Some(mid)) = (msg_chat_id, msg_id)
            && let Some(key) = arg.strip_prefix(&prefix)
        {
            self.try_queue(
                cid,
                Job::ResetButton {
                    chat_id: cid,
                    message_id: mid,
                    household_id: hh.id,
                    key: key.to_string(),
                },
            );
        } else if kind == "reset_all"
            && let (Some(cid), Some(mid)) = (msg_chat_id, msg_id)
            && arg == hh.id
        {
            self.try_queue(
                cid,
                Job::ResetButton {
                    chat_id: cid,
                    message_id: mid,
                    household_id: hh.id,
                    key: String::new(),
                },
            );
        } else {
            self.pick(&hh, Some(uid), data);
        }
    }

    fn now(&self, cb: &Value, uid: i64, hh: Option<&Household>, household: &str) {
        let cb_id = cb.get("id").and_then(Value::as_str).unwrap_or("");
        let Some(hh) = hh else {
            self.deps
                .tg
                .answer(cb_id, Some("You no longer order with that shop account."));
            return;
        };
        if hh.id != household {
            self.deps
                .tg
                .answer(cb_id, Some("That order is for another shop account."));
            return;
        }
        let (Some(chat_id), Some(message_id)) = cb_chat_and_msg_id(cb) else {
            self.deps.tg.answer(
                cb_id,
                Some("That button is out of date; /basket shows what's waiting."),
            );
            return;
        };
        if hh.ledger().offer() != Some((chat_id, message_id)) {
            self.deps.tg.answer(
                cb_id,
                Some("That button is out of date; /basket shows what's waiting."),
            );
            self.deps.tg.remove_buttons(chat_id, message_id);
            return;
        }
        let busy = self.jobs.unfinished_tasks() > 0;
        let queued = self.try_queue(
            chat_id,
            Job::Order {
                chat_id,
                by_uid: Some(uid),
                household_id: hh.id.clone(),
                items: Vec::new(),
                when: "now".to_string(),
            },
        );
        self.deps.tg.answer(
            cb_id,
            Some(if !queued {
                "Too many requests in progress; please wait a moment."
            } else if busy {
                "Ordering right after what's in progress …"
            } else {
                "Ordering …"
            }),
        );
    }

    fn voice(
        self: &Arc<Self>,
        chat_id: i64,
        uid: i64,
        hh: Household,
        file_id: &str,
    ) -> Result<(), JobError> {
        let audio = self.deps.tg.download(file_id)?;
        struct FileCleanup(PathBuf);
        impl Drop for FileCleanup {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _cleanup = FileCleanup(audio.clone());
        let started = Instant::now();
        let text = self
            .deps
            .transcribe
            .transcribe(&audio, &hh.catalog().vocabulary())?;
        tracing::info!(
            seconds = round1(started.elapsed().as_secs_f64()),
            words = text.split_whitespace().count(),
            "voice transcribed"
        );
        self.tell(chat_id, &format!("🎙️ Heard: \"{text}\""));
        if !text.is_empty() {
            self.handle(chat_id, uid, hh, &text)?;
        }
        Ok(())
    }

    fn handle(
        self: &Arc<Self>,
        chat_id: i64,
        uid: i64,
        mut hh: Household,
        text: &str,
    ) -> Result<(), JobError> {
        let words = hh.catalog().words();
        let basket: Vec<String> = hh.ledger().basket().into_iter().map(|(k, _)| k).collect();
        if chat_id < 0
            && hh.ledger().hold().is_none()
            && !self.deps.decide.is_for_bot(text, &words, &basket)
        {
            return Ok(());
        }
        let r = self.deps.read.read(text, &words, &basket)?;
        let address = if !r.address.is_empty() {
            let Some(to) = self.saved_address(chat_id, &hh, &r)? else {
                return Ok(());
            };
            Some((to.id, to.label))
        } else {
            None
        };
        for (name, value) in &r.settings {
            if self.owner(chat_id, uid, &hh) {
                self.change(chat_id, &hh, &format!("/{name}"), value);
            }
        }
        if let Some(refreshed) = self.accounts.get(&hh.id) {
            hh = refreshed;
        }
        if r.clear_basket {
            self.clear(chat_id, &hh);
        }
        let mut skip_past = HashSet::new();
        if r.reset_all {
            self.reset_all(chat_id, &hh);
        } else if !r.reset.is_empty() {
            let catalog = hh.catalog();
            let add_keys: HashSet<String> = r
                .add
                .iter()
                .map(|(n, _)| catalog.lookup(n).unwrap_or_else(|| normalize(n)))
                .collect();
            skip_past = self.reset(chat_id, &hh, &r.reset, &add_keys)?;
        }
        let checks = if !r.change.is_empty() {
            self.change_basket(chat_id, &hh, &r.change, false)
        } else {
            Vec::new()
        };
        if !r.add.is_empty() || !checks.is_empty() {
            return self.add(chat_id, uid, &hh, &r, address, checks, &skip_past);
        }
        if let Some((ref aid, ref alabel)) = address
            && !hh.ledger().basket().is_empty()
        {
            hh.ledger().set_address(Some((aid, alabel)));
        }
        if r.now {
            let when = if hh.place_orders { "now" } else { "hold" };
            return self.order(chat_id, Some(uid), &hh, &[], when, None);
        }
        if r.show_basket || !r.change.is_empty() || !r.address.is_empty() {
            self.show_basket(chat_id, &hh);
            return Ok(());
        }
        if r.settings.is_empty()
            && !r.clear_basket
            && r.reset.is_empty()
            && !r.reset_all
            && chat_id > 0
        {
            self.tell(chat_id, "I didn't catch any items.");
        }
        Ok(())
    }

    fn saved_address(
        &self,
        chat_id: i64,
        hh: &Household,
        r: &Request,
    ) -> Result<Option<Address>, ShopError> {
        if r.add.is_empty() && hh.ledger().basket().is_empty() {
            self.tell(
                chat_id,
                "The basket is empty; send the items with the address.",
            );
            return Ok(None);
        }
        let saved = {
            let mut z = self.deps.shop.open(&hh.state_file())?;
            z.addresses()?
        };
        let needle = format!(" {} ", normalize(&r.address));
        let mut found: Vec<Address> = saved
            .iter()
            .filter(|a| {
                !a.label.is_empty() && format!(" {} ", normalize(&a.label)).contains(&needle)
            })
            .cloned()
            .collect();
        if found.is_empty() {
            let labeled: Vec<&Address> = saved.iter().filter(|a| !a.label.is_empty()).collect();
            let mut counts: HashMap<String, usize> = HashMap::new();
            for a in &labeled {
                *counts.entry(normalize(&a.label)).or_insert(0) += 1;
            }
            let labels: Vec<String> = labeled.iter().map(|a| a.label.clone()).collect();
            if let Some(idx) = self.deps.decide.match_address(&r.address, &labels)
                && let Some(chosen) = labeled.get(idx)
                && counts.get(&normalize(&chosen.label)).copied() == Some(1)
            {
                found.push((*chosen).clone());
            }
        }
        tracing::info!(
            matches = found.len(),
            saved = saved.len(),
            "address matched"
        );
        if found.len() != 1 {
            let labels = saved
                .iter()
                .filter(|a| !a.label.is_empty())
                .map(|a| a.label.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            self.tell(
                chat_id,
                &format!(
                    "Which saved address: {labels}? Nothing changed; send it again naming one."
                ),
            );
            return Ok(None);
        }
        Ok(Some(found.swap_remove(0)))
    }

    fn change_basket(
        &self,
        chat_id: i64,
        hh: &Household,
        changes: &[(String, Qty)],
        checked: bool,
    ) -> Vec<Check> {
        let catalog = hh.catalog();
        let mut basket: IndexMap<String, Qty> = hh.ledger().basket().into_iter().collect();
        let mut checks = Vec::new();
        for (name, qty) in changes {
            let Some(key) = catalog.lookup(name).filter(|k| basket.contains_key(k)) else {
                self.tell(chat_id, &format!("\"{name}\" isn't in the basket."));
                continue;
            };
            if qty.is_zero() {
                basket.shift_remove(&key);
            } else if !checked && let Some(usual) = orders::unusual(hh, &key, qty) {
                checks.push(Check {
                    item: key,
                    asked: qty.clone(),
                    usual,
                    change: true,
                    ids: Vec::new(),
                });
            } else {
                basket.insert(key, qty.clone());
            }
        }
        let updated: Vec<(String, Qty)> = basket.into_iter().collect();
        hh.ledger().set_basket(&updated);
        if updated.is_empty() {
            self.unhold(hh, None);
            self.withdraw(hh);
        }
        checks
    }

    fn show_basket(&self, chat_id: i64, hh: &Household) {
        let text = basket_text(hh);
        if !text.is_empty() {
            self.offer_now(chat_id, hh, &text);
        } else {
            self.tell(chat_id, "The basket is empty.");
        }
    }

    fn match_from_past(
        &self,
        z: &mut dyn ShopSession,
        name: &str,
        live: &[Product],
        past: &[(String, i64)],
    ) -> Result<Option<Choice>, ShopError> {
        let live_bases: HashSet<String> = live.iter().map(|lp| base_name(&lp.name)).collect();
        let norm_name = normalize(name);
        let tokens: Vec<&str> = norm_name.split_whitespace().collect();
        let plausible: Vec<(String, i64)> = past
            .iter()
            .filter(|(past_name, _)| {
                live_bases.contains(&base_name(past_name))
                    || (!tokens.is_empty() && {
                        let past_norm = normalize(past_name);
                        tokens
                            .iter()
                            .any(|t| past_norm.split_whitespace().any(|w| w.starts_with(t)))
                    })
            })
            .take(PICK_CANDIDATES)
            .cloned()
            .collect();
        if plausible.is_empty() {
            return Ok(None);
        }
        for idx in self.deps.decide.match_past(name, &plausible) {
            let Some((past_name, _)) = plausible.get(idx) else {
                continue;
            };
            let base = base_name(past_name);
            let base_words: HashSet<&str> = base.split_whitespace().collect();
            let mut hits: Vec<Product> = live
                .iter()
                .filter(|lp| base_name(&lp.name) == base)
                .cloned()
                .collect();
            if hits.is_empty() {
                let found = z.search(past_name, PICK_CANDIDATES)?;
                hits = found
                    .iter()
                    .filter(|lp| base_name(&lp.name) == base)
                    .cloned()
                    .collect();
                if hits.is_empty() {
                    hits = found
                        .into_iter()
                        .filter(|lp| {
                            let lp_base = base_name(&lp.name);
                            let w: HashSet<&str> = lp_base.split_whitespace().collect();
                            !w.is_empty() && (base_words.is_subset(&w) || w.is_subset(&base_words))
                        })
                        .collect();
                }
            }
            if hits.is_empty() {
                continue;
            }
            let mut choice = grouped(&hits, 1).swap_remove(0);
            if let Some(want) = measure(past_name) {
                choice
                    .sizes
                    .sort_by_key(|p| size_of(p) != Some(want.clone()));
            }
            return Ok(Some(choice));
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn add(
        self: &Arc<Self>,
        chat_id: i64,
        uid: i64,
        hh: &Household,
        r: &Request,
        address: Option<(String, String)>,
        mut checks: Vec<Check>,
        skip_past: &HashSet<String>,
    ) -> Result<(), JobError> {
        let when = if r.now {
            if hh.place_orders { "now" } else { "hold" }
        } else if r.add.is_empty() {
            "change"
        } else {
            "hold"
        };
        let catalog = hh.catalog();
        let planned = plan(&r.add, &catalog);
        let mut found: Vec<(String, Qty, Vec<Choice>)> = Vec::new();
        let mut auto_ready: Vec<(String, Qty)> = Vec::new();
        let mut auto_picked: IndexMap<String, Product> = IndexMap::new();

        if !planned.to_pick.is_empty() {
            let need_past = planned
                .to_pick
                .iter()
                .any(|(name, _)| !skip_past.contains(name));
            let searched = {
                let mut z = self.deps.shop.open(&hh.state_file())?;
                z.deliver_to(&hh.address_id)?;
                let past = if need_past {
                    z.past_orders(PAST_ORDERS_LIMIT, PAST_ORDERS_PAGES)
                } else {
                    Vec::new()
                };
                let mut searched = Vec::new();
                for (name, qty) in planned.to_pick {
                    if let Some(key) = catalog.lookup(&name)
                        && !catalog.choices(&key).is_empty()
                    {
                        auto_ready.push((key, qty));
                        continue;
                    }
                    let live = z.search(&name, SEARCH_FETCH_LIMIT)?;
                    if !skip_past.contains(&name)
                        && !past.is_empty()
                        && let Some(picked) =
                            self.match_from_past(z.as_mut(), &name, &live, &past)?
                    {
                        let key = catalog.learn(&name, &picked, Some(&picked.sizes[0]));
                        auto_ready.push((key.clone(), qty));
                        auto_picked.insert(key, picked.sizes[0].clone());
                    } else {
                        searched.push((name, qty, grouped(&live, PICK_CANDIDATES)));
                    }
                }
                searched
            };
            found = searched
                .into_iter()
                .map(|(name, qty, cs)| {
                    let ranked =
                        self.deps
                            .decide
                            .rank_picks(&name, &qty, &cs, cs.len(), Some(CARDS));
                    (name, qty, ranked)
                })
                .collect();
        }

        let basket_map: HashMap<String, Qty> = hh.ledger().basket().into_iter().collect();
        let ready_items = combine(&planned.ready, &auto_ready);
        let mut ready = Vec::new();
        for (key, qty) in ready_items {
            let existing = basket_map.get(&key);
            let combined_qty = add_qty(existing, &qty);
            if let Some(usual) = orders::unusual(hh, &key, &combined_qty) {
                checks.push(Check {
                    item: key,
                    asked: combined_qty,
                    usual,
                    change: existing.is_some(),
                    ids: Vec::new(),
                });
            } else {
                ready.push((key, qty));
            }
        }
        tracing::info!(
            ready = ready.len(),
            from_past = auto_picked.len(),
            to_pick = found.len(),
            unusual = checks.len(),
            "list planned"
        );
        if !auto_picked.is_empty() {
            let picked_text = auto_picked
                .iter()
                .map(|(k, prod)| format!("{k} → {}", prod.label()))
                .collect::<Vec<_>>()
                .join(", ");
            self.tell(
                chat_id,
                &format!("Picked from past orders: {picked_text} (/reset to change)"),
            );
        }
        let mut asks: Vec<Ask> = Vec::new();
        for (name, qty, choices) in found {
            if choices.is_empty() {
                tracing::info!("item not found");
                self.tell(
                    chat_id,
                    &format!("Couldn't find \"{name}\" in the shop; leaving it out."),
                );
            } else {
                asks.push(Ask {
                    spoken: name,
                    qty,
                    choices,
                    ids: Vec::new(),
                });
            }
        }
        if asks.is_empty() && checks.is_empty() {
            if ready.is_empty() {
                self.tell(chat_id, "I didn't catch any items.");
                return Ok(());
            }
            let addr = address.as_ref().map(|(id, l)| (id.as_str(), l.as_str()));
            return self.order(chat_id, Some(uid), hh, &ready, when, addr);
        }
        if !ready.is_empty() {
            hh.ledger()
                .set_basket(&combine(&hh.ledger().basket(), &ready));
            if let Some((ref aid, ref alabel)) = address {
                hh.ledger().set_address(Some((aid, alabel)));
            }
            let suffix = if !asks.is_empty() {
                "Pick the rest:"
            } else {
                "One question:"
            };
            self.tell(chat_id, &format!("Got: {}. {suffix}", format_items(&ready)));
        }
        self.start_picking(chat_id, hh, asks, checks, when, address);
        Ok(())
    }

    fn send_ask(&self, chat_id: i64, pid: &str, n: usize, ask: &Ask, page: usize) {
        let name = &ask.spoken;
        let qty = &ask.qty;
        let choices = &ask.choices;
        let start = page * CARDS;
        let end = (start + CARDS).min(choices.len());
        let batch = &choices[start..end];
        let total = choices.len();
        let pages = if total > CARDS {
            format!(" ({}–{} of {total})", start + 1, start + batch.len())
        } else {
            String::new()
        };
        let (header, skip_label) = if qty.is_zero() {
            let h = if !pages.is_empty() {
                format!("Choose new product for \"{name}\"{pages}:")
            } else {
                format!("Choose new product for \"{name}\":")
            };
            (h, "Cancel")
        } else {
            let h = if !pages.is_empty() {
                format!("Which \"{name}\" ({}){pages}?", shown(qty))
            } else {
                format!("Which \"{name}\" ({})?", shown(qty))
            };
            (h, "Skip this item")
        };
        let skip = vec![(skip_label.to_string(), format!("{pid}:{n}:x"))];
        let header_id = self.say(chat_id, &header, Some(&skip), None, None);
        self.record_pick_msg_id(chat_id, pid, n, false, header_id);
        let image_urls: Vec<&str> = batch
            .iter()
            .map(|choice| choice_image(choice).unwrap_or(""))
            .collect();
        let prefetched = if image_urls.iter().any(|url| !url.is_empty()) {
            self.deps.tg.prefetch_photos(&image_urls)
        } else {
            vec![None; batch.len()]
        };
        for (i, choice) in batch.iter().enumerate() {
            let photo = prefetched.get(i).and_then(Option::as_ref);
            let card_id = self.offer(
                chat_id,
                choice,
                qty,
                &format!("{pid}:{n}:{}", start + i),
                photo,
            );
            self.record_pick_msg_id(chat_id, pid, n, false, card_id);
        }
        if total > CARDS {
            let mut nav: Vec<Button> = Vec::new();
            if page > 0 {
                nav.push((
                    "⬅️ Previous".to_string(),
                    format!("{pid}:{n}:p{}", page - 1),
                ));
            }
            if start + CARDS < total {
                nav.push(("Next ➡️".to_string(), format!("{pid}:{n}:p{}", page + 1)));
            }
            let nav_id = self.say(
                chat_id,
                &format!("More options for \"{name}\":"),
                Some(&nav),
                None,
                None,
            );
            self.record_pick_msg_id(chat_id, pid, n, false, nav_id);
        }
    }

    fn sweep_expired_picking(&self) {
        let now = now_epoch_secs();
        let pick_wait = self.deps.pick_wait_duration.as_secs_f64();
        let stale: Vec<Picking> = {
            let mut st = self.lock_state();
            let expired_keys: Vec<String> = st
                .picking
                .iter()
                .filter(|(_, v)| now - v.started >= pick_wait)
                .map(|(k, _)| k.clone())
                .collect();
            expired_keys
                .into_iter()
                .filter_map(|k| st.picking.shift_remove(&k))
                .collect()
        };
        if stale.is_empty() {
            return;
        }
        for old in stale {
            if !old.picked.is_empty()
                && let Some(hh) = self.accounts.get(&old.household)
            {
                hh.ledger()
                    .set_basket(&combine(&hh.ledger().basket(), &old.picked));
            }
            for mid in old
                .asks
                .values()
                .flat_map(|a| a.ids.iter())
                .chain(old.checks.values().flat_map(|c| c.ids.iter()))
                .flatten()
            {
                self.deps.tg.remove_buttons(old.chat_id, *mid);
            }
        }
        self.save();
    }

    fn purge_household_picking(&self, household_id: &str) -> bool {
        let removed: Vec<Picking> = {
            let mut st = self.lock_state();
            let keys: Vec<String> = st
                .picking
                .iter()
                .filter(|(_, v)| v.household == household_id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| st.picking.shift_remove(&k))
                .collect()
        };
        if removed.is_empty() {
            return false;
        }
        for old in removed {
            for mid in old
                .asks
                .values()
                .flat_map(|a| a.ids.iter())
                .chain(old.checks.values().flat_map(|c| c.ids.iter()))
                .flatten()
            {
                self.deps.tg.remove_buttons(old.chat_id, *mid);
            }
        }
        true
    }

    fn start_picking(
        &self,
        chat_id: i64,
        hh: &Household,
        asks: Vec<Ask>,
        checks: Vec<Check>,
        when: &str,
        address: Option<(String, String)>,
    ) {
        let when_priority = |w: &str| match w {
            "save" | "change" => 0u8,
            "hold" => 1,
            "now" => 2,
            _ => 1,
        };
        self.sweep_expired_picking();
        let now = now_epoch_secs();
        let (pid, asks_to_send, checks_to_send) = {
            let mut st = self.lock_state();
            let live_pid = st
                .picking
                .iter()
                .find(|(_, v)| v.chat_id == chat_id && v.household == hh.id)
                .map(|(k, _)| k.clone());
            let pid = live_pid.unwrap_or_else(|| {
                let id = hex::encode(rand::random::<[u8; 4]>());
                let mut p = Picking::new(chat_id, &hh.id);
                p.when = when.to_string();
                st.picking.insert(id.clone(), p);
                id
            });
            let picking = st.picking.get_mut(&pid).expect("picking inserted");
            let mut asks_to_send = Vec::with_capacity(asks.len());
            let start_ask = picking.numbered;
            for (offset, ask) in asks.into_iter().enumerate() {
                let n = start_ask + offset;
                asks_to_send.push((n, ask.clone()));
                picking.asks.insert(n, ask);
            }
            let mut checks_to_send = Vec::with_capacity(checks.len());
            let start_check = start_ask + asks_to_send.len();
            for (offset, check) in checks.into_iter().enumerate() {
                let n = start_check + offset;
                checks_to_send.push((n, check.clone()));
                picking.checks.insert(n, check);
            }
            picking.numbered += asks_to_send.len() + checks_to_send.len();
            if when_priority(when) > when_priority(&picking.when) {
                picking.when = when.to_string();
            }
            if let Some(addr) = address {
                picking.address = Some(addr);
            }
            picking.started = now;
            (pid, asks_to_send, checks_to_send)
        };

        for (n, ask) in asks_to_send {
            self.send_ask(chat_id, &pid, n, &ask, 0);
        }

        for (n, check) in checks_to_send {
            let mid = self.send_check(chat_id, hh, &pid, n, &check);
            self.record_pick_msg_id(chat_id, &pid, n, true, mid);
        }

        self.save();
    }

    fn record_pick_msg_id(
        &self,
        chat_id: i64,
        pid: &str,
        n: usize,
        is_check: bool,
        mid: Option<i64>,
    ) {
        let recorded = {
            let mut st = self.lock_state();
            if let Some(p) = st.picking.get_mut(pid) {
                let ids = if is_check {
                    p.checks.get_mut(&n).map(|c| &mut c.ids)
                } else {
                    p.asks.get_mut(&n).map(|a| &mut a.ids)
                };
                if let Some(ids) = ids {
                    ids.push(mid);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !recorded && let Some(m) = mid {
            self.deps.tg.remove_buttons(chat_id, m);
        }
    }

    fn send_check(
        &self,
        chat_id: i64,
        hh: &Household,
        pid: &str,
        n: usize,
        check: &Check,
    ) -> Option<i64> {
        let data = format!("{pid}:c{n}:");
        let asked = shown(&check.asked);
        let usual = shown(&check.usual);
        let why = if !hh.ledger().bought(&check.item).is_empty() {
            format!("You usually get {usual}.")
        } else {
            "That's a lot for a first order.".to_string()
        };
        let buttons = vec![
            (format!("Yes, {asked}"), format!("{data}a")),
            (usual, format!("{data}u")),
            ("Skip".to_string(), format!("{data}x")),
        ];
        self.say(
            chat_id,
            &format!("❓ {} {asked}? {why}", check.item),
            Some(&buttons),
            None,
            None,
        )
    }

    fn offer(
        &self,
        chat_id: i64,
        choice: &Choice,
        qty: &Qty,
        data: &str,
        prefetched: Option<&PrefetchedPhoto>,
    ) -> Option<i64> {
        let mut caption = format!("{}\n", choice.name);
        let mut entities: Vec<Value> = Vec::new();
        for (n, p) in choice.sizes.iter().enumerate() {
            if n > 0 {
                caption.push_str(" · ");
            }
            let parts: Vec<&str> = [p.size.as_str(), p.price.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect();
            caption.push_str(&parts.join(" "));
            if !p.price.is_empty() && !p.mrp.is_empty() {
                caption.push(' ');
                caption.push_str(&p.mrp);
                entities.push(strikethrough(&caption, &p.mrp));
            }
        }
        let buttons: Vec<Button> = if matches!(qty, Qty::Packs(_)) && choice.sizes.len() > 1 {
            choice
                .sizes
                .iter()
                .enumerate()
                .map(|(n, p)| (format!("✅ {}", p.size), format!("{data}.{n}")))
                .collect()
        } else {
            vec![("✅ Pick".to_string(), data.to_string())]
        };
        let entities_opt = if entities.is_empty() {
            None
        } else {
            Some(entities.as_slice())
        };
        if let Some(image) = choice_image(choice) {
            let res = match prefetched {
                Some(photo) => {
                    self.deps
                        .tg
                        .send_photo_bytes(chat_id, photo, &caption, &buttons, entities_opt)
                }
                None => self
                    .deps
                    .tg
                    .send_photo(chat_id, image, &caption, &buttons, entities_opt),
            };
            return match res {
                Ok(id) => Some(id),
                Err(e) => {
                    tracing::warn!(to_chat_id = chat_id, error = %e, "telegram send failed");
                    None
                }
            };
        }
        self.say(chat_id, &caption, Some(&buttons), None, entities_opt)
    }

    fn ask_others(
        &self,
        chat_id: i64,
        hh: &Household,
        questions: &IndexMap<String, String>,
        when: &str,
    ) {
        for (key, question) in questions {
            if let Some((old_chat, Some(old_msg), _)) = hh.ledger().asked().get(key) {
                self.deps.tg.remove_buttons(*old_chat, *old_msg);
            }
            let data = format!("more:{}:", hh.id);
            let buttons = vec![
                ("Yes".to_string(), format!("{data}y")),
                ("No".to_string(), format!("{data}n")),
            ];
            let message_id = self.say(
                chat_id,
                &format!("❓ {question}"),
                Some(&buttons),
                None,
                None,
            );
            hh.ledger().set_asked(key, chat_id, message_id, when);
        }
    }

    fn answer_others(
        self: &Arc<Self>,
        chat_id: i64,
        by_uid: Option<i64>,
        message_id: i64,
        hh: &Household,
        yes: bool,
    ) -> Result<(), JobError> {
        let asked = hh.ledger().asked();
        let Some((key, when)) = asked
            .iter()
            .find(|(_, (c, m, _))| *c == chat_id && *m == Some(message_id))
            .map(|(k, (_, _, w))| (k.clone(), w.clone()))
        else {
            return Ok(());
        };
        hh.ledger().set_others(&key, yes);
        self.deps.tg.remove_buttons(chat_id, message_id);
        let status = if yes {
            "✔ adding it"
        } else {
            "✖ only what there is"
        };
        self.deps
            .tg
            .edit_text(chat_id, message_id, &format!("{key}: {status}"));
        tracing::info!(allowed = yes, "others answered");
        if hh.ledger().asked().is_empty() {
            self.order(chat_id, by_uid, hh, &[], &when, None)?;
        }
        Ok(())
    }

    fn pick(&self, hh: &Household, by_uid: Option<i64>, data: &str) {
        let mut parts = data.rsplitn(3, ':');
        let (Some(choice), Some(n_raw), Some(pid)) = (parts.next(), parts.next(), parts.next())
        else {
            return;
        };
        let (checking, n_str) = match n_raw.strip_prefix('c') {
            Some(rest) => (true, rest),
            None => (false, n_raw),
        };
        let Ok(n) = n_str.parse::<usize>() else {
            return;
        };

        let mut page_turn: Option<(i64, Ask, usize, Vec<Option<i64>>)> = None;
        let mut follow_check: Option<Check> = None;
        let mut settled_picking: Option<Picking> = None;
        let mut resolved: Option<(i64, String, String, Vec<Option<i64>>)> = None;
        let mut ignored = false;
        {
            let mut st = self.lock_state();
            if let Some(picking) = st.picking.get_mut(pid).filter(|p| p.household == hh.id) {
                let chat_id = picking.chat_id;
                if !checking && let Some(page_str) = choice.strip_prefix('p') {
                    let Ok(page) = page_str.parse::<usize>() else {
                        return;
                    };
                    if let Some(ask) = picking.asks.get_mut(&n) {
                        if page * CARDS >= ask.choices.len() {
                            return;
                        }
                        let old_ids = std::mem::take(&mut ask.ids);
                        let ask_snapshot = ask.clone();
                        picking.started = now_epoch_secs();
                        page_turn = Some((chat_id, ask_snapshot, page, old_ids));
                    } else {
                        ignored = true;
                    }
                } else {
                    let outcome = if checking {
                        picking.checks.shift_remove(&n).map(|c| {
                            let qty = match choice {
                                "a" => Some(c.asked.clone()),
                                "u" => Some(c.usual.clone()),
                                _ => None,
                            };
                            let result = match &qty {
                                None => "✖ skipped".to_string(),
                                Some(q) => format!("✔ {}", shown(q)),
                            };
                            if let Some(q) = qty {
                                if c.change {
                                    picking.changed.push((c.item.clone(), q));
                                } else {
                                    picking.picked.push((c.item.clone(), q));
                                }
                            }
                            (c.item, result, c.ids)
                        })
                    } else {
                        picking.asks.shift_remove(&n).map(|ask| {
                            let mut result = if ask.qty.is_zero() {
                                "✖ cancelled".to_string()
                            } else {
                                "✖ skipped".to_string()
                            };
                            if choice != "x" {
                                let (i_str, size_str) = match choice.split_once('.') {
                                    Some((i, s)) => (i, Some(s)),
                                    None => (choice, None),
                                };
                                if let Ok(i) = i_str.parse::<usize>()
                                    && let Some(picked) = ask.choices.get(i)
                                {
                                    let pack = match size_str {
                                        Some(s) => s
                                            .parse::<usize>()
                                            .ok()
                                            .and_then(|si| picked.sizes.get(si))
                                            .cloned(),
                                        None => orders::usual_pack(picked, &ask.qty),
                                    };
                                    let key =
                                        hh.catalog().learn(&ask.spoken, picked, pack.as_ref());
                                    result = match (size_str, &pack) {
                                        (Some(_), Some(p)) => {
                                            format!("✔ {} {}", picked.name, p.size)
                                        }
                                        _ => format!("✔ {}", picked.name),
                                    };
                                    if ask.qty.is_zero() {
                                        result.push_str(" (saved)");
                                    } else if let Some(usual) = orders::unusual(hh, &key, &ask.qty)
                                    {
                                        let check = Check {
                                            item: key,
                                            asked: ask.qty,
                                            usual,
                                            change: false,
                                            ids: Vec::new(),
                                        };
                                        picking.checks.insert(n, check.clone());
                                        follow_check = Some(check);
                                    } else {
                                        picking.picked.push((key, ask.qty));
                                    }
                                }
                            }
                            (ask.spoken, result, ask.ids)
                        })
                    };
                    if let Some((name, result, ids)) = outcome {
                        let remaining = picking.asks.len() + picking.checks.len();
                        tracing::info!(
                            remaining = remaining,
                            "{}",
                            if choice != "x" {
                                "item picked"
                            } else {
                                "item skipped"
                            }
                        );
                        if remaining == 0 {
                            settled_picking = st.picking.shift_remove(pid);
                        }
                        resolved = Some((chat_id, name, result, ids));
                    } else {
                        ignored = true;
                    }
                }
            } else {
                ignored = true;
            }
        }
        if ignored {
            tracing::info!(reason = "stale or already answered", "pick ignored");
            return;
        }

        if let Some((chat_id, ask, page, old_ids)) = page_turn {
            for mid in old_ids.iter().flatten() {
                self.deps.tg.remove_buttons(chat_id, *mid);
            }
            self.send_ask(chat_id, pid, n, &ask, page);
            self.save();
            return;
        }
        let Some((chat_id, name, result, ids)) = resolved else {
            return;
        };

        self.save();
        for mid in ids.iter().flatten() {
            self.deps.tg.remove_buttons(chat_id, *mid);
        }
        if let Some(Some(first_id)) = ids.first() {
            self.deps
                .tg
                .edit_text(chat_id, *first_id, &format!("\"{name}\": {result}"));
        }
        if let Some(check) = follow_check {
            let mid = self.send_check(chat_id, hh, pid, n, &check);
            self.record_pick_msg_id(chat_id, pid, n, true, mid);
            self.save();
        }
        if let Some(picking) = settled_picking {
            self.queue(Job::Settled {
                chat_id,
                by_uid,
                household_id: hh.id.clone(),
                picking: Box::new(picking),
            });
        }
    }

    fn settled(
        self: &Arc<Self>,
        chat_id: i64,
        by_uid: Option<i64>,
        hh: &Household,
        picking: Picking,
    ) -> Result<(), JobError> {
        if !picking.changed.is_empty() {
            self.change_basket(chat_id, hh, &picking.changed, true);
        }
        let catalog = hh.catalog();
        let picked: Vec<(String, Qty)> = picking
            .picked
            .into_iter()
            .filter(|(k, _)| !catalog.choices(k).is_empty())
            .collect();
        if picking.when == "save" && picked.is_empty() && picking.changed.is_empty() {
            return Ok(());
        }
        if picking.when == "change" && picked.is_empty() {
            if !picking.changed.is_empty() || !hh.ledger().basket().is_empty() {
                self.show_basket(chat_id, hh);
            } else {
                self.tell(chat_id, "Nothing left to order.");
            }
            return Ok(());
        }
        let when = if picking.when == "now" && !hh.place_orders {
            "hold"
        } else {
            picking.when.as_str()
        };
        if !picked.is_empty() || when == "now" || !hh.ledger().basket().is_empty() {
            let addr = picking
                .address
                .as_ref()
                .map(|(id, l)| (id.as_str(), l.as_str()));
            return self.order(chat_id, by_uid, hh, &picked, when, addr);
        }
        if !picking.changed.is_empty() {
            self.show_basket(chat_id, hh);
            return Ok(());
        }
        self.tell(chat_id, "Nothing left to order.");
        Ok(())
    }

    fn clear(&self, chat_id: i64, hh: &Household) {
        self.unhold(hh, None);
        self.withdraw(hh);
        hh.ledger().set_basket(&[]);
        self.tell(chat_id, "Basket emptied.");
    }

    fn drop_from_basket(&self, chat_id: i64, hh: &Household, keys: &HashSet<String>) {
        let changed_pick = {
            let mut st = self.lock_state();
            let mut changed = false;
            for p in st.picking.values_mut() {
                if p.household == hh.id {
                    let before = p.picked.len();
                    p.picked.retain(|(k, _)| !keys.contains(k));
                    if p.picked.len() != before {
                        changed = true;
                    }
                }
            }
            changed
        };
        if changed_pick {
            self.save();
        }
        let basket = hh.ledger().basket();
        let kept: Vec<(String, Qty)> = basket
            .iter()
            .filter(|(k, _)| !keys.contains(k))
            .cloned()
            .collect();
        if kept.len() != basket.len() {
            hh.ledger().set_basket(&kept);
            if kept.is_empty() {
                self.unhold(hh, None);
                self.withdraw(hh);
            } else if hh.ledger().offer().is_some() {
                self.show_basket(chat_id, hh);
            }
        }
    }

    fn reset_cmd(&self, chat_id: i64, hh: &Household, arg: &str) -> Result<(), JobError> {
        let arg = arg.trim();
        if arg.is_empty() {
            let saved = hh.catalog().saved();
            if saved.is_empty() {
                self.tell(chat_id, "No saved products to reset.");
                return Ok(());
            }
            let lines: Vec<String> = saved
                .iter()
                .map(|(key, choice)| format!("• {key} — {}", choice.sizes[0].label()))
                .collect();
            let mut buttons: Vec<Button> = saved
                .iter()
                .take(20)
                .filter_map(|(key, _)| {
                    let data = format!("reset:{}:{key}", hh.id);
                    (data.len() <= 64).then(|| (format!("🔄 Reset {key}"), data))
                })
                .collect();
            let hint = if buttons.len() < saved.len() {
                "\n\nOr send /reset <item>."
            } else {
                ""
            };
            if saved.len() > 1 {
                buttons.push(("🔄 Reset all".to_string(), format!("reset_all:{}", hh.id)));
            }
            let text = format!("Saved products (tap to reset):\n{}{hint}", lines.join("\n"));
            self.say(
                chat_id,
                &text,
                (!buttons.is_empty()).then_some(buttons.as_slice()),
                None,
                None,
            );
            return Ok(());
        }
        if normalize(arg) == "all" {
            self.reset_all(chat_id, hh);
            return Ok(());
        }
        self.reset(chat_id, hh, &[arg.to_string()], &HashSet::new())?;
        Ok(())
    }

    fn reset_button(
        &self,
        chat_id: i64,
        message_id: i64,
        hh: &Household,
        key: &str,
    ) -> Result<(), JobError> {
        self.deps.tg.remove_buttons(chat_id, message_id);
        if key.is_empty() {
            self.reset_all(chat_id, hh);
        } else {
            self.reset(chat_id, hh, &[key.to_string()], &HashSet::new())?;
        }
        Ok(())
    }

    fn reset(
        &self,
        chat_id: i64,
        hh: &Household,
        names: &[String],
        defer_keys: &HashSet<String>,
    ) -> Result<HashSet<String>, ShopError> {
        let catalog = hh.catalog();
        let mut done: Vec<String> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        for name in names {
            if let Some(key) = catalog.reset(name) {
                if !done.contains(&key) {
                    done.push(key);
                }
            } else if !catalog.lookup(name).is_some_and(|k| done.contains(&k)) {
                missing.push(name.clone());
            }
        }
        if !done.is_empty() {
            let keys: HashSet<String> = done.iter().cloned().collect();
            self.drop_from_basket(chat_id, hh, &keys);
            tracing::info!(count = done.len(), "variants reset");
            let to_show: Vec<&String> = done.iter().filter(|k| !defer_keys.contains(*k)).collect();
            if !to_show.is_empty() {
                let searched = {
                    let mut z = self.deps.shop.open(&hh.state_file())?;
                    z.deliver_to(&hh.address_id)?;
                    let mut out = Vec::with_capacity(to_show.len());
                    for k in to_show {
                        let found = z.search(k, SEARCH_FETCH_LIMIT)?;
                        out.push((k.clone(), grouped(&found, PICK_CANDIDATES)));
                    }
                    out
                };
                let mut asks = Vec::new();
                for (k, cs) in searched {
                    let ranked =
                        self.deps
                            .decide
                            .rank_picks(&k, &Qty::Packs(0), &cs, cs.len(), Some(CARDS));
                    if !ranked.is_empty() {
                        asks.push(Ask {
                            spoken: k,
                            qty: Qty::Packs(0),
                            choices: ranked,
                            ids: Vec::new(),
                        });
                    } else {
                        self.tell(
                            chat_id,
                            &format!("Reset \"{k}\", but couldn't find options for it right now."),
                        );
                    }
                }
                if !asks.is_empty() {
                    self.start_picking(chat_id, hh, asks, Vec::new(), "save", None);
                }
            }
        }
        for name in missing {
            self.tell(chat_id, &format!("No saved product for \"{name}\"."));
        }
        Ok(done.into_iter().collect())
    }

    fn reset_all(&self, chat_id: i64, hh: &Household) {
        let done = hh.catalog().reset_all();
        if done.is_empty() {
            self.tell(chat_id, "No saved products to reset.");
            return;
        }
        let keys: HashSet<String> = done.iter().cloned().collect();
        self.drop_from_basket(chat_id, hh, &keys);
        tracing::info!(count = done.len(), all = true, "variants reset");
        self.tell(
            chat_id,
            "Cleared all saved preferences. Next time you ask for an item, I'll check your past orders.",
        );
    }

    fn hold(
        self: &Arc<Self>,
        chat_id: i64,
        by_uid: Option<i64>,
        hh: &Household,
        duration: Duration,
    ) {
        let until =
            Local::now().naive_local() + chrono::Duration::from_std(duration).unwrap_or_default();
        let token = self.alloc_token();
        let cancelled = Arc::new((Mutex::new(false), Condvar::new()));
        let handle = HoldHandle {
            token,
            cancelled: Arc::clone(&cancelled),
        };
        let hold_by_changed = {
            let mut st = self.lock_state();
            if let Some(old) = st.holds.insert(hh.id.clone(), handle) {
                old.cancel();
            }
            let changed = match by_uid {
                Some(uid) => st.hold_by.insert(hh.id.clone(), uid) != Some(uid),
                None => st.hold_by.remove(&hh.id).is_some(),
            };
            hh.ledger().set_hold(Some((chat_id, until)));
            changed
        };
        if hold_by_changed {
            self.save();
        }
        let me = Arc::clone(self);
        let household_id = hh.id.clone();
        thread::spawn(move || {
            let (lock, cvar) = &*cancelled;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (guard, _) = cvar
                .wait_timeout_while(guard, duration, |c| !*c)
                .unwrap_or_else(|e| e.into_inner());
            if !*guard {
                me.jobs.push(
                    Job::Release {
                        chat_id,
                        by_uid,
                        household_id,
                        token,
                    },
                    LogContext::default(),
                );
            }
        });
    }

    /// Returns `false` if there is no active hold, or its token does not match `expected_token`.
    fn unhold(&self, hh: &Household, expected_token: Option<u64>) -> bool {
        let (current, hold_by_changed) = {
            let mut st = self.lock_state();
            let matches = st
                .holds
                .get(&hh.id)
                .is_some_and(|h| expected_token.is_none_or(|t| h.token == t));
            if !matches {
                return false;
            }
            let removed = st.holds.remove(&hh.id);
            let changed = st.hold_by.remove(&hh.id).is_some();
            hh.ledger().set_hold(None);
            (removed, changed)
        };
        if let Some(handle) = current {
            handle.cancel();
        }
        if hold_by_changed {
            self.save();
        }
        true
    }

    fn offer_now(&self, chat_id: i64, hh: &Household, text: &str) {
        self.withdraw(hh);
        let buttons = order_now(hh);
        if let Some(message_id) = self.say(chat_id, text, Some(&buttons), None, None) {
            hh.ledger().set_offer(Some((chat_id, message_id)));
        }
    }

    fn withdraw(&self, hh: &Household) {
        if let Some((chat_id, message_id)) = hh.ledger().offer() {
            hh.ledger().set_offer(None);
            self.deps.tg.remove_buttons(chat_id, message_id);
        }
    }

    /// Returns the departed member's uid if the member who started the hold left the household.
    fn hold_departed_member(
        &self,
        hh: &Household,
        chat_id: i64,
        by_uid: Option<i64>,
    ) -> Option<i64> {
        let initiator = by_uid.or_else(|| (chat_id > 0).then_some(chat_id))?;
        (!hh.members.contains(&initiator)).then_some(initiator)
    }

    /// Returns the owner instead of a chat whose hold initiator has left the household.
    fn chat_for(&self, hh: &Household, chat_id: i64, by_uid: Option<i64>) -> i64 {
        if self.hold_departed_member(hh, chat_id, by_uid).is_some() {
            hh.owner
        } else {
            chat_id
        }
    }

    fn has_open_picking(&self, hh: &Household) -> bool {
        self.sweep_expired_picking();
        let now = now_epoch_secs();
        let pick_wait = self.deps.pick_wait_duration.as_secs_f64();
        let st = self.lock_state();
        st.picking
            .values()
            .any(|p| p.household == hh.id && now - p.started < pick_wait)
    }

    fn release(
        self: &Arc<Self>,
        chat_id: i64,
        by_uid: Option<i64>,
        hh: &Household,
        token: u64,
    ) -> Result<(), JobError> {
        if !self.unhold(hh, Some(token)) {
            return Ok(());
        }
        if self.has_open_picking(hh) {
            self.hold(chat_id, by_uid, hh, self.deps.pick_hold_duration);
            return Ok(());
        }
        if let Some(departed) = self.hold_departed_member(hh, chat_id, by_uid) {
            let text = format!(
                "⏸ The waiting order wasn't placed, since {} left. {KEPT}",
                self.accounts.name(departed)
            );
            self.offer_now(hh.owner, hh, &text);
            return Ok(());
        }
        self.order(chat_id, by_uid, hh, &[], "due", None)
    }

    fn order(
        self: &Arc<Self>,
        chat_id: i64,
        by_uid: Option<i64>,
        hh: &Household,
        items: &[(String, Qty)],
        when: &str,
        address: Option<(&str, &str)>,
    ) -> Result<(), JobError> {
        if let Some((aid, alabel)) = address {
            hh.ledger().set_address(Some((aid, alabel)));
        }
        self.unhold(hh, None);
        self.withdraw(hh);
        if !items.is_empty() {
            self.tell(chat_id, &format!("Adding {} …", format_items(items)));
        } else if hh.ledger().basket().is_empty() {
            self.tell(chat_id, "The basket is empty, so nothing was ordered.");
            return Ok(());
        } else {
            self.tell(chat_id, "Placing the order …");
        }

        let to = hh.ledger().address();
        let out = match catch_unwind(AssertUnwindSafe(|| {
            orders::order(hh, items, when, self.deps.shop.as_ref())
        })) {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                if hh.ledger().placing() {
                    return Err(JobError::Shop(e));
                }
                tracing::warn!(error = %e.logged, "order stopped by the shop");
                let reason = format!("Couldn't order: {e}.");
                self.offer_now(chat_id, hh, &format!("❌ {reason}\n{KEPT}"));
                return Ok(());
            }
            Err(payload) => {
                if hh.ledger().placing() {
                    return Err(JobError::from_panic(payload));
                }
                tracing::error!("order failed");
                let reason = "Something went wrong, so nothing was ordered.";
                self.offer_now(chat_id, hh, &format!("❌ {reason}\n{KEPT}"));
                return Ok(());
            }
        };

        if !out.questions.is_empty() {
            tracing::info!(questions = out.questions.len(), "order asking");
            self.ask_others(chat_id, hh, &out.questions, when);
            return Ok(());
        }

        logs::with_fields(
            &[
                ("unavailable", json!(out.unavailable)),
                ("problems", json!(out.logged_problems)),
            ],
            || {
                tracing::info!(
                    result = out.result(),
                    items = out.lines.len(),
                    item_total = out.item_total,
                    total = out.total,
                    cod = out.cod,
                    "order finished"
                );
            },
        );

        let mut detail_lines = out.lines.clone();
        for (k, why) in &out.unavailable {
            detail_lines.push(format!("Couldn't add {k} ({why}); it stays in the /basket"));
        }
        let mut details = detail_lines.join("\n");
        let total = out
            .total
            .map(|t| format!("₹{}", fmt_g(t)))
            .unwrap_or_default();
        let problems: String = out.problems.iter().map(|p| format!("\n- {p}")).collect();

        let text = if out.placed {
            let where_str = to
                .as_ref()
                .map(|(_, label)| format!(" to {label}"))
                .unwrap_or_default();
            let pay = if out.cod {
                "cash on delivery"
            } else {
                "from the wallet"
            };
            format!("✅ Ordered{where_str}, {total} {pay}:")
        } else if out.unconfirmed {
            format!(
                "⚠️ I couldn't confirm the order. Check the shop's app before resending.{problems}"
            )
        } else if out.waiting && out.estimated {
            format!("{}\nSend more to add.", basket_text(hh))
        } else if out.waiting {
            format!(
                "🧺 The shop's total is ₹{}, below the ₹{} minimum; send more to add.",
                fmt_g(out.item_total),
                fmt_g(hh.min_order)
            )
        } else if out.held {
            let mins = HOLD_SECS / 60;
            let text = format!(
                "⏳ I'll order this in {mins} minutes; send more to add, or tap Order now.\n\n{}",
                basket_text(hh)
            );
            let msg = format!("{text}\n{details}").trim().to_string();
            self.hold(chat_id, by_uid, hh, self.deps.hold_duration);
            self.offer_now(chat_id, hh, &msg);
            return Ok(());
        } else if out.asking_first {
            let msg = format!(
                "{}\n\nOrdering is off: tap Order now to order this.",
                basket_text(hh)
            );
            self.offer_now(chat_id, hh, &msg);
            return Ok(());
        } else {
            let text = format!("❌ Not ordered:{problems}");
            if !hh.ledger().basket().is_empty() {
                let kept_msg = if out.over_limit { KEPT_LIMIT } else { KEPT };
                details = format!("{details}\n{kept_msg}");
                let msg = format!("{text}\n{details}").trim().to_string();
                self.offer_now(chat_id, hh, &msg);
                return Ok(());
            }
            text
        };

        let msg = format!("{text}\n{details}").trim().to_string();
        self.tell(chat_id, &msg);
        Ok(())
    }

    fn owner(&self, chat_id: i64, uid: i64, hh: &Household) -> bool {
        if hh.owner != uid {
            self.tell(
                chat_id,
                &format!(
                    "Only {}, who connected this account, can do that.",
                    self.accounts.name(hh.owner)
                ),
            );
        }
        hh.owner == uid
    }

    fn request_access(&self, uid: i64, user: Option<&Map<String, Value>>) {
        let first = user_first_name(user);
        let name = if first.is_empty() { "Someone" } else { first };
        let handle = user_username(user)
            .map(|u| format!(" (@{u})"))
            .unwrap_or_default();
        tracing::info!("access requested");
        let buttons = vec![(format!("✅ Let {name} in"), format!("allow:{uid}"))];
        self.alert_keyed(
            self.cfg.admin_id,
            &format!("access_request:{uid}"),
            &format!("{name}{handle} wants to use the bot."),
            Some(&buttons),
        );
    }

    fn allow(self: &Arc<Self>, uid: i64, new_uid: i64) -> bool {
        if uid != self.cfg.admin_id {
            return false;
        }
        if !self.accounts.is_approved(new_uid) {
            self.accounts.allow(new_uid);
            tracing::info!(granted_user_id = new_uid, "access granted");
            let wanted = self.take_wants_setup(new_uid);
            if let Some(name) = wanted {
                self.tell(new_uid, "🎉 You're in!");
                self.start_setup(new_uid, name);
            } else {
                self.not_set_up(new_uid, "🎉 You're in! ");
            }
        }
        true
    }

    fn start_setup(self: &Arc<Self>, uid: i64, name: String) {
        let (tx, rx) = mpsc::channel();
        let token = self.alloc_token();
        self.lock_state()
            .replies
            .insert(uid, SetupReplyEntry { token, tx });
        let me = Arc::clone(self);
        thread::spawn(move || me.setup(uid, name, token, rx));
    }

    fn not_set_up(&self, chat_id: i64, prefix: &str) {
        let markup = (chat_id > 0).then(connect_button);
        self.say(
            chat_id,
            &format!("{prefix}{NOT_SET_UP}"),
            None,
            markup.as_ref(),
            None,
        );
    }

    fn join(&self, chat_id: i64, uid: i64, name: &str, code: &str, sure: bool) {
        let code = code.trim().to_uppercase();
        let mine = self.accounts.household_of(uid);
        if let Some(ref mine) = mine
            && mine.owner == uid
            && mine.members.len() == 1
        {
            tracing::info!(reason = "owns an account", "invite rejected");
            self.tell(
                chat_id,
                "You have your own shop account here. /leave it first, then open the link.",
            );
            return;
        }
        let other = self
            .accounts
            .invited(&code)
            .and_then(|hid| self.accounts.get(&hid));
        let Some(other) = other else {
            tracing::info!(reason = "expired or used", "invite rejected");
            if self.accounts.allowed(uid)
                || self.allow_unapproved_reply(uid, "bad_invite", UNAPPROVED_INVITE_COOLDOWN_SECS)
            {
                self.tell(
                    chat_id,
                    "That invite link has expired or was used. Ask for a new one.",
                );
            }
            return;
        };
        if !sure
            && let Some(ref mine) = mine
            && other.id != mine.id
        {
            tracing::info!("invite needs confirming");
            let current = if mine.owner == uid {
                "your own".to_string()
            } else {
                format!("{}'s", self.accounts.name(mine.owner))
            };
            let theirs = format!("{}'s", self.accounts.name(other.owner));
            let mut text = format!("This link moves you from {current} shop account to {theirs}.");
            if mine.owner == uid {
                text.push_str("\n\nYou connected the account you're in, so switching logs it out of the shop: the others can't order until one of them sends /setup.");
            }
            let buttons = vec![(format!("Switch to {theirs}"), format!("join:{code}"))];
            self.say(chat_id, &text, Some(&buttons), None, None);
            return;
        }
        if !self.jobs.try_push_join(
            Job::Join {
                chat_id,
                uid,
                name: name.to_string(),
                code,
            },
            logs::get_context(),
            MAX_QUEUED_PER_HOUSEHOLD,
        ) {
            tracing::info!(reason = "join already pending", "invite ignored");
        }
    }

    fn complete_join(&self, chat_id: i64, uid: i64, name: &str, code: &str) {
        let old = self.accounts.household_of(uid);
        if let Some(ref old) = old
            && old.owner == uid
            && old.members.len() == 1
        {
            tracing::info!(reason = "owns an account", "invite rejected");
            self.tell(
                chat_id,
                "You have your own shop account here. /leave it first, then open the link.",
            );
            return;
        }
        let Some(hh) = self.accounts.join(uid, name, code) else {
            tracing::info!(reason = "expired or used", "invite rejected");
            self.tell(
                chat_id,
                "That invite link has expired or was used. Ask for a new one.",
            );
            return;
        };
        if let Some(ref old) = old
            && old.id != hh.id
        {
            self.finish_household_departure(old);
        }
        tracing::info!(household_id = %hh.id, "household joined");
        self.lock_state().wants_setup.remove(&uid);
        let owner = self.accounts.name(hh.owner);
        let welcome = format!(
            "🎉 Welcome! You now order with {owner}'s shop account.\n\n{TRY}\n\n/help shows the rest."
        );
        self.say(chat_id, &welcome, None, Some(&no_keyboard()), None);
        let who = if name.is_empty() {
            uid.to_string()
        } else {
            name.to_string()
        };
        self.tell(
            hh.owner,
            &format!("👋 {who} joined your account and can order now."),
        );
    }

    fn finish_household_departure(&self, old: &Household) {
        let now = self.accounts.get(&old.id);
        let mut dirty = false;
        if now.is_none() {
            let removed_hold = {
                let mut st = self.lock_state();
                if st.hold_by.remove(&old.id).is_some() {
                    dirty = true;
                }
                st.holds.remove(&old.id)
            };
            if let Some(handle) = removed_hold {
                handle.cancel();
            }
            if self.purge_household_picking(&old.id) {
                dirty = true;
            }
        }
        if now.as_ref().is_none_or(|n| n.owner != old.owner)
            && self.lock_state().reconnected.remove(&old.id).is_some()
        {
            dirty = true;
        }
        if dirty {
            self.save();
        }
        if let Some(now) = now
            && now.owner != old.owner
        {
            self.tell(
                now.owner,
                "You now own this shop account. /setup to log it in with yours.",
            );
        }
    }

    fn invite(&self, chat_id: i64, hh: &Household) {
        self.tell(
            chat_id,
            "Forward the next message to one person. The link works once, for 24 hours, and lets them order from your account and wallet.",
        );
        let username = self.lock_state().username.clone();
        let code = self.accounts.invite(&hh.id);
        let link = format!("https://t.me/{username}?start={code}");
        tracing::info!("invite created");
        self.tell(
            chat_id,
            &format!("🛒 Order our groceries with a voice note! Tap to join: {link}"),
        );
    }

    fn members(&self, chat_id: i64, uid: i64, hh: &Household) {
        let names = hh
            .members
            .iter()
            .map(|&m| {
                format!(
                    "{}{}",
                    self.accounts.name(m),
                    if m == hh.owner { " (owner)" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let buttons: Vec<Button> = if uid == hh.owner {
            hh.members
                .iter()
                .filter(|&&m| m != uid)
                .map(|&m| {
                    (
                        format!("Remove {}", self.accounts.name(m)),
                        format!("remove:{m}"),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        self.say(
            chat_id,
            &format!("Ordering with this account: {names}\n/invite adds someone."),
            (!buttons.is_empty()).then_some(buttons.as_slice()),
            None,
            None,
        );
    }

    fn remove(&self, uid: i64, member: i64) -> bool {
        let Some(hh) = self.accounts.household_of(uid) else {
            return false;
        };
        if hh.owner != uid || member == uid || !hh.members.contains(&member) {
            return false;
        }
        self.queue(Job::DropMember {
            chat_id: uid,
            household_id: hh.id,
            member,
        });
        true
    }

    fn leave(&self, chat_id: i64, uid: i64, hh: &Household, arg: &str) {
        if hh.members.len() == 1 && !arg.eq_ignore_ascii_case("yes") {
            self.tell(
                chat_id,
                "You're the only one here, so this deletes the account's login, picks and history. Send /leave yes to go ahead.",
            );
            return;
        }
        self.queue(Job::DropMember {
            chat_id,
            household_id: hh.id.clone(),
            member: uid,
        });
    }

    fn drop_member(&self, chat_id: i64, hh: &Household, member: i64) {
        if !hh.members.contains(&member) {
            return;
        }
        self.accounts.leave(member, &hh.id);
        tracing::info!(
            member_id = member,
            removed = chat_id != member,
            "household left"
        );
        if self.accounts.allowed(member) {
            self.not_set_up(member, "You no longer order with that account. ");
        } else {
            self.say(
                member,
                "You no longer order with that account.",
                None,
                Some(&no_keyboard()),
                None,
            );
        }
        if chat_id != member {
            self.tell(chat_id, &format!("Removed {}.", self.accounts.name(member)));
        }
        self.finish_household_departure(hh);
    }

    fn settings(&self, chat_id: i64, hh: &Household) {
        let ordering = if hh.place_orders {
            "on"
        } else {
            "off, I ask first"
        };
        let delivery = if chat_id < 0 {
            address_label(&hh.address)
        } else {
            hh.address.as_str()
        };
        self.tell(
            chat_id,
            &format!(
                "Delivery: {} (/setup to change)\nDaily limit: ₹{}, ₹{} spent today (/limit 1500)\nSmallest order: ₹{} (/minimum 99)\nPlacing orders: {ordering} (/ordering on or off)",
                delivery,
                fmt_g(hh.daily_cap),
                fmt_g(hh.ledger().spent_today()),
                fmt_g(hh.min_order),
            ),
        );
    }

    fn change(&self, chat_id: i64, hh: &Household, command: &str, arg: &str) {
        let cleaned = arg
            .trim()
            .trim_start_matches('₹')
            .replace(',', "")
            .to_lowercase();
        let parsed = match command {
            "/limit" => parse_rupees(&cleaned)
                .map(|v| {
                    (
                        "daily_cap",
                        HouseholdUpdate {
                            daily_cap: Some(v),
                            ..Default::default()
                        },
                        false,
                    )
                })
                .map_err(|()| ("daily_cap", "1500")),
            "/minimum" => parse_rupees(&cleaned)
                .map(|v| {
                    (
                        "min_order",
                        HouseholdUpdate {
                            min_order: Some(v),
                            ..Default::default()
                        },
                        false,
                    )
                })
                .map_err(|()| ("min_order", "99")),
            "/ordering" => match cleaned.as_str() {
                "on" => Ok((
                    "place_orders",
                    HouseholdUpdate {
                        place_orders: Some(true),
                        ..Default::default()
                    },
                    false,
                )),
                "off" => Ok((
                    "place_orders",
                    HouseholdUpdate {
                        place_orders: Some(false),
                        ..Default::default()
                    },
                    true,
                )),
                _ => Err(("place_orders", "on")),
            },
            _ => return,
        };
        let (key, update, turned_off) = match parsed {
            Ok(v) => v,
            Err((setting, example)) => {
                tracing::info!(setting, "setting rejected");
                self.tell(chat_id, &format!("For example: {command} {example}"));
                return;
            }
        };
        self.accounts.update(&hh.id, update);
        if turned_off && self.unhold(hh, None) {
            self.queue(Job::Order {
                chat_id,
                by_uid: None,
                household_id: hh.id.clone(),
                items: Vec::new(),
                when: "due".to_string(),
            });
        }
        tracing::info!(setting = key, "setting changed");
        if let Some(updated) = self.accounts.get(&hh.id) {
            self.settings(chat_id, &updated);
        }
    }

    fn ask(
        &self,
        uid: i64,
        rx: &mpsc::Receiver<Option<Value>>,
        question: &str,
        wait: Duration,
        markup: Option<&Value>,
        secret: bool,
    ) -> Result<String, SetupError> {
        while rx.try_recv().is_ok() {}
        if self.stopping.load(Ordering::SeqCst) {
            return Err(SetupError::Stopped(RESTARTING.to_string()));
        }
        self.say(uid, question, None, markup, None);
        let msg = match rx.recv_timeout(wait) {
            Ok(Some(msg)) => msg,
            Ok(None) | Err(RecvTimeoutError::Disconnected) => {
                return Err(SetupError::Stopped(RESTARTING.to_string()));
            }
            Err(RecvTimeoutError::Timeout) => {
                tracing::info!(seconds = wait.as_secs(), "setup answer timed out");
                return Err(SetupError::Stopped(
                    "I didn't hear back, so I stopped".to_string(),
                ));
            }
        };
        if secret && let Some(mid) = msg.get("message_id").and_then(Value::as_i64) {
            self.deps.tg.delete(uid, mid);
        }
        let answer = msg
            .get("contact")
            .and_then(|c| c.get("phone_number"))
            .and_then(Value::as_str)
            .or_else(|| msg.get("text").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_string();
        if answer.starts_with('/') {
            return Err(SetupError::Stopped("Stopped".to_string()));
        }
        Ok(answer)
    }

    fn stopped(&self, uid: i64, reason: &str) {
        self.say(
            uid,
            &format!(
                "❌ {}. Nothing changed; send /setup to try again.",
                capitalize_first(reason)
            ),
            None,
            Some(&no_keyboard()),
            None,
        );
    }

    fn setup(&self, uid: i64, name: String, token: u64, rx: mpsc::Receiver<Option<Value>>) {
        logs::clear_context();
        logs::bind_context("user_id", uid);
        logs::bind_context("chat_id", uid);
        tracing::info!("setup started");
        let session = self.cfg.data_dir.join(format!(".login-{uid}.json"));

        struct SetupCleanup<'a> {
            bot: &'a BotInner,
            uid: i64,
            token: u64,
            session: PathBuf,
        }
        impl Drop for SetupCleanup<'_> {
            fn drop(&mut self) {
                let mut st = self.bot.lock_state();
                if st
                    .replies
                    .get(&self.uid)
                    .is_some_and(|e| e.token == self.token)
                {
                    st.replies.remove(&self.uid);
                }
                let _ = fs::remove_file(&self.session);
            }
        }
        let _cleanup = SetupCleanup {
            bot: self,
            uid,
            token,
            session: session.clone(),
        };

        let res = catch_unwind(AssertUnwindSafe(|| {
            self.setup_steps(uid, &name, &session, &rx)
        }));
        match res {
            Ok(Ok(())) => {}
            Ok(Err(SetupError::Stopped(reason))) => {
                tracing::info!(error = %reason, "setup stopped");
                self.stopped(uid, &reason);
            }
            Ok(Err(SetupError::Shop(e))) => {
                tracing::info!(error = %e.logged, "setup stopped");
                self.stopped(uid, &e.text);
            }
            Ok(Err(SetupError::Unexpected)) | Err(_) => {
                tracing::error!("setup failed");
                self.stopped(uid, "the shop's sign-in wasn't what I expected");
            }
        }
    }

    fn setup_steps(
        &self,
        uid: i64,
        name: &str,
        session: &Path,
        rx: &mpsc::Receiver<Option<Value>>,
    ) -> Result<(), SetupError> {
        let phone_raw = self.ask(
            uid,
            rx,
            "Let's connect your shop account 🛒  Step 1 of 3\n\nTap the button to share the phone number you log in to the shop with, or type it. I only use it to log in, and I delete it from this chat. (/cancel stops)",
            Duration::from_secs(ANSWER_WAIT_SECS),
            Some(&share_phone()),
            true,
        )?;
        let digits: String = phone_raw.chars().filter(char::is_ascii_digit).collect();
        let phone = if digits.len() >= 10 {
            &digits[digits.len() - 10..]
        } else {
            &digits
        };
        if phone.len() != 10 {
            return Err(SetupError::Stopped(
                "That doesn't look like a 10-digit mobile number".to_string(),
            ));
        }
        self.say(
            uid,
            &format!(
                "Thanks! Asking the shop for a login code for ••••••{}…",
                &phone[6..]
            ),
            None,
            Some(&no_keyboard()),
            None,
        );
        let mut login = self.deps.login.create();
        login.request_otp(phone)?;
        tracing::info!("login code requested");
        let otp = self.ask(
            uid,
            rx,
            "📩 Step 2 of 3\n\nThe shop just texted you a login code. Send it here:",
            Duration::from_secs(OTP_WAIT_SECS),
            None,
            true,
        )?;
        let code: String = otp.chars().filter(char::is_ascii_digit).collect();
        let tokens = login.enter_otp(&code)?;
        store::write(session, &tokens).map_err(|_| SetupError::Unexpected)?;
        tracing::info!("logged in");
        self.tell(
            uid,
            "✅ Logged in!\n\n📍 Step 3 of 3: where should orders go?",
        );
        let address = {
            let mut z = self.deps.shop.open(session)?;
            self.choose_address(uid, rx, z.as_mut())?
        };
        let hh = self
            .accounts
            .connect(uid, name, &address.id, &address.to_string(), session);
        if self.lock_state().reconnected.remove(&hh.id).is_some() {
            self.save();
        }
        tracing::info!(household_id = %hh.id, "household connected");
        let paid = if hh.place_orders {
            "paid from your wallet or on delivery"
        } else {
            "each one once you tap Order now (/ordering on)"
        };
        let suffix = if name.is_empty() {
            String::new()
        } else {
            format!(", {name}")
        };
        self.say(
            uid,
            &format!(
                "🎉 You're all set{suffix}!\n\n{TRY}\n\nOrders go to {}, {paid}, up to ₹{} a day (/settings). Want family to order too? Send /invite.",
                address.label,
                fmt_g(hh.daily_cap),
            ),
            None,
            Some(&no_keyboard()),
            None,
        );
        Ok(())
    }

    fn choose_address(
        &self,
        uid: i64,
        rx: &mpsc::Receiver<Option<Value>>,
        z: &mut dyn ShopSession,
    ) -> Result<Address, SetupError> {
        let saved = z.addresses()?;
        if saved.is_empty() {
            return Err(SetupError::Stopped(
                "Your shop account has no saved address; add one in the shop's app first"
                    .to_string(),
            ));
        }
        let listed = saved
            .iter()
            .enumerate()
            .map(|(i, a)| format!("{}. {} · {}", i + 1, a.label, a.line))
            .collect::<Vec<_>>()
            .join("\n\n");
        let rows: Vec<Value> = saved
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let label: String = format!("{}. {a}", i + 1).chars().take(48).collect();
                json!([{"text": label}])
            })
            .collect();
        let keyboard = json!({
            "keyboard": rows,
            "resize_keyboard": true,
        });
        for _ in 0..3 {
            let answer = self.ask(
                uid,
                rx,
                &format!("Your saved addresses:\n\n{listed}\n\nWhich one should orders go to?"),
                Duration::from_secs(ANSWER_WAIT_SECS),
                Some(&keyboard),
                false,
            )?;
            let digits: String = answer
                .trim_start()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(n) = digits.parse::<usize>()
                && (1..=saved.len()).contains(&n)
            {
                tracing::info!(option = n, saved = saved.len(), "address picked");
                return Ok(z.deliver_to(&saved[n - 1].id)?);
            }
            tracing::info!("address answer not understood");
        }
        Err(SetupError::Stopped(
            "We couldn't settle on an address".to_string(),
        ))
    }
}

pub struct Bot {
    inner: Arc<BotInner>,
}

impl Bot {
    pub fn new(cfg: Config) -> Self {
        let deps = BotDeps::production(&cfg);
        Self::with_deps(cfg, deps)
    }

    pub fn with_deps(cfg: Config, deps: BotDeps) -> Self {
        Self {
            inner: Arc::new(BotInner::new(cfg, deps)),
        }
    }

    pub fn run(&self) {
        self.inner.run_loop(true);
    }

    /// Runs the bot loop without registering `SIGTERM` (for tests running in parallel).
    pub fn run_without_signals(&self) {
        self.inner.run_loop(false);
    }

    /// Starts the single FIFO worker thread (idempotent).
    pub fn start_worker(&self) {
        self.inner.start_worker();
    }

    pub fn accounts(&self) -> &Accounts {
        &self.inner.accounts
    }

    pub fn saved_path(&self) -> &Path {
        &self.inner.saved
    }

    pub fn offset(&self) -> Option<i64> {
        self.inner.lock_state().offset
    }

    pub fn set_offset(&self, offset: Option<i64>) {
        self.inner.lock_state().offset = offset;
    }

    pub fn set_stopping(&self) {
        self.inner.signal_stop();
    }

    pub fn drain(&self) {
        self.inner.drain();
    }

    pub fn resume(&self) {
        self.inner.resume();
    }

    pub fn save(&self) {
        self.inner.save();
    }

    pub fn health(&self) {
        self.inner.health();
    }

    pub fn on_message(&self, msg: &Value) {
        self.inner.on_message(msg);
    }

    pub fn on_button(&self, cb: &Value) {
        self.inner.on_button(cb);
    }

    pub fn pick(&self, hh: &Household, data: &str) {
        self.inner.pick(hh, None, data);
    }

    pub fn offer(&self, chat_id: i64, choice: &Choice, qty: &Qty, data: &str) -> Option<i64> {
        self.inner.offer(chat_id, choice, qty, data, None)
    }

    pub fn reset_items(&self, chat_id: i64, hh: &Household, names: &[String]) {
        let _ = self.inner.reset(chat_id, hh, names, &HashSet::new());
    }

    pub fn settled(&self, chat_id: i64, hh: &Household, picking: Picking) {
        let _ = self.inner.settled(chat_id, None, hh, picking);
    }

    pub fn enqueue_custom(
        &self,
        chat_id: i64,
        name: &'static str,
        func: impl FnOnce() + Send + 'static,
    ) {
        self.inner.queue(Job::Custom {
            chat_id,
            name,
            func: Box::new(func),
        });
    }

    pub fn enqueue_clear(&self, chat_id: i64, household_id: String) {
        self.inner.queue(Job::Clear {
            chat_id,
            household_id,
        });
    }

    pub fn enqueue_handle(&self, chat_id: i64, uid: i64, household_id: String, text: String) {
        self.inner.queue(Job::Handle {
            chat_id,
            uid,
            household_id,
            text,
        });
    }

    pub fn enqueue_settled(&self, chat_id: i64, household_id: String, picking: Picking) {
        self.inner.queue(Job::Settled {
            chat_id,
            by_uid: None,
            household_id,
            picking: Box::new(picking),
        });
    }

    pub fn wait_idle(&self) {
        self.inner.jobs.join();
    }

    pub fn unfinished_tasks(&self) -> usize {
        self.inner.jobs.unfinished_tasks()
    }

    pub fn has_holds(&self) -> bool {
        !self.inner.lock_state().holds.is_empty()
    }

    pub fn has_hold(&self, household_id: &str) -> bool {
        self.inner.lock_state().holds.contains_key(household_id)
    }

    pub fn hold_token(&self, household_id: &str) -> Option<u64> {
        self.inner
            .lock_state()
            .holds
            .get(household_id)
            .map(|h| h.token)
    }

    pub fn with_picking<R>(&self, f: impl FnOnce(&mut IndexMap<String, Picking>) -> R) -> R {
        let mut st = self.inner.lock_state();
        f(&mut st.picking)
    }

    pub fn age_unapproved_replies(&self, delta: chrono::Duration) {
        let mut st = self.inner.lock_state();
        for expires_at in st.unapproved_replied.values_mut() {
            *expires_at -= delta;
        }
    }
}

impl Drop for Bot {
    fn drop(&mut self) {
        self.inner.signal_stop();
        self.inner.cancel_pending();
        self.inner.jobs.close();
    }
}
