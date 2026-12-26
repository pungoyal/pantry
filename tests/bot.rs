use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{Duration as ChronoDuration, Local};
use indexmap::IndexMap;
use serde_json::{Value, json};
use tempfile::TempDir;

use pantry::accounts::{Household, HouseholdUpdate};
use pantry::bot::{
    Bot, BotDeps, CARDS, CONNECT, KEPT_LIMIT, MAX_QUEUED_PER_HOUSEHOLD, PICK_WAIT_SECS, Picking,
    RECONNECT, connect_button, no_keyboard, order_now, share_phone,
};
use pantry::catalog::{Choice, Product, Qty};
use pantry::config::Config;
use pantry::intent::{IntentDecider, IntentError, IntentReader, Request};
use pantry::ledger::Ledger;
use pantry::logs::{self, LogContext};
use pantry::shop::{
    self, Address, Cart, LoginFactory, Rules, ShopError, ShopFactory, ShopLogin, ShopSession, Stock,
};
use pantry::speech::{SpeechError, Transcribe};
use pantry::store;
use pantry::telegram::{Button, PrefetchedPhoto, TelegramApi, TelegramError};

const ADMIN: i64 = 1;
const NEW: i64 = 42;

fn addr_home() -> Address {
    Address {
        id: "addr-home".to_string(),
        label: "Home".to_string(),
        line: "T6/503, MG Road".to_string(),
    }
}

fn addr_work() -> Address {
    Address {
        id: "addr-work".to_string(),
        label: "Work".to_string(),
        line: "Tower 3".to_string(),
    }
}

fn one(p: Product) -> Choice {
    Choice::new(p.name.clone(), vec![p])
}

fn amul() -> Vec<Product> {
    vec![
        Product {
            name: "Amul Cow Milk".to_string(),
            size: "500 ml".to_string(),
            url: "https://shop.example/amul/500 ml".to_string(),
            price: "₹36".to_string(),
            image: String::new(),
            mrp: String::new(),
            family: "amul".to_string(),
        },
        Product {
            name: "Amul Cow Milk".to_string(),
            size: "1 l".to_string(),
            url: "https://shop.example/amul/1 l".to_string(),
            price: "₹70".to_string(),
            image: String::new(),
            mrp: String::new(),
            family: "amul".to_string(),
        },
    ]
}

fn dairy() -> Product {
    Product {
        name: "Mother Dairy Cow Milk".to_string(),
        size: "1 l".to_string(),
        url: "https://shop.example/dairy".to_string(),
        price: "₹68".to_string(),
        image: String::new(),
        mrp: String::new(),
        family: "dairy".to_string(),
    }
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

// ---------------------------------------------------------------------------
// Deterministic Fakes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SentMessage {
    id: i64,
    chat_id: i64,
    text: String,
    buttons: Option<Vec<Button>>,
    markup: Option<Value>,
    entities: Option<Vec<Value>>,
}

type SendHook = Arc<dyn Fn(i64, &str, Option<&[Button]>) + Send + Sync>;
type UpdatesFn = Box<dyn FnMut(Option<i64>) -> Result<Vec<Value>, TelegramError> + Send>;

struct FakeTelegramState {
    sent: Vec<SentMessage>,
    answers: Vec<Option<String>>,
    unbuttoned: HashSet<(i64, i64)>,
    deleted: Vec<(i64, i64)>,
    edited: Vec<(i64, i64, String)>,
    fail_send: bool,
    send_hook: Option<SendHook>,
    updates_fn: Option<UpdatesFn>,
    download_path: Option<PathBuf>,
    prefetched: HashMap<String, PrefetchedPhoto>,
    prefetch_batches: Vec<Vec<String>>,
    photo_url_calls: Vec<(i64, String, String)>,
    photo_bytes_calls: Vec<(i64, PrefetchedPhoto, String)>,
}

struct FakeTelegram {
    state: Mutex<FakeTelegramState>,
    cvar: Condvar,
}

impl FakeTelegram {
    fn new() -> Self {
        Self {
            state: Mutex::new(FakeTelegramState {
                sent: Vec::new(),
                answers: Vec::new(),
                unbuttoned: HashSet::new(),
                deleted: Vec::new(),
                edited: Vec::new(),
                fail_send: false,
                send_hook: None,
                updates_fn: None,
                download_path: None,
                prefetched: HashMap::new(),
                prefetch_batches: Vec::new(),
                photo_url_calls: Vec::new(),
                photo_bytes_calls: Vec::new(),
            }),
            cvar: Condvar::new(),
        }
    }

    fn set_prefetched(&self, url: impl Into<String>, photo: PrefetchedPhoto) {
        self.state
            .lock()
            .unwrap()
            .prefetched
            .insert(url.into(), photo);
    }

    fn prefetch_batches(&self) -> Vec<Vec<String>> {
        self.state.lock().unwrap().prefetch_batches.clone()
    }

    fn photo_url_calls(&self) -> Vec<(i64, String, String)> {
        self.state.lock().unwrap().photo_url_calls.clone()
    }

    fn photo_bytes_calls(&self) -> Vec<(i64, PrefetchedPhoto, String)> {
        self.state.lock().unwrap().photo_bytes_calls.clone()
    }

    fn sent(&self) -> Vec<SentMessage> {
        self.state.lock().unwrap().sent.clone()
    }

    fn answers(&self) -> Vec<Option<String>> {
        self.state.lock().unwrap().answers.clone()
    }

    fn unbuttoned(&self) -> HashSet<(i64, i64)> {
        self.state.lock().unwrap().unbuttoned.clone()
    }

    fn deleted(&self) -> Vec<(i64, i64)> {
        self.state.lock().unwrap().deleted.clone()
    }

    fn edited(&self) -> Vec<(i64, i64, String)> {
        self.state.lock().unwrap().edited.clone()
    }

    fn set_fail_send(&self, fail: bool) {
        self.state.lock().unwrap().fail_send = fail;
    }

    fn set_send_hook(&self, hook: Option<SendHook>) {
        self.state.lock().unwrap().send_hook = hook;
    }

    fn set_updates_fn<F>(&self, f: F)
    where
        F: FnMut(Option<i64>) -> Result<Vec<Value>, TelegramError> + Send + 'static,
    {
        self.state.lock().unwrap().updates_fn = Some(Box::new(f));
    }

    fn set_download_path(&self, path: PathBuf) {
        self.state.lock().unwrap().download_path = Some(path);
    }

    fn wait_for_msg<F>(&self, desc: &str, chat: i64, pred: F) -> SentMessage
    where
        F: Fn(&SentMessage) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(m) = st.sent.iter().rfind(|m| m.chat_id == chat && pred(m)) {
                return m.clone();
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                let texts: Vec<&str> = st
                    .sent
                    .iter()
                    .filter(|m| m.chat_id == chat)
                    .map(|m| m.text.as_str())
                    .collect();
                panic!("never said {desc} to chat {chat}: {texts:?}");
            }
            let (guard, _) = self.cvar.wait_timeout(st, rem).unwrap();
            st = guard;
        }
    }

    fn wait_first_msg<F>(&self, desc: &str, chat: i64, pred: F) -> SentMessage
    where
        F: Fn(&SentMessage) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(m) = st.sent.iter().find(|m| m.chat_id == chat && pred(m)) {
                return m.clone();
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                let texts: Vec<&str> = st
                    .sent
                    .iter()
                    .filter(|m| m.chat_id == chat)
                    .map(|m| m.text.as_str())
                    .collect();
                panic!("never said {desc} to chat {chat}: {texts:?}");
            }
            let (guard, _) = self.cvar.wait_timeout(st, rem).unwrap();
            st = guard;
        }
    }
}

impl TelegramApi for FakeTelegram {
    fn call(&self, _method: &str, _t: Duration, _params: Value) -> Result<Value, TelegramError> {
        Ok(Value::Null)
    }

    fn send(
        &self,
        chat_id: i64,
        text: &str,
        buttons: Option<&[Button]>,
        markup: Option<&Value>,
        entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError> {
        let hook = self.state.lock().unwrap().send_hook.clone();
        if let Some(hook) = hook {
            hook(chat_id, text, buttons);
        }
        let mut st = self.state.lock().unwrap();
        if st.fail_send {
            return Err(TelegramError("send failed".to_string()));
        }
        let id = st.sent.len() as i64 + 1;
        st.sent.push(SentMessage {
            id,
            chat_id,
            text: text.to_string(),
            buttons: buttons.map(|b| b.to_vec()),
            markup: markup.cloned(),
            entities: entities.map(|e| e.to_vec()),
        });
        self.cvar.notify_all();
        Ok(id)
    }

    fn delete(&self, chat_id: i64, message_id: i64) {
        self.state
            .lock()
            .unwrap()
            .deleted
            .push((chat_id, message_id));
    }

    fn send_photo(
        &self,
        chat_id: i64,
        url: &str,
        caption: &str,
        buttons: &[Button],
        entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError> {
        self.state.lock().unwrap().photo_url_calls.push((
            chat_id,
            url.to_string(),
            caption.to_string(),
        ));
        self.send(chat_id, caption, Some(buttons), None, entities)
    }

    fn prefetch_photos(&self, urls: &[&str]) -> Vec<Option<PrefetchedPhoto>> {
        let mut st = self.state.lock().unwrap();
        st.prefetch_batches
            .push(urls.iter().map(|u| (*u).to_string()).collect());
        urls.iter()
            .map(|u| st.prefetched.get(*u).cloned())
            .collect()
    }

    fn send_photo_bytes(
        &self,
        chat_id: i64,
        photo: &PrefetchedPhoto,
        caption: &str,
        buttons: &[Button],
        entities: Option<&[Value]>,
    ) -> Result<i64, TelegramError> {
        self.state.lock().unwrap().photo_bytes_calls.push((
            chat_id,
            photo.clone(),
            caption.to_string(),
        ));
        self.send(chat_id, caption, Some(buttons), None, entities)
    }

    fn edit_text(&self, chat_id: i64, message_id: i64, text: &str) {
        self.state
            .lock()
            .unwrap()
            .edited
            .push((chat_id, message_id, text.to_string()));
    }

    fn remove_buttons(&self, chat_id: i64, message_id: i64) {
        self.state
            .lock()
            .unwrap()
            .unbuttoned
            .insert((chat_id, message_id));
    }

    fn answer(&self, _callback_id: &str, text: Option<&str>) {
        self.state
            .lock()
            .unwrap()
            .answers
            .push(text.map(String::from));
    }

    fn updates(&self, offset: Option<i64>) -> Result<Vec<Value>, TelegramError> {
        let mut func = self.state.lock().unwrap().updates_fn.take();
        let res = match func.as_mut() {
            Some(f) => f(offset),
            None => Ok(Vec::new()),
        };
        if let Some(f) = func {
            self.state.lock().unwrap().updates_fn = Some(f);
        }
        res
    }

    fn download(&self, _file_id: &str) -> Result<PathBuf, TelegramError> {
        self.state
            .lock()
            .unwrap()
            .download_path
            .clone()
            .ok_or_else(|| TelegramError("no download file".to_string()))
    }

    fn setup(
        &self,
        _name: &str,
        _commands: &[(&str, &str)],
        _description: &str,
        _short: &str,
    ) -> Result<String, TelegramError> {
        Ok("joey".to_string())
    }
}

struct FakeLogin;

impl ShopLogin for FakeLogin {
    fn request_otp(&mut self, phone: &str) -> Result<(), ShopError> {
        assert_eq!(phone, "9876543210");
        Ok(())
    }

    fn enter_otp(&mut self, code: &str) -> Result<Value, ShopError> {
        assert_eq!(code, "123456");
        Ok(json!({
            "client_id": "c",
            "access_token": "a",
            "refresh_token": "r",
            "expires_at": now_epoch() + 604800.0,
        }))
    }
}

struct FakeLoginFactory;

impl LoginFactory for FakeLoginFactory {
    fn create(&self) -> Box<dyn ShopLogin> {
        Box::new(FakeLogin)
    }
}

#[derive(Clone)]
enum FailKind {
    Shop(ShopError),
    Panic(String),
}

type SearchFn = Box<dyn Fn(&str, usize) -> Vec<Product> + Send>;
type PastOrdersFn = Box<dyn Fn(usize, usize) -> Vec<(String, i64)> + Send>;
type PriceFn = Box<dyn Fn(&Product) -> String + Send>;
type DeliverHook = Arc<dyn Fn(&Path, &str) -> Result<Address, ShopError> + Send + Sync>;

struct FakeShopState {
    fail: Option<FailKind>,
    place_fail: Option<FailKind>,
    opened: usize,
    unit: i64,
    gone: HashSet<String>,
    why: String,
    limits: HashMap<String, i64>,
    cart: IndexMap<Product, i64>,
    orders: i64,
    placed_to: Vec<String>,
    addresses: Vec<Address>,
    search_fn: Option<SearchFn>,
    past_orders_fn: Option<PastOrdersFn>,
    price_fn: Option<PriceFn>,
    deliver_hook: Option<DeliverHook>,
}

impl FakeShopState {
    fn new() -> Self {
        Self {
            fail: None,
            place_fail: None,
            opened: 0,
            unit: 60,
            gone: HashSet::new(),
            why: "out of stock".to_string(),
            limits: HashMap::new(),
            cart: IndexMap::new(),
            orders: 0,
            placed_to: Vec::new(),
            addresses: vec![addr_home(), addr_work()],
            search_fn: None,
            past_orders_fn: None,
            price_fn: None,
            deliver_hook: None,
        }
    }
}

struct FakeShopFactory {
    state: Arc<Mutex<FakeShopState>>,
}

impl FakeShopFactory {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeShopState::new())),
        }
    }
}

struct FakeShopSession {
    login_file: PathBuf,
    state: Arc<Mutex<FakeShopState>>,
}

impl ShopFactory for FakeShopFactory {
    fn open(&self, login_file: &Path) -> Result<Box<dyn ShopSession>, ShopError> {
        self.state.lock().unwrap().opened += 1;
        Ok(Box::new(FakeShopSession {
            login_file: login_file.to_path_buf(),
            state: Arc::clone(&self.state),
        }))
    }
}

impl ShopSession for FakeShopSession {
    fn addresses(&mut self) -> Result<Vec<Address>, ShopError> {
        Ok(self.state.lock().unwrap().addresses.clone())
    }

    fn deliver_to(&mut self, address_id: &str) -> Result<Address, ShopError> {
        let hook = self.state.lock().unwrap().deliver_hook.clone();
        if let Some(hook) = hook {
            return hook(&self.login_file, address_id);
        }
        let st = self.state.lock().unwrap();
        if let Some(fail) = st.fail.clone() {
            drop(st);
            match fail {
                FailKind::Shop(e) => return Err(e),
                FailKind::Panic(msg) => panic!("{msg}"),
            }
        }
        Ok(st
            .addresses
            .iter()
            .find(|a| a.id == address_id)
            .cloned()
            .unwrap_or_else(addr_home))
    }

    fn search(&mut self, query: &str, limit: usize) -> Result<Vec<Product>, ShopError> {
        let st = self.state.lock().unwrap();
        if let Some(ref f) = st.search_fn {
            return Ok(f(query, limit));
        }
        let title = {
            let mut chars = query.chars();
            match chars.next() {
                Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        };
        Ok(vec![
            Product {
                name: format!("{title} 1"),
                size: "1 pc".to_string(),
                url: format!("https://shop.example/{query}/1"),
                price: "₹60".to_string(),
                image: String::new(),
                mrp: String::new(),
                family: String::new(),
            },
            Product {
                name: format!("{title} 2"),
                size: "1 pc".to_string(),
                url: format!("https://shop.example/{query}/2"),
                price: "₹60".to_string(),
                image: String::new(),
                mrp: String::new(),
                family: String::new(),
            },
        ])
    }

    fn stock(&mut self, product: &Product) -> Result<Stock, ShopError> {
        let st = self.state.lock().unwrap();
        if st.gone.contains(&product.name) {
            return Ok(Stock::Unavailable(st.why.clone()));
        }
        let max = st.limits.get(&product.label()).copied().unwrap_or(9);
        Ok(Stock::Available(max))
    }

    fn price(&self, product: &Product) -> String {
        let st = self.state.lock().unwrap();
        if let Some(ref f) = st.price_fn {
            return f(product);
        }
        String::new()
    }

    fn fill(&mut self, items: &IndexMap<Product, i64>) -> Result<(), ShopError> {
        self.state.lock().unwrap().cart = items.clone();
        Ok(())
    }

    fn review(
        &mut self,
        expected: &IndexMap<Product, i64>,
        rules: &Rules,
    ) -> Result<Cart, ShopError> {
        let st = self.state.lock().unwrap();
        assert_eq!(expected, &st.cart);
        let qty_sum: i64 = expected.values().sum();
        let total = (st.unit * qty_sum) as f64;
        let price_str = format!("₹{}", st.unit);
        let prices: IndexMap<Product, String> = expected
            .keys()
            .map(|p| (p.clone(), price_str.clone()))
            .collect();
        let problems = if total > rules.budget {
            vec!["over today's limit".to_string()]
        } else {
            Vec::new()
        };
        Ok(Cart {
            total: Some(total),
            item_total: total,
            problems,
            cod: false,
            prices,
        })
    }

    fn place(&mut self, rules: &Rules, _cod: bool) -> Result<Option<String>, ShopError> {
        let mut st = self.state.lock().unwrap();
        if let Some(fail) = st.place_fail.clone() {
            drop(st);
            match fail {
                FailKind::Shop(e) => return Err(e),
                FailKind::Panic(msg) => panic!("{msg}"),
            }
        }
        st.orders += 1;
        st.placed_to.push(rules.address_id.clone());
        Ok(Some(st.orders.to_string()))
    }

    fn confirm(&mut self, placed: Option<&str>) -> bool {
        let st = self.state.lock().unwrap();
        placed == Some(st.orders.to_string().as_str())
    }

    fn past_orders(&mut self, limit: usize, pages: usize) -> Vec<(String, i64)> {
        let st = self.state.lock().unwrap();
        if let Some(ref f) = st.past_orders_fn {
            return f(limit, pages);
        }
        Vec::new()
    }
}

fn read_list(text: &str, _vocab: &[String], _basket: &[String]) -> Result<Request, IntentError> {
    let mut items = Vec::new();
    for part in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((q, name)) = part.split_once(' ')
            && let Ok(n) = q.parse::<i64>()
        {
            items.push((name.to_string(), Qty::Packs(n)));
        } else {
            items.push((part.to_string(), Qty::Packs(1)));
        }
    }
    Ok(Request {
        add: items,
        ..Default::default()
    })
}

type ReadFn = Box<dyn FnMut(&str, &[String], &[String]) -> Result<Request, IntentError> + Send>;

struct FakeReader {
    func: Mutex<ReadFn>,
}

impl FakeReader {
    fn new() -> Self {
        Self {
            func: Mutex::new(Box::new(read_list)),
        }
    }

    fn set_request(&self, req: Request) {
        *self.func.lock().unwrap() = Box::new(move |_, _, _| Ok(req.clone()));
    }

    fn set_fn<F>(&self, f: F)
    where
        F: FnMut(&str, &[String], &[String]) -> Result<Request, IntentError> + Send + 'static,
    {
        *self.func.lock().unwrap() = Box::new(f);
    }
}

impl IntentReader for FakeReader {
    fn read(
        &self,
        text: &str,
        vocabulary: &[String],
        basket: &[String],
    ) -> Result<Request, IntentError> {
        (self.func.lock().unwrap())(text, vocabulary, basket)
    }
}

type IsForBotFn = Box<dyn FnMut(&str, &[String], &[String]) -> bool + Send>;
type RankPicksFn =
    Box<dyn FnMut(&str, &Qty, &[Choice], usize, Option<usize>) -> Vec<Choice> + Send>;
type MatchAddressFn = Box<dyn FnMut(&str, &[String]) -> Option<usize> + Send>;
type MatchPastFn = Box<dyn FnMut(&str, &[(String, i64)]) -> Vec<usize> + Send>;

struct FakeDecider {
    is_for_bot: Mutex<IsForBotFn>,
    rank_picks: Mutex<RankPicksFn>,
    match_address: Mutex<MatchAddressFn>,
    match_past: Mutex<MatchPastFn>,
}

impl FakeDecider {
    fn new() -> Self {
        Self {
            is_for_bot: Mutex::new(Box::new(|_, _, _| true)),
            rank_picks: Mutex::new(Box::new(|_, _, choices, limit, _| {
                choices.iter().take(limit).cloned().collect()
            })),
            match_address: Mutex::new(Box::new(|_, _| None)),
            match_past: Mutex::new(Box::new(|_, _| Vec::new())),
        }
    }
}

impl IntentDecider for FakeDecider {
    fn is_for_bot(&self, text: &str, vocabulary: &[String], basket: &[String]) -> bool {
        (self.is_for_bot.lock().unwrap())(text, vocabulary, basket)
    }

    fn rank_picks(
        &self,
        asked: &str,
        qty: &Qty,
        choices: &[Choice],
        limit: usize,
        page_size: Option<usize>,
    ) -> Vec<Choice> {
        (self.rank_picks.lock().unwrap())(asked, qty, choices, limit, page_size)
    }

    fn match_address(&self, spoken: &str, labels: &[String]) -> Option<usize> {
        (self.match_address.lock().unwrap())(spoken, labels)
    }

    fn match_past(&self, asked: &str, candidates: &[(String, i64)]) -> Vec<usize> {
        (self.match_past.lock().unwrap())(asked, candidates)
    }
}

struct FakeTranscriber {
    result: Mutex<String>,
}

impl FakeTranscriber {
    fn new() -> Self {
        Self {
            result: Mutex::new(String::new()),
        }
    }

    fn set_text(&self, text: &str) {
        *self.result.lock().unwrap() = text.to_string();
    }
}

impl Transcribe for FakeTranscriber {
    fn transcribe(&self, _audio: &Path, _vocabulary: &[String]) -> Result<String, SpeechError> {
        Ok(self.result.lock().unwrap().clone())
    }
}

// ---------------------------------------------------------------------------
// Test Harness & Helpers
// ---------------------------------------------------------------------------

struct Harness {
    _dir: TempDir,
    cfg: Config,
    bot: Arc<Bot>,
    tg: Arc<FakeTelegram>,
    shop: Arc<FakeShopFactory>,
    read: Arc<FakeReader>,
    decide: Arc<FakeDecider>,
    transcribe: Arc<FakeTranscriber>,
}

impl Harness {
    fn new() -> Self {
        Self::with_durations(
            Duration::from_secs(180),
            Duration::from_secs(60),
            Duration::from_secs(PICK_WAIT_SECS),
        )
    }

    fn with_durations(hold: Duration, pick_hold: Duration, pick_wait: Duration) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            telegram_token: "token".to_string(),
            admin_id: ADMIN,
            data_dir: dir.path().to_path_buf(),
            health_hour: 9,
            gemini_api_key: "key".to_string(),
        };
        let tg = Arc::new(FakeTelegram::new());
        let shop = Arc::new(FakeShopFactory::new());
        let read = Arc::new(FakeReader::new());
        let decide = Arc::new(FakeDecider::new());
        let transcribe = Arc::new(FakeTranscriber::new());
        let deps = BotDeps {
            tg: tg.clone(),
            shop: shop.clone(),
            login: Arc::new(FakeLoginFactory),
            transcribe: transcribe.clone(),
            read: read.clone(),
            decide: decide.clone(),
            hold_duration: hold,
            pick_hold_duration: pick_hold,
            pick_wait_duration: pick_wait,
        };
        let bot = Arc::new(Bot::with_deps(cfg.clone(), deps));
        bot.start_worker();
        Self {
            _dir: dir,
            cfg,
            bot,
            tg,
            shop,
            read,
            decide,
            transcribe,
        }
    }

    fn connect_shop(&self) -> Household {
        let session = self.cfg.data_dir.join("state.json");
        fs::write(&session, "{}").unwrap();
        let addr = addr_home();
        let hh = self
            .bot
            .accounts()
            .connect(NEW, "Asha", &addr.id, &addr.to_string(), &session);
        self.bot.accounts().allow(NEW);
        for item in ["bread", "milk"] {
            let title = format!(
                "{}{}",
                item.chars().next().unwrap().to_uppercase(),
                &item[1..]
            );
            hh.catalog().learn(
                item,
                &one(Product {
                    name: title,
                    size: "1 pc".to_string(),
                    url: format!("https://shop.example/{item}"),
                    price: "₹60".to_string(),
                    image: String::new(),
                    mrp: String::new(),
                    family: String::new(),
                }),
                None,
            );
        }
        hh
    }

    fn restarted(&self) -> Bot {
        let deps = BotDeps {
            tg: self.tg.clone(),
            shop: self.shop.clone(),
            login: Arc::new(FakeLoginFactory),
            transcribe: self.transcribe.clone(),
            read: self.read.clone(),
            decide: self.decide.clone(),
            hold_duration: Duration::from_secs(180),
            pick_hold_duration: Duration::from_secs(60),
            pick_wait_duration: Duration::from_secs(PICK_WAIT_SECS),
        };
        let b = Bot::with_deps(self.cfg.clone(), deps);
        b.start_worker();
        b
    }

    fn said(&self, start: &str, chat: i64) -> SentMessage {
        self.tg
            .wait_first_msg(&format!("starts_with({start:?})"), chat, |m| {
                m.text.starts_with(start)
            })
    }

    fn sent(&self, start: &str, chat: i64, having: &str) -> String {
        self.tg
            .wait_for_msg(
                &format!("starts_with({start:?}) having({having:?})"),
                chat,
                |m| m.text.starts_with(start) && m.text.contains(having),
            )
            .text
    }

    fn tap(&self, hh: &Household, offer: Option<(i64, i64)>, uid: i64, household: Option<&str>) {
        let (chat_id, message_id) = match offer {
            Some(o) => o,
            None => {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if let Some(o) = hh.ledger().offer() {
                        break o;
                    }
                    assert!(Instant::now() < deadline, "offer never recorded");
                    thread::sleep(Duration::from_millis(2));
                }
            }
        };
        let hid = household.unwrap_or(&hh.id);
        self.bot.on_button(&json!({
            "id": "q",
            "from": {"id": uid},
            "data": format!("now:{hid}"),
            "message": {"chat": {"id": chat_id}, "message_id": message_id},
        }));
    }

    fn press(&self, start: &str, label: &str) {
        let msg = self.said(start, NEW);
        let data = msg
            .buttons
            .as_ref()
            .expect("message has buttons")
            .iter()
            .find(|(l, _)| l == label)
            .map(|(_, d)| d.clone())
            .unwrap_or_else(|| panic!("no button {label:?} on {:?}", msg.buttons));
        self.bot.on_button(&json!({
            "id": "q",
            "from": {"id": NEW},
            "data": data,
            "message": {"chat": {"id": NEW}, "message_id": msg.id},
        }));
    }

    fn pause_worker(&self) -> WorkerPause {
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let s = Arc::clone(&started);
        let r = Arc::clone(&release);
        self.bot.enqueue_custom(NEW, "pause", move || {
            {
                let (lock, cvar) = &*s;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            let (lock, cvar) = &*r;
            let guard = lock.lock().unwrap();
            drop(cvar.wait_while(guard, |go| !*go).unwrap());
        });
        let (lock, cvar) = &*started;
        let guard = lock.lock().unwrap();
        drop(cvar.wait_while(guard, |st| !*st).unwrap());
        WorkerPause { release }
    }
}

struct WorkerPause {
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl WorkerPause {
    fn resume(self) {
        let (lock, cvar) = &*self.release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
}

impl Drop for WorkerPause {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
}

fn message(text: &str, uid: i64) -> Value {
    json!({
        "message_id": 7,
        "chat": {"id": uid, "type": "private"},
        "from": {"id": uid, "first_name": "Asha"},
        "text": text,
    })
}

fn group_message(text: &str, uid: i64, chat_id: i64) -> Value {
    json!({
        "message_id": 7,
        "chat": {"id": chat_id, "type": "group"},
        "from": {"id": uid, "first_name": "Asha"},
        "text": text,
    })
}

fn placed(hh: &Household) -> Vec<Vec<(String, Qty)>> {
    hh.ledger()
        .orders()
        .into_iter()
        .filter(|o| o.status == "placed")
        .map(|o| o.items)
        .collect()
}

// ---------------------------------------------------------------------------
// Ported end-to-end tests from tests/test_bot.py
// ---------------------------------------------------------------------------

#[test]
fn setup_before_access_starts_once_let_in_and_connects() {
    let h = Harness::new();
    h.bot.on_message(&message("/setup", NEW));
    assert_eq!(h.tg.sent().last().unwrap().chat_id, ADMIN);
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": ADMIN},
        "data": format!("allow:{NEW}"),
    }));

    assert_eq!(h.said("Let's connect", NEW).markup, Some(share_phone()));
    assert!(
        !h.tg
            .sent()
            .iter()
            .any(|m| m.text.starts_with("🎉 You're in! Connect"))
    );
    h.bot.on_message(&json!({
        "message_id": 8,
        "chat": {"id": NEW, "type": "private"},
        "from": {"id": NEW, "first_name": "Asha"},
        "contact": {"phone_number": "(+91) 98765 43210"},
    }));
    h.said("📩 Step 2", NEW);
    h.bot.on_message(&json!({
        "message_id": 9,
        "chat": {"id": NEW, "type": "private"},
        "from": {"id": NEW, "first_name": "Asha"},
        "text": "123456",
    }));
    let kb = h
        .said("Your saved addresses", NEW)
        .markup
        .expect("address keyboard");
    let first_choice = kb["keyboard"][0][0]["text"].as_str().unwrap().to_string();
    h.bot.on_message(&message(&first_choice, NEW));

    assert_eq!(h.said("🎉 You're all set", NEW).markup, Some(no_keyboard()));
    let hh = h
        .bot
        .accounts()
        .household_of(NEW)
        .expect("household created");
    assert_eq!(hh.owner, NEW);
    assert_eq!(hh.address_id, addr_home().id);
    assert_eq!(hh.address, addr_home().to_string());
    assert!(hh.state_file().exists());
    // Secret messages (phone & OTP) were deleted from chat.
    assert!(h.tg.deleted().contains(&(NEW, 8)));
    assert!(h.tg.deleted().contains(&(NEW, 9)));
    // Temp login file was cleaned up.
    assert!(!h.cfg.data_dir.join(format!(".login-{NEW}.json")).exists());
}

#[test]
fn let_in_without_setup_offers_the_connect_button() {
    let h = Harness::new();
    h.bot.on_message(&message("hi", NEW));
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": ADMIN},
        "data": format!("allow:{NEW}"),
    }));
    assert_eq!(
        h.said("🎉 You're in! Connect", NEW).markup,
        Some(connect_button())
    );
    h.bot.on_message(&message(CONNECT, NEW));
    assert_eq!(h.said("Let's connect", NEW).markup, Some(share_phone()));
}

#[test]
fn offer_crosses_out_the_original_price() {
    let h = Harness::new();
    let product = Choice::new(
        "Eggs 🥚",
        vec![Product {
            name: "Eggs 🥚".to_string(),
            size: "1 pack".to_string(),
            url: "/pn/eggs/pvid/1".to_string(),
            price: "₹89".to_string(),
            image: String::new(),
            mrp: "₹104".to_string(),
            family: String::new(),
        }],
    );
    h.bot.offer(NEW, &product, &Qty::Packs(1), "1:0:0");

    let last = h.tg.sent().pop().unwrap();
    assert_eq!(last.text, "Eggs 🥚\n1 pack ₹89 ₹104");
    // Egg emoji is 2 UTF-16 code units, so offset is UTF-16 offset of "₹104" (19).
    let expected_offset = last.text[..last.text.find("₹104").unwrap()]
        .encode_utf16()
        .count();
    assert_eq!(
        last.entities,
        Some(vec![json!({
            "type": "strikethrough",
            "offset": expected_offset,
            "length": 4,
        })])
    );
}

#[test]
fn below_the_minimum_waits_in_the_basket() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("bread", NEW));
    assert!(
        h.sent("🧺 Your basket", NEW, "")
            .ends_with("Total ₹60 (orders start at ₹100)\nSend more to add.")
    );
    assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(1))]);
    assert!(!h.bot.has_holds());
}

#[test]
fn reaching_the_minimum_waits_then_places() {
    let h = Harness::with_durations(
        Duration::from_millis(80),
        Duration::from_secs(60),
        Duration::from_secs(PICK_WAIT_SECS),
    );
    let hh = h.connect_shop();
    h.bot.on_message(&message("2 bread", NEW));
    let hold_msg = h.said("⏳ I'll order this", NEW);
    assert_eq!(hold_msg.buttons, Some(order_now(&hh)));
    assert!(hold_msg.text.contains("Total ₹120"));
    let offer = (NEW, hold_msg.id);
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    assert_eq!(placed(&hh), vec![vec![("bread".into(), Qty::Packs(2))]]);
    assert!(h.tg.unbuttoned().contains(&offer));
    assert_eq!(hh.ledger().hold(), None);
    assert_eq!(hh.ledger().offer(), None);
    assert!(!h.bot.has_holds());
}

#[test]
fn order_now_places_at_once_and_only_once() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    let offer = hh.ledger().offer().expect("offer set");
    let pause = h.pause_worker();
    h.tap(&hh, Some(offer), NEW, None);
    h.tap(&hh, Some(offer), NEW, None);
    pause.resume();
    h.said("✅ Ordered", NEW);
    h.said("The basket is empty", NEW);
    h.bot.wait_idle();
    assert_eq!(placed(&hh), vec![vec![("bread".into(), Qty::Packs(2))]]);
    assert!(
        h.tg.answers()[0]
            .as_deref()
            .unwrap_or("")
            .starts_with("Ordering")
    );
}

#[test]
fn order_now_takes_items_sent_just_before() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    let pause = h.pause_worker();
    h.bot.on_message(&message("milk", NEW));
    h.tap(&hh, None, NEW, None);
    pause.resume();
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    assert_eq!(
        placed(&hh),
        vec![vec![
            ("bread".into(), Qty::Packs(2)),
            ("milk".into(), Qty::Packs(1)),
        ]]
    );
}

#[test]
fn timer_and_order_now_together_order_once() {
    let h = Harness::with_durations(
        Duration::from_millis(80),
        Duration::from_secs(60),
        Duration::from_secs(PICK_WAIT_SECS),
    );
    let hh = h.connect_shop();
    h.bot.on_message(&message("2 bread", NEW));
    let hold_msg = h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    let pause = h.pause_worker();
    h.tap(&hh, Some((NEW, hold_msg.id)), NEW, None);
    // Wait until the hold timer has also enqueued its Release job while the worker is paused.
    let deadline = Instant::now() + Duration::from_secs(2);
    while h.bot.unfinished_tasks() < 3 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    pause.resume();
    h.bot.wait_idle();
    assert_eq!(placed(&hh), vec![vec![("bread".into(), Qty::Packs(2))]]);
}

#[test]
fn order_now_refuses_other_accounts_and_old_buttons() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, Some("other"));
    h.tap(&hh, None, 99, None);
    h.tap(&hh, Some((NEW, 1)), NEW, None);
    h.bot.wait_idle();
    assert_eq!(
        h.tg.answers(),
        vec![
            Some("That order is for another shop account.".to_string()),
            Some("You no longer order with that shop account.".to_string()),
            Some("That button is out of date; /basket shows what's waiting.".to_string()),
        ]
    );
    assert!(h.tg.unbuttoned().contains(&(NEW, 1)));
    assert!(placed(&hh).is_empty());
    assert!(h.bot.has_hold(&hh.id));
}

#[test]
fn more_items_restart_the_wait_and_clear_ends_it() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("2 bread", NEW));
    h.sent("⏳ I'll order this", NEW, "Total ₹120");
    h.bot.wait_idle();
    let first_token = h.bot.hold_token(&hh.id).expect("first hold token");
    let offer = hh.ledger().offer().expect("first offer");
    h.bot.on_message(&message("milk", NEW));
    h.sent("⏳ I'll order this", NEW, "Total ₹180");
    h.bot.wait_idle();
    assert_ne!(h.bot.hold_token(&hh.id), Some(first_token));
    assert!(h.tg.unbuttoned().contains(&offer));
    h.bot.on_message(&message("/clear", NEW));
    h.said("Basket emptied", NEW);
    h.bot.wait_idle();
    assert!(hh.ledger().basket().is_empty());
    assert_eq!(hh.ledger().hold(), None);
    assert_eq!(hh.ledger().offer(), None);
    assert!(!h.bot.has_holds());
}

#[test]
fn a_failure_keeps_new_items_and_offers_order_now_shop_error() {
    check_failure_keeps_items(FailKind::Shop(ShopError::new("the shop logged us out")));
}

#[test]
fn a_failure_keeps_new_items_and_offers_order_now_runtime_error() {
    check_failure_keeps_items(FailKind::Panic("timeout".to_string()));
}

fn check_failure_keeps_items(fail: FailKind) {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("2 bread", NEW));
    h.bot.on_message(&message("milk", NEW));
    h.sent("⏳ I'll order this", NEW, "Total ₹180");
    h.bot.wait_idle();
    h.shop.state.lock().unwrap().fail = Some(fail);
    h.tap(&hh, None, NEW, None);
    assert_eq!(h.said("❌", NEW).buttons, Some(order_now(&hh)));
    h.bot.wait_idle();
    assert_eq!(
        hh.ledger().basket(),
        vec![
            ("bread".into(), Qty::Packs(2)),
            ("milk".into(), Qty::Packs(1)),
        ]
    );
    assert!(!h.bot.has_holds());
    h.shop.state.lock().unwrap().fail = None;
    h.tap(&hh, None, NEW, None);
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    assert_eq!(
        placed(&hh),
        vec![vec![
            ("bread".into(), Qty::Packs(2)),
            ("milk".into(), Qty::Packs(1)),
        ]]
    );
}

#[test]
fn over_the_limit_says_how_to_go_on() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            daily_cap: Some(100.0),
            ..Default::default()
        },
    );
    h.bot.on_message(&message("2 bread", NEW));
    let msg = h.said("❌ Not ordered", NEW);
    assert!(msg.text.ends_with(KEPT_LIMIT));
    assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(2))]);
}

#[test]
fn a_start_asks_accounts_without_an_address_to_set_up_again() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    let session = h.cfg.data_dir.join("old.json");
    fs::write(&session, "{}").unwrap();
    h.bot.accounts().allow(ADMIN);
    let old = h.bot.accounts().connect(ADMIN, "Admin", "", "", &session);
    h.bot.resume();
    let reconnects: Vec<String> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.text == RECONNECT)
            .map(|m| m.text)
            .collect();
    assert_eq!(reconnects, vec![RECONNECT.to_string()]);
    h.said("🔌", old.owner);
}

#[test]
fn a_restart_picks_the_wait_up_again_future() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(2))]);
    hh.ledger().set_hold(Some((
        NEW,
        Local::now().naive_local() + ChronoDuration::minutes(1),
    )));
    h.bot.resume();
    h.bot.wait_idle();
    assert!(placed(&hh).is_empty());
    assert!(h.bot.has_hold(&hh.id));
}

#[test]
fn a_restart_picks_the_wait_up_again_due_now() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(2))]);
    hh.ledger()
        .set_hold(Some((NEW, Local::now().naive_local())));
    h.bot.resume();
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    assert!(!placed(&hh).is_empty());
    assert!(!h.bot.has_hold(&hh.id));
}

#[test]
fn a_restart_long_after_offers_instead_of_ordering() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(2))]);
    hh.ledger().set_hold(Some((
        NEW,
        Local::now().naive_local() - ChronoDuration::hours(2),
    )));
    h.bot.resume();
    assert_eq!(h.said("⏸ I was offline", NEW).buttons, Some(order_now(&hh)));
    h.bot.wait_idle();
    assert!(placed(&hh).is_empty());
    assert_eq!(hh.ledger().hold(), None);
    assert!(!h.bot.has_holds());
}

#[test]
fn a_wait_started_by_someone_who_left_goes_to_the_owner() {
    let h = Harness::with_durations(
        Duration::from_millis(150),
        Duration::from_secs(60),
        Duration::from_secs(PICK_WAIT_SECS),
    );
    let hh = h.connect_shop();
    let member = 7;
    let code = h.bot.accounts().invite(&hh.id);
    h.bot.accounts().join(member, "Ravi", &code);
    h.bot.on_message(&message("2 bread", member));
    h.said("⏳ I'll order this", member);
    h.bot.wait_idle();
    h.bot.accounts().leave(member, &hh.id);
    assert_eq!(
        h.said("⏸ The waiting order wasn't placed, since Ravi left", NEW)
            .buttons,
        Some(order_now(&hh))
    );
    assert!(placed(&hh).is_empty());
    h.tap(&hh, None, NEW, None);
    h.said("✅ Ordered", NEW);
}

#[test]
fn an_open_pick_holds_the_basket_back() {
    let h = Harness::with_durations(
        Duration::from_millis(30),
        Duration::from_millis(30),
        Duration::from_secs(PICK_WAIT_SECS),
    );
    let hh = h.connect_shop();
    h.bot.with_picking(|p| {
        p.insert("p".to_string(), Picking::new(NEW, &hh.id));
    });
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    // Let several PICK_HOLD cycles elapse while picking is open.
    thread::sleep(Duration::from_millis(120));
    assert!(placed(&hh).is_empty());
    h.bot.with_picking(|p| p.clear());
    h.said("✅ Ordered", NEW);
}

#[test]
fn busy_clears_after_a_skipped_job() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    let pause = h.pause_worker();
    h.bot.enqueue_clear(NEW, "gone".to_string());
    pause.resume();
    h.bot.wait_idle();
    assert_eq!(h.bot.unfinished_tasks(), 0);
}

#[test]
fn a_pick_while_the_options_are_still_coming_in() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let bot_weak = Arc::downgrade(&h.bot);
    let hh_clone = hh.clone();
    h.tg.set_send_hook(Some(Arc::new(move |_chat, text, buttons| {
        if text.starts_with("Which \"jam\"")
            && let Some(btns) = buttons
            && let Some(bot) = bot_weak.upgrade()
        {
            let pid = btns[0].1.split(':').next().unwrap();
            bot.pick(&hh_clone, &format!("{pid}:0:0"));
        }
    })));
    h.bot.on_message(&message("eggs, jam", NEW));
    h.said("Jam 2", NEW);
    h.bot.wait_idle();
    h.tg.set_send_hook(None);
    assert!(
        !h.tg
            .sent()
            .iter()
            .any(|m| m.text.starts_with("Something went wrong"))
    );
    let pid = h.bot.with_picking(|p| p.keys().next().unwrap().clone());
    h.bot.pick(&hh, &format!("{pid}:1:1"));
    h.sent("⏳ I'll order this", NEW, "Total ₹120");
}

#[test]
fn a_pick_while_the_same_items_cards_are_sending() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let hh_clone = hh.clone();
    let bot_weak = Arc::downgrade(&h.bot);
    h.tg.set_send_hook(Some(Arc::new(move |_, text, buttons| {
        if text.starts_with("Eggs 2")
            && let Some(btns) = buttons
            && let Some(bot) = bot_weak.upgrade()
        {
            let pid = btns[0].1.split(':').next().unwrap();
            bot.pick(&hh_clone, &format!("{pid}:0:0"));
        }
    })));
    h.bot.on_message(&message("eggs", NEW));
    let card2 = h.said("Eggs 2", NEW);
    h.bot.wait_idle();
    h.tg.set_send_hook(None);
    assert!(
        !h.tg
            .sent()
            .iter()
            .any(|m| m.text.starts_with("Something went wrong"))
    );
    let sent = h.tg.sent();
    let header_id = sent
        .iter()
        .find(|m| m.text.starts_with("Which \"eggs\""))
        .unwrap()
        .id;
    let card1_id = sent
        .iter()
        .find(|m| m.text.starts_with("Eggs 1"))
        .unwrap()
        .id;
    let unbuttoned = h.tg.unbuttoned();
    assert!(unbuttoned.contains(&(NEW, header_id)));
    assert!(unbuttoned.contains(&(NEW, card1_id)));
    assert!(unbuttoned.contains(&(NEW, card2.id)));
    assert_eq!(
        h.tg.edited(),
        vec![(NEW, header_id, "\"eggs\": ✔ Eggs 1".to_string())]
    );
}

#[test]
fn a_pick_survives_a_restart() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("jam", NEW));
    h.said("Jam 2", NEW);
    h.bot.wait_idle();
    let pid = h.bot.with_picking(|p| p.keys().next().unwrap().clone());

    let new_bot = h.restarted();
    new_bot.pick(&hh, &format!("{pid}:0:1"));
    h.said("🧺 Your basket", NEW);
    new_bot.wait_idle();
    assert_eq!(hh.ledger().basket(), vec![("jam".into(), Qty::Packs(1))]);
}

#[test]
fn a_stop_lets_the_running_job_finish_and_keeps_the_offset() {
    let h = Harness::new();
    let running = Arc::new((Mutex::new(false), Condvar::new()));
    let go = Arc::new((Mutex::new(false), Condvar::new()));
    let finished = Arc::new(Mutex::new(Vec::<bool>::new()));

    let r_job = Arc::clone(&running);
    let g_job = Arc::clone(&go);
    let f_job = Arc::clone(&finished);

    let r_upd = Arc::clone(&running);
    let g_upd = Arc::clone(&go);
    let bot_weak = Arc::downgrade(&h.bot);

    h.tg.set_updates_fn(move |offset| {
        let bot = bot_weak.upgrade().expect("bot alive during run");
        if offset.is_none() {
            let r = Arc::clone(&r_job);
            let g = Arc::clone(&g_job);
            let f = Arc::clone(&f_job);
            bot.enqueue_custom(NEW, "slow", move || {
                {
                    let (lock, cvar) = &*r;
                    *lock.lock().unwrap() = true;
                    cvar.notify_all();
                }
                let (lock, cvar) = &*g;
                let guard = lock.lock().unwrap();
                drop(cvar.wait_while(guard, |v| !*v).unwrap());
                f.lock().unwrap().push(true);
            });
            return Ok(vec![json!({"update_id": 5})]);
        }
        {
            let (lock, cvar) = &*r_upd;
            let guard = lock.lock().unwrap();
            drop(cvar.wait_while(guard, |v| !*v).unwrap());
        }
        bot.set_stopping();
        let g = Arc::clone(&g_upd);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let (lock, cvar) = &*g;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        });
        Ok(Vec::new())
    });

    h.bot.run_without_signals();
    assert_eq!(*finished.lock().unwrap(), vec![true]);
    assert_eq!(h.restarted().offset(), Some(6));
}

#[test]
fn a_stop_ends_a_setup_waiting_for_an_answer() {
    let h = Harness::new();
    h.bot.accounts().allow(NEW);
    h.bot.on_message(&message("/setup", NEW));
    h.said("Let's connect", NEW);
    h.bot.set_stopping();
    h.bot.drain();
    h.said("❌ I'm restarting for an update", NEW);
}

#[test]
fn a_stop_hands_back_jobs_not_yet_started() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let pause = h.pause_worker();
    h.bot
        .enqueue_handle(NEW, NEW, hh.id.clone(), "2 bread".to_string());
    h.bot.set_stopping();
    pause.resume();
    h.bot.drain();
    h.said("⏸ I restarted for an update", NEW);
    assert!(hh.ledger().basket().is_empty());
}

#[test]
fn a_stale_or_unreadable_saved_state_is_dropped() {
    let h = Harness::new();
    let old = json!({
        "chat_id": NEW,
        "household": "h",
        "ready": [],
        "asks": {},
        "picked": [],
        "started": now_epoch() - 2.0 * 86400.0,
    });
    store::write(
        h.bot.saved_path(),
        &json!({
            "bot": "token",
            "offset": 9,
            "at": now_epoch() - 2.0 * 86400.0,
            "picking": {"old": old, "bad": {"x": 1}},
        }),
    )
    .unwrap();
    let new_bot = h.restarted();
    assert_eq!(new_bot.offset(), None);
    assert!(new_bot.with_picking(|p| p.is_empty()));

    // Also verify fresh top-level `at` still drops stale (>24h) and malformed individual picks.
    store::write(
        h.bot.saved_path(),
        &json!({
            "bot": "token",
            "offset": 12,
            "at": now_epoch(),
            "picking": {"old": old, "bad": {"x": 1}},
        }),
    )
    .unwrap();
    let fresh_bot = h.restarted();
    assert_eq!(fresh_bot.offset(), Some(12));
    assert!(fresh_bot.with_picking(|p| p.is_empty()));
}

#[test]
fn basket_lists_prices_and_total_with_order_now() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.catalog().learn(
        "bread",
        &one(Product {
            name: "Harvest Gold".to_string(),
            size: "400 g".to_string(),
            url: "https://shop.example/bread".to_string(),
            price: "₹45".to_string(),
            image: String::new(),
            mrp: String::new(),
            family: String::new(),
        }),
        None,
    );
    hh.catalog().learn(
        "milk",
        &one(Product::new("Milk", "1 pc", "https://shop.example/milk/2")),
        None,
    );
    hh.ledger().set_basket(&[
        ("bread".into(), Qty::Packs(2)),
        ("milk".into(), Qty::Packs(1)),
    ]);
    h.bot.on_message(&message("/basket", NEW));
    let msg = h.said("🧺 Your basket", NEW);
    assert_eq!(msg.buttons, Some(order_now(&hh)));
    let lines: Vec<&str> = msg.text.lines().collect();
    assert_eq!(
        lines,
        vec![
            "🧺 Your basket",
            "• Bread ×2: Harvest Gold 400 g ×2 · ₹90",
            "• Milk ×1: Milk 1 pc ×1",
            "",
            "Total ₹90 + 1 without a price",
        ]
    );
    assert!(hh.ledger().offer().is_some());
}

#[test]
fn an_empty_basket_has_no_button() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    h.bot.on_message(&message("/basket", NEW));
    let msg = h.said("The basket is empty.", NEW);
    assert_eq!(msg.buttons, None);
    assert_eq!(msg.markup, None);
}

#[test]
fn basket_shows_what_the_minimum_needs() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.catalog().learn(
        "bread",
        &one(Product {
            name: "Harvest Gold".to_string(),
            size: "400 g".to_string(),
            url: "https://shop.example/bread".to_string(),
            price: "₹45".to_string(),
            image: String::new(),
            mrp: String::new(),
            family: String::new(),
        }),
        None,
    );
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(1))]);
    h.bot.on_message(&message("/basket", NEW));
    h.said(
        "🧺 Your basket\n• Bread ×1: Harvest Gold 400 g ×1 · ₹45\n\nTotal ₹45 (orders start at ₹100)",
        NEW,
    );
}

#[test]
fn basket_waits_for_an_order_in_progress() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(1))]);
    let pause = h.pause_worker();
    h.bot.on_message(&message("/basket", NEW));
    h.said("An order is in progress", NEW);
    pause.resume();
    h.bot.wait_idle();
    assert_eq!(hh.ledger().offer(), None);
}

#[test]
fn ledger_edits_from_two_threads_both_land() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.json");
    let mut handles = Vec::new();
    for n in 0..20 {
        let p = path.clone();
        handles.push(thread::spawn(move || {
            Ledger::new(p).set_offer(Some((1, n)));
        }));
    }
    for _ in 0..20 {
        let p = path.clone();
        handles.push(thread::spawn(move || {
            Ledger::new(p).begin(&[("bread".into(), Qty::Packs(1))], 60.0);
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(Ledger::new(path).orders().len(), 20);
}

#[test]
fn a_failure_after_place_order_is_unconfirmed_never_not_ordered_shop_error() {
    check_failure_after_place(FailKind::Shop(ShopError::new("the shop is not answering")));
}

#[test]
fn a_failure_after_place_order_is_unconfirmed_never_not_ordered_runtime_error() {
    check_failure_after_place(FailKind::Panic("boom".to_string()));
}

fn check_failure_after_place(fail: FailKind) {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.shop.state.lock().unwrap().place_fail = Some(fail);
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.said("⚠️ I couldn't confirm the order", NEW);
    h.bot.wait_idle();
    let statuses: Vec<String> = hh.ledger().orders().into_iter().map(|o| o.status).collect();
    assert_eq!(statuses, vec!["unknown".to_string()]);
    assert!(
        !h.tg
            .sent()
            .iter()
            .any(|m| m.text.contains("Couldn't order") || m.text.contains("othing was ordered"))
    );
}

#[test]
fn the_shop_is_opened_once_per_order_not_per_message() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("bread", NEW));
    h.bot.on_message(&message("milk", NEW));
    h.sent("⏳ I'll order this", NEW, "Total ₹120");
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().opened, 0);
    h.tap(&hh, None, NEW, None);
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().opened, 1);
}

#[test]
fn the_shops_lower_total_waits_and_corrects_the_prices() {
    let h = Harness::with_durations(
        Duration::from_millis(40),
        Duration::from_secs(60),
        Duration::from_secs(PICK_WAIT_SECS),
    );
    let hh = h.connect_shop();
    h.shop.state.lock().unwrap().unit = 45;
    h.bot.on_message(&message("bread, milk", NEW));
    h.sent("⏳ I'll order this", NEW, "Total ₹120");
    h.said("🧺 The shop's total is ₹90, below the ₹100 minimum", NEW);
    h.bot.wait_idle();
    assert_eq!(
        hh.ledger().basket(),
        vec![
            ("bread".into(), Qty::Packs(1)),
            ("milk".into(), Qty::Packs(1)),
        ]
    );
    h.bot.on_message(&message("/basket", NEW));
    h.sent("🧺 Your basket", NEW, "Total ₹90 (orders start at ₹100)");
}

#[test]
fn an_item_unavailable_at_order_time_stays_in_the_basket() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.shop.state.lock().unwrap().gone.insert("Milk".to_string());
    h.bot.on_message(&message("2 bread, milk", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.sent(
        "✅ Ordered",
        NEW,
        "Couldn't add milk (out of stock); it stays in the /basket",
    );
    h.bot.wait_idle();
    assert_eq!(placed(&hh), vec![vec![("bread".into(), Qty::Packs(2))]]);
    assert_eq!(hh.ledger().basket(), vec![("milk".into(), Qty::Packs(1))]);
}

#[test]
fn a_skipped_item_says_why() {
    let h = Harness::new();
    let hh = h.connect_shop();
    {
        let mut st = h.shop.state.lock().unwrap();
        st.gone.insert("Milk".to_string());
        st.why = "the shop no longer sells this".to_string();
    }
    h.bot.on_message(&message("2 bread, milk", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.sent(
        "✅ Ordered",
        NEW,
        "Couldn't add milk (the shop no longer sells this)",
    );
}

#[test]
fn the_shops_limit_per_order_is_ordered_and_told() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.shop
        .state
        .lock()
        .unwrap()
        .limits
        .insert("Bread (1 pc)".to_string(), 2);
    h.bot.on_message(&message("3 bread, milk", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.sent(
        "✅ Ordered",
        NEW,
        "Bread ×3: Bread 1 pc ×2 · ₹120  (2 packs of 3 packs: all the shop allows)",
    );
    h.bot.wait_idle();
    assert_eq!(
        placed(&hh),
        vec![vec![
            ("bread".into(), Qty::Packs(3)),
            ("milk".into(), Qty::Packs(1)),
        ]]
    );
}

#[test]
fn with_ordering_off_nothing_is_ordered_until_order_now() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            place_orders: Some(false),
            ..Default::default()
        },
    );
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread", NEW));
    assert_eq!(h.said("🧺 Your basket", NEW).buttons, Some(order_now(&hh)));
    h.sent("🧺 Your basket", NEW, "Ordering is off");
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().opened, 0);
    assert!(!h.bot.has_holds());
    assert!(placed(&hh).is_empty());
    h.tap(&hh, None, NEW, None);
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    assert_eq!(placed(&hh), vec![vec![("bread".into(), Qty::Packs(2))]]);
}

#[test]
fn one_accounts_failed_check_does_not_skip_the_others() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let session = h.cfg.data_dir.join("other.json");
    fs::write(&session, "{}").unwrap();
    h.bot.accounts().allow(ADMIN);
    let addr = addr_home();
    let other = h
        .bot
        .accounts()
        .connect(ADMIN, "Admin", &addr.id, &addr.to_string(), &session);

    let checked = Arc::new(Mutex::new(Vec::<String>::new()));
    let checked_hook = Arc::clone(&checked);
    let hh_state = hh.state_file();
    let hh_id = hh.id.clone();
    let other_id = other.id.clone();
    h.shop.state.lock().unwrap().deliver_hook = Some(Arc::new(move |login_file, _addr_id| {
        if login_file == hh_state {
            checked_hook.lock().unwrap().push(hh_id.clone());
            panic!("KeyError: id");
        } else {
            checked_hook.lock().unwrap().push(other_id.clone());
            Err(ShopError::new("the shop login has expired"))
        }
    }));

    h.bot.health();
    let mut got = checked.lock().unwrap().clone();
    got.sort();
    let mut expected = vec![hh.id.clone(), other.id.clone()];
    expected.sort();
    assert_eq!(got, expected);
    h.said("⚠️ Daily check of your shop account failed", ADMIN);
}

#[test]
fn order_now_places_below_the_minimum() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(1))]);
    h.bot.on_message(&message("/basket", NEW));
    h.tap(&hh, None, NEW, None);
    h.said("✅ Ordered, ₹60", NEW);
    h.bot.wait_idle();
    assert_eq!(placed(&hh), vec![vec![("bread".into(), Qty::Packs(1))]]);
}

#[test]
fn said_now_orders_at_once() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(1))],
        now: true,
        ..Default::default()
    });
    h.bot.on_message(&message("bread abhi", NEW));
    h.said("✅ Ordered, ₹60", NEW);
    h.bot.wait_idle();
    assert_eq!(placed(&hh), vec![vec![("bread".into(), Qty::Packs(1))]]);
}

#[test]
fn said_now_orders_once_the_new_item_is_picked() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("jam".into(), Qty::Packs(1))],
        now: true,
        ..Default::default()
    });
    h.bot.on_message(&message("jam now", NEW));
    h.said("Which \"jam\"", NEW);
    h.bot.wait_idle();
    let pid = h.bot.with_picking(|p| p.keys().next().unwrap().clone());
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": format!("{pid}:0:0"),
    }));
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    assert_eq!(placed(&hh), vec![vec![("jam".into(), Qty::Packs(1))]]);
}

#[test]
fn changes_set_or_remove_basket_items() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[
        ("bread".into(), Qty::Packs(2)),
        ("milk".into(), Qty::Packs(1)),
    ]);
    h.read.set_request(Request {
        change: vec![
            ("bread".into(), Qty::Packs(0)),
            ("milk".into(), Qty::Packs(3)),
            ("eggs".into(), Qty::Packs(1)),
        ],
        ..Default::default()
    });
    h.bot.on_message(&message("no bread, 3 milk, 1 eggs", NEW));
    h.said("\"eggs\" isn't in the basket.", NEW);
    h.sent("🧺 Your basket", NEW, "Milk ×3: Milk 1 pc ×3");
    h.bot.wait_idle();
    assert_eq!(hh.ledger().basket(), vec![("milk".into(), Qty::Packs(3))]);
}

#[test]
fn removing_the_last_item_ends_the_wait() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.read.set_request(Request {
        change: vec![("bread".into(), Qty::Packs(0))],
        ..Default::default()
    });
    h.bot.on_message(&message("no bread", NEW));
    h.said("The basket is empty.", NEW);
    h.bot.wait_idle();
    assert_eq!(hh.ledger().hold(), None);
    assert!(!h.bot.has_holds());
}

#[test]
fn a_named_saved_address_takes_this_basket_only() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        address: "work".to_string(),
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread to work", NEW));
    h.sent("⏳ I'll order this", NEW, "Delivering to Work");
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.said("✅ Ordered to Work", NEW);
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().placed_to, vec!["addr-work"]);
    assert_eq!(hh.ledger().address(), None);
}

#[test]
fn an_unknown_or_unclear_address_changes_nothing() {
    for address in ["office", "mummy's home", "home or work"] {
        let h = Harness::new();
        let hh = h.connect_shop();
        h.read.set_request(Request {
            add: vec![("bread".into(), Qty::Packs(2))],
            address: address.to_string(),
            ..Default::default()
        });
        h.bot
            .on_message(&message(&format!("2 bread to {address}"), NEW));
        h.said("Which saved address: Home, Work?", NEW);
        h.bot.wait_idle();
        assert!(hh.ledger().basket().is_empty());
        assert_eq!(hh.ledger().address(), None);
    }
}

#[test]
fn an_address_with_nothing_to_send_is_not_kept() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        address: "work".to_string(),
        ..Default::default()
    });
    h.bot.on_message(&message("work pe bhejo", NEW));
    h.said("The basket is empty; send the items with the address.", NEW);
    h.bot.wait_idle();
    assert_eq!(hh.ledger().address(), None);
}

#[test]
fn the_address_goes_when_the_basket_empties() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(1))]);
    hh.ledger().set_address(Some(("addr-work", "Work")));
    h.read.set_request(Request {
        change: vec![("bread".into(), Qty::Packs(0))],
        ..Default::default()
    });
    h.bot.on_message(&message("no bread", NEW));
    h.said("The basket is empty.", NEW);
    h.bot.wait_idle();
    assert_eq!(hh.ledger().address(), None);
}

#[test]
fn with_ordering_off_the_address_waits_with_the_basket() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            place_orders: Some(false),
            ..Default::default()
        },
    );
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        address: "work".to_string(),
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread to work", NEW));
    h.sent("🧺 Your basket", NEW, "Delivering to Work");
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.said("✅ Ordered to Work", NEW);
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().placed_to, vec!["addr-work"]);
}

#[test]
fn an_address_goes_if_none_of_its_items_were_added() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("jam".into(), Qty::Packs(1))],
        address: "work".to_string(),
        ..Default::default()
    });
    h.bot.on_message(&message("jam to work", NEW));
    h.said("Which \"jam\"", NEW);
    h.bot.wait_idle();
    let pid = h.bot.with_picking(|p| p.keys().next().unwrap().clone());
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": format!("{pid}:0:x"),
    }));
    h.said("Nothing left to order.", NEW);
    h.bot.wait_idle();
    assert_eq!(hh.ledger().address(), None);
}

#[test]
fn an_address_with_clear_is_not_kept() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(1))]);
    h.read.set_request(Request {
        clear_basket: true,
        address: "work".to_string(),
        ..Default::default()
    });
    h.bot
        .on_message(&message("sab cancel, work pe bhejna", NEW));
    h.said("Basket emptied.", NEW);
    h.bot.wait_idle();
    assert_eq!(hh.ledger().address(), None);
}

#[test]
fn a_picked_item_goes_to_its_address() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("jam".into(), Qty::Packs(1))],
        address: "work".to_string(),
        now: true,
        ..Default::default()
    });
    h.bot.on_message(&message("jam to work abhi", NEW));
    h.said("Which \"jam\"", NEW);
    h.bot.wait_idle();
    let pid = h.bot.with_picking(|p| p.keys().next().unwrap().clone());
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": format!("{pid}:0:0"),
    }));
    h.said("✅ Ordered to Work", NEW);
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().placed_to, vec!["addr-work"]);
}

#[test]
fn an_address_waits_for_its_items() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("jam".into(), Qty::Packs(1))],
        address: "work".to_string(),
        ..Default::default()
    });
    h.bot.on_message(&message("jam to work", NEW));
    h.said("Which \"jam\"", NEW);
    h.bot.wait_idle();
    h.read.set_request(Request {
        add: vec![("milk".into(), Qty::Packs(2))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 milk", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    assert_eq!(hh.ledger().address(), None);
}

#[test]
fn clear_drops_the_address() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_address(Some(("addr-work", "Work")));
    h.read.set_request(Request {
        clear_basket: true,
        ..Default::default()
    });
    h.bot.on_message(&message("cancel everything", NEW));
    h.said("Basket emptied.", NEW);
    h.bot.wait_idle();
    assert_eq!(hh.ledger().address(), None);
}

#[test]
fn show_basket_natural_language() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(1))]);
    h.read.set_request(Request {
        show_basket: true,
        ..Default::default()
    });
    h.bot.on_message(&message("basket mein kya hai", NEW));
    h.said("🧺 Your basket", NEW);
}

#[test]
fn settings_by_message_are_the_owners() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        settings: vec![("limit".into(), "2000".into())],
        ..Default::default()
    });
    h.bot.on_message(&message("limit 2000", NEW));
    h.sent("Delivery:", NEW, "Daily limit: ₹2000");
    h.bot.wait_idle();

    h.bot.accounts().allow(ADMIN);
    let code = h.bot.accounts().invite(&hh.id);
    h.bot.accounts().join(ADMIN, "Admin", &code);
    h.read.set_request(Request {
        settings: vec![("limit".into(), "5000".into())],
        ..Default::default()
    });
    h.bot.on_message(&message("limit 5000", ADMIN));
    h.said("Only Asha", ADMIN);
    h.bot.wait_idle();
    assert_eq!(h.bot.accounts().get(&hh.id).unwrap().daily_cap, 2000.0);
}

#[test]
fn chatter_in_a_group_gets_no_reply() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    h.read.set_request(Request::default());
    h.bot.on_message(&group_message("good morning", NEW, -5));
    h.bot.wait_idle();
    assert!(!h.tg.sent().iter().any(|m| m.chat_id == -5));
}

#[test]
fn settings_apply_to_the_rest_of_the_message() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    h.read.set_request(Request {
        settings: vec![("ordering".into(), "off".into())],
        add: vec![("bread".into(), Qty::Packs(2))],
        ..Default::default()
    });
    h.bot.on_message(&message("ordering off, 2 bread", NEW));
    h.sent("🧺 Your basket", NEW, "Ordering is off");
}

#[test]
fn an_amount_is_made_up_from_the_sizes_on_sale() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_list = amul();
    {
        let mut st = h.shop.state.lock().unwrap();
        let a = amul_list.clone();
        st.search_fn = Some(Box::new(move |_, _| {
            vec![
                a[1].clone(),
                Product::new("Amul Taaza", "1 l", "https://shop.example/taaza"),
                a[0].clone(),
            ]
        }));
        st.limits.insert(amul_list[1].label(), 1);
    }
    h.read.set_request(Request {
        add: vec![("cow milk".into(), Qty::Amount("2 l".into()))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 litre cow milk", NEW));
    let card = h.said("Amul Cow Milk\n500 ml ₹36 · 1 l ₹70", NEW);
    h.bot.wait_idle();
    let pid = h.bot.with_picking(|p| p.keys().next().unwrap().clone());
    assert_eq!(
        card.buttons,
        Some(vec![("✅ Pick".into(), format!("{pid}:0:0"))])
    );
    h.bot.pick(&hh, &format!("{pid}:0:0"));
    h.sent(
        "⏳ I'll order this",
        NEW,
        "• Cow milk 2 l: Amul Cow Milk 1 l ×2 · ₹140",
    );
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.sent(
        "✅ Ordered",
        NEW,
        "Cow milk 2 l: Amul Cow Milk 1 l ×1 + 500 ml ×2",
    );
    h.bot.wait_idle();
    let cart = h.shop.state.lock().unwrap().cart.clone();
    assert_eq!(cart.get(&amul_list[0]).copied(), Some(2));
    assert_eq!(cart.get(&amul_list[1]).copied(), Some(1));
    assert_eq!(cart.len(), 2);
    assert_eq!(
        hh.catalog().choices("cow milk")[0].sizes[0].variant(),
        amul_list[1].variant()
    );
    assert_eq!(
        placed(&hh),
        vec![vec![("cow milk".into(), Qty::Amount("2 l".into()))]]
    );
}

#[test]
fn sizes_new_to_the_household_are_used_without_asking() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_list = amul();
    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", vec![amul_list[1].clone()]),
        None,
    );
    hh.catalog().learn("cow milk", &one(dairy()), None);
    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", vec![amul_list[1].clone()]),
        None,
    );
    {
        let mut st = h.shop.state.lock().unwrap();
        let a = amul_list.clone();
        st.search_fn = Some(Box::new(move |_, _| {
            vec![a[0].clone(), a[1].clone(), dairy()]
        }));
        st.limits.insert(amul_list[1].label(), 1);
    }
    h.read.set_request(Request {
        add: vec![("cow milk".into(), Qty::Amount("2 l".into()))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 litre cow milk", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.sent(
        "✅ Ordered",
        NEW,
        "Cow milk 2 l: Amul Cow Milk 1 l ×1 + 500 ml ×2",
    );
}

#[test]
fn a_count_picks_its_usual_pack_on_the_card() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.shop.state.lock().unwrap().search_fn = Some(Box::new(|_, _| amul()));
    h.read.set_request(Request {
        add: vec![("cow milk".into(), Qty::Packs(2))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 cow milk", NEW));
    let buttons = h.said("Amul Cow Milk", NEW).buttons.unwrap();
    h.bot.wait_idle();
    let pid = h.bot.with_picking(|p| p.keys().next().unwrap().clone());
    assert_eq!(
        buttons,
        vec![
            ("✅ 500 ml".into(), format!("{pid}:0:0.0")),
            ("✅ 1 l".into(), format!("{pid}:0:0.1")),
        ]
    );
    h.bot.pick(&hh, &format!("{pid}:0:0.1"));
    h.sent(
        "⏳ I'll order this",
        NEW,
        "• Cow milk ×2: Amul Cow Milk 1 l ×2 · ₹140",
    );
}

#[test]
fn another_product_is_added_only_when_they_say_so_yes() {
    check_another_product("Yes");
}

#[test]
fn another_product_is_added_only_when_they_say_so_no() {
    check_another_product("No");
}

fn check_another_product(answer: &str) {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_list = amul();
    hh.catalog().learn("cow milk", &one(dairy()), None);
    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", vec![amul_list[1].clone()]),
        None,
    );
    {
        let mut st = h.shop.state.lock().unwrap();
        st.search_fn = Some(Box::new(|_, _| Vec::new()));
        st.limits.insert(amul_list[1].label(), 1);
    }
    h.read.set_request(Request {
        add: vec![("cow milk".into(), Qty::Amount("2 l".into()))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 litre cow milk", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.press(
        "❓ Amul Cow Milk has only 1 l today. Add Mother Dairy Cow Milk 1 l ×1?",
        answer,
    );
    if answer == "Yes" {
        h.sent(
            "✅ Ordered",
            NEW,
            "Cow milk 2 l: Amul Cow Milk 1 l ×1 + Mother Dairy Cow Milk 1 l ×1",
        );
    } else {
        h.sent(
            "✅ Ordered",
            NEW,
            "Cow milk 2 l: Amul Cow Milk 1 l ×1 · ₹60  (1 l of 2 l: all the shop allows)",
        );
    }
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().orders, 1);
}

#[test]
fn far_more_than_usual_is_asked_first() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_list = amul();
    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", vec![amul_list[1].clone()]),
        None,
    );
    let oid = hh
        .ledger()
        .begin(&[("cow milk".into(), Qty::Amount("2 l".into()))], 140.0);
    hh.ledger().finish(&oid, "placed");

    h.read.set_request(Request {
        add: vec![
            ("cow milk".into(), Qty::Amount("20 l".into())),
            ("bread".into(), Qty::Packs(1)),
        ],
        ..Default::default()
    });
    h.bot.on_message(&message("20 litre cow milk, bread", NEW));
    h.press("❓ cow milk 20 l? You usually get 2 l.", "2 l");
    h.press("❓ cow milk 20 l? You usually get 2 l.", "Yes, 20 l"); // answered already
    h.sent(
        "⏳ I'll order this",
        NEW,
        "• Bread ×1: Bread 1 pc ×1 · ₹60\n• Cow milk 2 l: Amul Cow Milk 1 l ×2",
    );
    h.bot.wait_idle();
    assert_eq!(
        hh.ledger().basket(),
        vec![
            ("bread".into(), Qty::Packs(1)),
            ("cow milk".into(), Qty::Amount("2 l".into())),
        ]
    );
}

#[test]
fn the_question_keeps_the_address_and_now_for_one_order() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_list = amul();
    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", vec![amul_list[1].clone()]),
        None,
    );
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            min_order: Some(0.0),
            ..Default::default()
        },
    );
    h.read.set_request(Request {
        add: vec![
            ("cow milk".into(), Qty::Amount("20 l".into())),
            ("bread".into(), Qty::Packs(1)),
        ],
        now: true,
        address: "work".to_string(),
        ..Default::default()
    });
    h.bot
        .on_message(&message("20 litre cow milk, bread to work abhi", NEW));
    h.press("❓ cow milk 20 l? That's a lot for a first order.", "1 l");
    h.said("✅ Ordered to Work", NEW);
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().placed_to, vec!["addr-work"]);
}

#[test]
fn a_new_item_or_a_change_far_over_one_pack_is_asked() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("jam".into(), Qty::Packs(20))],
        ..Default::default()
    });
    h.bot.on_message(&message("20 jam", NEW));
    h.said("Jam 1", NEW);
    h.bot.wait_idle();
    let pid = h.bot.with_picking(|p| p.keys().next().unwrap().clone());
    h.bot.pick(&hh, &format!("{pid}:0:0"));
    h.press("❓ jam ×20? That's a lot for a first order.", "Skip");
    h.said("Nothing left to order.", NEW);
    h.bot.wait_idle();

    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(1))]);
    h.read.set_request(Request {
        change: vec![("bread".into(), Qty::Packs(30))],
        ..Default::default()
    });
    h.bot.on_message(&message("make it 30 bread", NEW));
    h.press("❓ bread ×30? That's a lot for a first order.", "Yes, ×30");
    h.sent("🧺 Your basket", NEW, "Bread ×30");
    h.bot.wait_idle();
    assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(30))]);
}

#[test]
fn with_ordering_off_an_answer_still_orders() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            place_orders: Some(false),
            ..Default::default()
        },
    );
    let amul_list = amul();
    hh.catalog().learn("cow milk", &one(dairy()), None);
    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", vec![amul_list[1].clone()]),
        None,
    );
    {
        let mut st = h.shop.state.lock().unwrap();
        st.search_fn = Some(Box::new(|_, _| Vec::new()));
        st.limits.insert(amul_list[1].label(), 1);
    }
    h.read.set_request(Request {
        add: vec![("cow milk".into(), Qty::Amount("2 l".into()))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 litre cow milk", NEW));
    h.said("🧺 Your basket", NEW);
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.press("❓ Amul Cow Milk has only 1 l today.", "Yes");
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    let cart_variants: HashMap<String, i64> = h
        .shop
        .state
        .lock()
        .unwrap()
        .cart
        .iter()
        .map(|(p, &n)| (p.variant().to_string(), n))
        .collect();
    assert_eq!(
        cart_variants,
        HashMap::from([
            (amul_list[1].variant().to_string(), 1),
            (dairy().variant().to_string(), 1),
        ])
    );
    assert!(hh.ledger().basket().is_empty());
    assert!(hh.ledger().others().is_empty());
}

#[test]
fn a_pick_saved_before_28_oct_in_two_sizes_is_one_product() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_list = amul();
    let reversed: Vec<Value> = amul_list
        .iter()
        .rev()
        .map(|p| serde_json::to_value(p).unwrap())
        .collect();
    store::write(
        &hh.dir.join("catalog.json"),
        &json!({"cow milk": {"aliases": [], "options": reversed}}),
    )
    .unwrap();
    {
        let mut st = h.shop.state.lock().unwrap();
        st.search_fn = Some(Box::new(|_, _| Vec::new()));
        st.limits.insert(amul_list[1].label(), 1);
        st.limits.insert(amul_list[0].label(), 1);
    }
    h.read.set_request(Request {
        add: vec![("cow milk".into(), Qty::Amount("2 l".into()))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 litre cow milk", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.sent("✅ Ordered", NEW, "(1.5 l of 2 l: all the shop allows)");
}

#[test]
fn two_items_on_one_product_add_up_in_the_cart() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_list = amul();
    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", amul_list.clone()),
        None,
    );
    let mut amul_cheap = amul_list[0].clone();
    amul_cheap.price = "₹35".to_string();
    hh.catalog().learn(
        "dahi milk",
        &Choice::new("Amul Cow Milk", vec![amul_cheap]),
        None,
    );
    h.shop.state.lock().unwrap().search_fn = Some(Box::new(|_, _| Vec::new()));
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            min_order: Some(50.0),
            ..Default::default()
        },
    );
    h.read.set_request(Request {
        add: vec![
            ("cow milk".into(), Qty::Amount("500 ml".into())),
            ("dahi milk".into(), Qty::Packs(1)),
        ],
        ..Default::default()
    });
    h.bot
        .on_message(&message("500 ml cow milk, dahi milk", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.tap(&hh, None, NEW, None);
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    let cart_variants: HashMap<String, i64> = h
        .shop
        .state
        .lock()
        .unwrap()
        .cart
        .iter()
        .map(|(p, &n)| (p.variant().to_string(), n))
        .collect();
    assert_eq!(
        cart_variants,
        HashMap::from([(amul_list[0].variant().to_string(), 2)])
    );
}

#[test]
fn a_change_and_new_items_in_one_message_are_answered_together() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[
        ("bread".into(), Qty::Packs(1)),
        ("milk".into(), Qty::Packs(1)),
    ]);
    h.read.set_request(Request {
        change: vec![("bread".into(), Qty::Packs(30))],
        add: vec![("jam".into(), Qty::Packs(1))],
        ..Default::default()
    });
    h.bot.on_message(&message("make it 30 bread, and jam", NEW));
    h.said("Jam 1", NEW);
    h.bot.wait_idle();
    h.press("❓ bread ×30? That's a lot for a first order.", "×1");
    let pid = h.bot.with_picking(|p| p.keys().next().unwrap().clone());
    h.bot.pick(&hh, &format!("{pid}:0:0"));
    h.sent("⏳ I'll order this", NEW, "• Bread ×1");
    h.bot.wait_idle();
    assert_eq!(
        hh.ledger().basket(),
        vec![
            ("bread".into(), Qty::Packs(1)),
            ("milk".into(), Qty::Packs(1)),
            ("jam".into(), Qty::Packs(1)),
        ]
    );
}

#[test]
fn a_newer_list_joins_the_open_one_and_keeps_its_address() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_list = amul();
    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", vec![amul_list[1].clone()]),
        None,
    );
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            min_order: Some(0.0),
            ..Default::default()
        },
    );
    h.read.set_request(Request {
        add: vec![("cow milk".into(), Qty::Amount("20 l".into()))],
        address: "work".to_string(),
        now: true,
        ..Default::default()
    });
    h.bot
        .on_message(&message("20 litre cow milk to work abhi", NEW));
    h.said("❓ cow milk 20 l?", NEW);
    h.bot.wait_idle();

    h.read.set_request(Request {
        add: vec![
            ("jam".into(), Qty::Packs(1)),
            ("bread".into(), Qty::Packs(1)),
        ],
        ..Default::default()
    });
    h.bot.on_message(&message("jam", NEW));
    h.said("Jam 1", NEW);
    h.bot.wait_idle();

    let (pid, ask_n) = h.bot.with_picking(|p| {
        assert_eq!(p.len(), 1);
        let (pid, picking) = p.iter().next().unwrap();
        let n = *picking.asks.keys().next().unwrap();
        (pid.clone(), n)
    });
    h.bot.pick(&hh, &format!("{pid}:{ask_n}:0"));
    h.press("❓ cow milk 20 l?", "1 l");
    h.said("✅ Ordered to Work", NEW);
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().orders, 1);
    assert_eq!(h.shop.state.lock().unwrap().placed_to, vec!["addr-work"]);
    assert_eq!(hh.ledger().address(), None);
    assert_eq!(
        placed(&hh),
        vec![vec![
            ("bread".into(), Qty::Packs(1)),
            ("jam".into(), Qty::Packs(1)),
            ("cow milk".into(), Qty::Amount("1 l".into())),
        ]]
    );
}

#[test]
fn a_far_over_change_with_now_waits_for_the_answer() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[
        ("bread".into(), Qty::Packs(1)),
        ("milk".into(), Qty::Packs(1)),
    ]);
    h.read.set_request(Request {
        change: vec![("bread".into(), Qty::Packs(30))],
        now: true,
        ..Default::default()
    });
    h.bot.on_message(&message("make it 30 bread abhi", NEW));
    h.press("❓ bread ×30?", "×1");
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    assert_eq!(
        placed(&hh),
        vec![vec![
            ("bread".into(), Qty::Packs(1)),
            ("milk".into(), Qty::Packs(1)),
        ]]
    );
}

#[test]
fn ordering_on_again_keeps_the_basket() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(1))]);
    h.bot.on_message(&message("/ordering on", NEW));
    h.said("Delivery:", NEW);
    assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(1))]);
}

#[test]
fn an_old_question_cannot_answer_a_new_one() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_list = amul();
    hh.catalog().learn("cow milk", &one(dairy()), None);
    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", vec![amul_list[1].clone()]),
        None,
    );
    {
        let mut st = h.shop.state.lock().unwrap();
        st.search_fn = Some(Box::new(|_, _| Vec::new()));
        st.limits.insert(amul_list[1].label(), 1);
    }
    h.read.set_request(Request {
        add: vec![("cow milk".into(), Qty::Amount("2 l".into()))],
        now: true,
        ..Default::default()
    });
    for _ in 0..2 {
        h.bot.on_message(&message("2 litre cow milk abhi", NEW));
        h.bot.wait_idle();
    }
    let question_ids: Vec<i64> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.text.starts_with('❓'))
            .map(|m| m.id)
            .collect();
    assert_eq!(question_ids.len(), 2);
    let (first, second) = (question_ids[0], question_ids[1]);
    assert!(h.tg.unbuttoned().contains(&(NEW, first)));

    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": format!("more:{}:y", hh.id),
        "message": {"chat": {"id": NEW}, "message_id": first},
    }));
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().orders, 0);

    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": format!("more:{}:y", hh.id),
        "message": {"chat": {"id": NEW}, "message_id": second},
    }));
    h.said("✅ Ordered", NEW);
}

#[test]
fn a_pick_left_open_too_long_holds_nothing_back() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("jam".into(), Qty::Packs(1))],
        ..Default::default()
    });
    h.bot.on_message(&message("jam", NEW));
    h.said("Jam 1", NEW);
    h.bot.wait_idle();
    let old = h.bot.with_picking(|p| {
        assert_eq!(p.len(), 1);
        let (k, v) = p.iter_mut().next().unwrap();
        v.started -= PICK_WAIT_SECS as f64;
        k.clone()
    });
    h.read.set_request(Request {
        add: vec![("tea".into(), Qty::Packs(1))],
        ..Default::default()
    });
    h.bot.on_message(&message("tea", NEW));
    h.said("Tea 1", NEW);
    h.bot.wait_idle();
    let pid = h.bot.with_picking(|p| {
        assert_eq!(p.len(), 1);
        p.keys().next().unwrap().clone()
    });
    assert_ne!(pid, old);
    h.bot.pick(&hh, &format!("{pid}:0:0"));
    h.sent("🧺 Your basket", NEW, "• Tea ×1");
}

#[test]
fn a_stale_tap_never_answers_a_later_item() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("jam".into(), Qty::Packs(1)), ("egg".into(), Qty::Packs(1))],
        ..Default::default()
    });
    h.bot.on_message(&message("jam, egg", NEW));
    h.said("Egg 1", NEW);
    h.bot.wait_idle();
    let pid = h.bot.with_picking(|p| p.keys().next().unwrap().clone());
    h.bot.pick(&hh, &format!("{pid}:1:0"));
    h.read.set_request(Request {
        add: vec![("tea".into(), Qty::Packs(1))],
        ..Default::default()
    });
    h.bot.on_message(&message("tea", NEW));
    h.said("Tea 1", NEW);
    h.bot.wait_idle();
    h.bot.pick(&hh, &format!("{pid}:1:1")); // stale egg card tap
    let remaining: Vec<String> = h
        .bot
        .with_picking(|p| p[&pid].asks.values().map(|a| a.spoken.clone()).collect());
    assert_eq!(remaining, vec!["jam".to_string(), "tea".to_string()]);
}

#[test]
fn an_invite_to_another_account_asks_before_moving_owner() {
    check_invite_switch(true);
}

#[test]
fn an_invite_to_another_account_asks_before_moving_member() {
    check_invite_switch(false);
}

fn check_invite_switch(owner: bool) {
    let h = Harness::new();
    let hh = h.connect_shop();
    let session = h.cfg.data_dir.join("other.json");
    fs::write(&session, "{}").unwrap();
    let addr = addr_home();
    let other = h
        .bot
        .accounts()
        .connect(ADMIN, "Meera", &addr.id, &addr.to_string(), &session);
    let hh_code = h.bot.accounts().invite(&hh.id);
    h.bot.accounts().join(7, "Ravi", &hh_code);
    let uid = if owner { NEW } else { 7 };
    let code = h.bot.accounts().invite(&other.id);
    h.bot.on_message(&message(&format!("/start {code}"), uid));
    let text = h.sent("This link moves you", uid, "");
    assert_eq!(text.contains("logs it out"), owner);
    assert_eq!(h.bot.accounts().household_of(uid).unwrap().id, hh.id);
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": uid, "first_name": "Asha"},
        "data": format!("join:{code}"),
        "message": {"chat": {"id": uid}, "message_id": 3},
    }));
    h.sent("🎉 Welcome! You now order with Meera's", uid, "");
    assert_eq!(h.bot.accounts().household_of(uid).unwrap().id, other.id);
}

#[test]
fn an_invite_to_your_own_account_or_a_dead_one_needs_no_confirming() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let code = h.bot.accounts().invite(&hh.id);
    h.bot.accounts().join(7, "Ravi", &code);
    let code2 = h.bot.accounts().invite(&hh.id);
    h.bot.on_message(&message(&format!("/start {code2}"), 7));
    h.sent("🎉 Welcome!", 7, "");
    h.bot.on_message(&message("/start NOSUCH", 7));
    h.sent("That invite link has expired", 7, "");
}

#[test]
fn another_bots_offset_and_picks_are_not_used() {
    let h = Harness::new();
    h.bot.set_offset(Some(5));
    h.bot.with_picking(|p| {
        p.insert("p1".to_string(), Picking::new(NEW, "h1"));
    });
    h.bot.save();
    let r1 = h.restarted();
    assert_eq!(r1.offset(), Some(5));
    assert_eq!(
        r1.with_picking(|p| p.keys().cloned().collect::<Vec<_>>()),
        vec!["p1".to_string()]
    );

    let mut data = store::read_map(h.bot.saved_path());
    data.insert("bot".to_string(), json!("123"));
    store::write(h.bot.saved_path(), &Value::Object(data)).unwrap();
    let r2 = h.restarted();
    assert_eq!(r2.offset(), None);
    assert!(r2.with_picking(|p| p.is_empty()));
}

#[test]
fn an_interrupted_order_is_reported_until_the_owner_is_told() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().begin(&[("bread".into(), Qty::Packs(1))], 60.0);
    h.tg.set_fail_send(true);
    h.bot.resume();
    assert_eq!(hh.ledger().interrupted().len(), 1);
    h.tg.set_fail_send(false);
    h.bot.resume();
    assert!(hh.ledger().interrupted().is_empty());
}

#[test]
fn a_pick_settled_during_a_stop_reaches_the_basket() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.set_stopping();
    let mut picking = Picking::new(NEW, &hh.id);
    picking.picked.push(("bread".into(), Qty::Packs(2)));
    h.bot.enqueue_settled(NEW, hh.id.clone(), picking);
    h.bot.wait_idle();
    assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(2))]);
}

#[test]
fn a_switch_button_in_a_group_moves_nobody() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let session = h.cfg.data_dir.join("other.json");
    fs::write(&session, "{}").unwrap();
    let addr = addr_home();
    let other = h
        .bot
        .accounts()
        .connect(ADMIN, "Meera", &addr.id, &addr.to_string(), &session);
    let code = h.bot.accounts().invite(&other.id);
    let hh_code = h.bot.accounts().invite(&hh.id);
    h.bot.accounts().join(7, "Ravi", &hh_code);
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": 7, "first_name": "Ravi"},
        "data": format!("join:{code}"),
        "message": {"chat": {"id": -5}, "message_id": 3},
    }));
    assert_eq!(h.bot.accounts().household_of(7).unwrap().id, hh.id);
}

#[test]
fn ordering_turned_off_during_a_wait_asks_instead_of_ordering() {
    let h = Harness::with_durations(
        Duration::from_millis(150),
        Duration::from_secs(60),
        Duration::from_secs(PICK_WAIT_SECS),
    );
    let hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            place_orders: Some(false),
            ..Default::default()
        },
    );
    h.sent("🧺 Your basket", NEW, "Ordering is off");
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().opened, 0);
    assert!(placed(&hh).is_empty());
}

#[test]
fn turning_ordering_off_stops_the_countdown_at_once() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    h.bot.on_message(&message("/ordering off", NEW));
    h.sent("🧺 Your basket", NEW, "Ordering is off");
    h.bot.wait_idle();
    assert!(!h.bot.has_holds());
    assert_eq!(hh.ledger().hold(), None);
    assert_eq!(h.shop.state.lock().unwrap().opened, 0);
}

#[test]
fn group_gate_skips_reader_for_chatter() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    let called = Arc::new(Mutex::new(Vec::<String>::new()));
    let called_clone = Arc::clone(&called);
    h.read.set_fn(move |text, _, _| {
        called_clone.lock().unwrap().push(text.to_string());
        Ok(Request::default())
    });
    *h.decide.is_for_bot.lock().unwrap() = Box::new(|_, _, _| false);
    h.bot.on_message(&group_message("good morning", NEW, -5));
    h.bot.wait_idle();
    assert!(called.lock().unwrap().is_empty());
    assert!(!h.tg.sent().iter().any(|m| m.chat_id == -5));
}

#[test]
fn private_chat_never_calls_group_gate() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    let gated = Arc::new(Mutex::new(Vec::<String>::new()));
    let gated_clone = Arc::clone(&gated);
    *h.decide.is_for_bot.lock().unwrap() = Box::new(move |text, _, _| {
        gated_clone.lock().unwrap().push(text.to_string());
        false
    });
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    assert!(gated.lock().unwrap().is_empty());
}

#[test]
fn group_gate_is_bypassed_during_active_hold() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let gated = Arc::new(Mutex::new(Vec::<String>::new()));
    let gated_clone = Arc::clone(&gated);
    *h.decide.is_for_bot.lock().unwrap() = Box::new(move |text, _, _| {
        gated_clone.lock().unwrap().push(text.to_string());
        false
    });
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();

    h.read.set_request(Request {
        clear_basket: true,
        ..Default::default()
    });
    h.bot.on_message(&group_message("stop", NEW, -5));
    h.said("Basket emptied.", -5);
    h.bot.wait_idle();
    assert!(gated.lock().unwrap().is_empty());
    assert!(hh.ledger().basket().is_empty());
    assert_eq!(hh.ledger().hold(), None);
}

#[test]
fn address_fallback_uses_labels_only_and_selects_match() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let seen = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
    let seen_clone = Arc::clone(&seen);
    *h.decide.match_address.lock().unwrap() = Box::new(move |spoken, labels| {
        seen_clone
            .lock()
            .unwrap()
            .push((spoken.to_string(), labels.to_vec()));
        Some(1)
    });
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        address: "office".to_string(),
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread to office", NEW));
    h.sent("⏳ I'll order this", NEW, "Delivering to Work");
    h.bot.wait_idle();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(
            "office".to_string(),
            vec!["Home".to_string(), "Work".to_string()]
        )]
    );
    h.tap(&hh, None, NEW, None);
    h.said("✅ Ordered to Work", NEW);
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().placed_to, vec!["addr-work"]);
}

#[test]
fn address_fallback_never_overrides_ambiguous_or_duplicate_labels() {
    let h = Harness::new();
    let hh = h.connect_shop();

    // 1. Ambiguous substring multi-match: "home" matches both "Home" and "Mom's Home" -> never call Decider.
    h.shop.state.lock().unwrap().addresses = vec![
        addr_home(),
        Address {
            id: "addr-mom".to_string(),
            label: "Mom's Home".to_string(),
            line: "Lane 2".to_string(),
        },
    ];
    let called = Arc::new(Mutex::new(Vec::<String>::new()));
    let called_clone = Arc::clone(&called);
    *h.decide.match_address.lock().unwrap() = Box::new(move |spoken, _| {
        called_clone.lock().unwrap().push(spoken.to_string());
        Some(0)
    });
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        address: "home".to_string(),
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread to home", NEW));
    h.said("Which saved address: Home, Mom's Home?", NEW);
    h.bot.wait_idle();
    assert!(called.lock().unwrap().is_empty());
    assert!(hh.ledger().basket().is_empty());

    // 2. Duplicate Zepto labels: two "Work" addresses -> reject Decider match.
    h.shop.state.lock().unwrap().addresses = vec![
        addr_home(),
        Address {
            id: "addr-w1".to_string(),
            label: "Work".to_string(),
            line: "Tower A".to_string(),
        },
        Address {
            id: "addr-w2".to_string(),
            label: "Work".to_string(),
            line: "Tower B".to_string(),
        },
    ];
    *h.decide.match_address.lock().unwrap() = Box::new(|_, _| Some(1));
    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        address: "office".to_string(),
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread to office", NEW));
    h.said("Which saved address: Home, Work, Work?", NEW);
    h.bot.wait_idle();
    assert!(hh.ledger().basket().is_empty());
}

#[test]
fn pick_ranking_surfaces_best_matches() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    let products = vec![
        Product::new("Eggless Cake", "200 g", "https://shop.example/1"),
        Product::new("Egg Noodles", "150 g", "https://shop.example/2"),
        Product::new("Egg Puff", "1 pc", "https://shop.example/3"),
        Product::new("Egg Mayo", "250 g", "https://shop.example/4"),
        Product::new("Farm Fresh Eggs", "6 pcs", "https://shop.example/5"),
    ];
    let p_search = products.clone();
    h.shop.state.lock().unwrap().search_fn = Some(Box::new(move |_, _| p_search.clone()));

    let seen = Arc::new(Mutex::new(Vec::<(
        String,
        Qty,
        Vec<String>,
        usize,
        Option<usize>,
    )>::new()));
    let seen_clone = Arc::clone(&seen);
    *h.decide.rank_picks.lock().unwrap() =
        Box::new(move |asked, qty, choices, limit, page_size| {
            seen_clone.lock().unwrap().push((
                asked.to_string(),
                qty.clone(),
                choices.iter().map(|c| c.name.clone()).collect(),
                limit,
                page_size,
            ));
            let mut out = vec![choices.last().unwrap().clone()];
            out.extend(choices.iter().take(limit - 1).cloned());
            out
        });

    h.read.set_request(Request {
        add: vec![("egg".into(), Qty::Packs(1))],
        ..Default::default()
    });
    h.bot.on_message(&message("egg", NEW));
    h.sent("Farm Fresh Eggs", NEW, "");
    let nav = h.said("More options for \"egg\":", NEW);
    h.bot.wait_idle();

    let expected_names: Vec<String> = products.iter().map(|p| p.name.clone()).collect();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(
            "egg".to_string(),
            Qty::Packs(1),
            expected_names,
            products.len(),
            Some(CARDS),
        )]
    );
    let offered: Vec<String> =
        h.tg.sent()
            .into_iter()
            .filter(|m| products.iter().any(|p| m.text.contains(&p.name)))
            .map(|m| m.text)
            .collect();
    assert_eq!(offered.len(), CARDS);
    assert!(offered.iter().any(|t| t.contains("Farm Fresh Eggs")));
    assert!(!offered.iter().any(|t| t.contains("Egg Mayo")));
    assert!(nav.buttons.unwrap().iter().any(|(l, _)| l == "Next ➡️"));
}

#[test]
fn worker_failure_alerts_admin() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    h.read
        .set_fn(|_, _, _| Err(IntentError::Transport("api down".to_string())));
    h.bot.on_message(&message("2 bread", NEW));
    h.said("Something went wrong.", NEW);
    h.sent("⚠️ Bot error in handle:", ADMIN, "TransportError");
}

#[test]
fn new_item_selects_usual_variant_from_past_orders() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_half = Product {
        name: "Amul Taaza Milk".to_string(),
        size: "500 ml".to_string(),
        url: "https://shop.example/pn/amul/pvid/pv-500".to_string(),
        price: "₹30".to_string(),
        image: String::new(),
        mrp: String::new(),
        family: "amul".to_string(),
    };
    let amul_full = Product {
        name: "Amul Taaza Milk".to_string(),
        size: "1 l".to_string(),
        url: "https://shop.example/pn/amul/pvid/pv-1000".to_string(),
        price: "₹58".to_string(),
        image: String::new(),
        mrp: String::new(),
        family: "amul".to_string(),
    };
    let mother = Product {
        name: "Mother Dairy Milk".to_string(),
        size: "500 ml".to_string(),
        url: "https://shop.example/pn/md/pvid/pv-md".to_string(),
        price: "₹32".to_string(),
        image: String::new(),
        mrp: String::new(),
        family: "md".to_string(),
    };
    {
        let mut st = h.shop.state.lock().unwrap();
        st.past_orders_fn = Some(Box::new(|_, _| {
            vec![
                ("Amul Taaza Milk".to_string(), 5),
                ("Mother Dairy Milk".to_string(), 2),
            ]
        }));
        let (ah, af, md) = (amul_half.clone(), amul_full.clone(), mother.clone());
        st.search_fn = Some(Box::new(move |_, _| {
            vec![af.clone(), ah.clone(), md.clone()]
        }));
    }
    *h.decide.match_past.lock().unwrap() =
        Box::new(|_, candidates| (0..candidates.len()).collect());

    h.read.set_request(Request {
        add: vec![("curd".into(), Qty::Packs(2))],
        ..Default::default()
    });
    h.bot.on_message(&message("2 curd", NEW));
    h.sent(
        "Picked from past orders:",
        NEW,
        "curd → Amul Taaza Milk (500 ml)",
    );
    h.sent("🧺 Your basket", NEW, "Amul Taaza Milk 1 l ×1");
    h.bot.wait_idle();

    let saved = hh.catalog().choices("curd");
    assert_eq!(saved.len(), 1);
    let variants: Vec<&str> = saved[0].sizes.iter().map(Product::variant).collect();
    assert_eq!(variants, vec!["pv-500", "pv-1000"]);
    assert!(
        !h.tg
            .sent()
            .iter()
            .any(|m| m.text.starts_with("Which \"curd\""))
    );
}

#[test]
fn past_order_out_of_stock_falls_back_to_options() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    {
        let mut st = h.shop.state.lock().unwrap();
        st.past_orders_fn = Some(Box::new(|_, _| vec![("Old Eggs".to_string(), 4)]));
        st.search_fn = Some(Box::new(|query, _| {
            if query == "Old Eggs" {
                Vec::new()
            } else {
                vec![Product {
                    name: "Fresh Eggs".to_string(),
                    size: "6 pcs".to_string(),
                    url: "https://shop.example/eggs/1".to_string(),
                    price: "₹60".to_string(),
                    image: String::new(),
                    mrp: String::new(),
                    family: String::new(),
                }]
            }
        }));
    }
    *h.decide.match_past.lock().unwrap() = Box::new(|_, _| vec![0]);

    h.read.set_request(Request {
        add: vec![("egg".into(), Qty::Packs(1))],
        ..Default::default()
    });
    h.bot.on_message(&message("egg", NEW));
    h.said("Which \"egg\"", NEW);
    h.bot.wait_idle();
    assert!(
        !h.tg
            .sent()
            .iter()
            .any(|m| m.text.starts_with("Picked from past orders:"))
    );
}

#[test]
fn reset_item_shows_paginated_options_and_saves_without_ordering() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let products: Vec<Product> = (1..=6)
        .map(|i| Product {
            name: format!("Milk Brand {i}"),
            size: "500 ml".to_string(),
            url: format!("https://shop.example/pn/m{i}/pvid/pv-{i}"),
            price: "₹30".to_string(),
            image: String::new(),
            mrp: String::new(),
            family: String::new(),
        })
        .collect();
    let p_search = products.clone();
    h.shop.state.lock().unwrap().search_fn = Some(Box::new(move |_, _| p_search.clone()));

    // /reset lists saved items with buttons.
    h.bot.on_message(&message("/reset", NEW));
    let list_msg = h.said("Saved products (tap to reset):", NEW);
    h.bot.wait_idle();
    let buttons = list_msg.buttons.unwrap();
    let milk_btn = buttons
        .iter()
        .find(|(l, _)| l == "🔄 Reset milk")
        .map(|(_, d)| d.clone())
        .unwrap();
    assert!(buttons.iter().any(|(l, _)| l == "🔄 Reset all"));

    // Tapping the milk reset button clears milk, removes it from basket, and shows page 1 (1–4 of 6).
    hh.ledger().set_basket(&[("milk".into(), Qty::Packs(1))]);
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": milk_btn,
        "message": {"chat": {"id": NEW}, "message_id": list_msg.id},
    }));
    h.sent("Choose new product for \"milk\" (1–4 of 6):", NEW, "");
    let nav = h.said("More options for \"milk\":", NEW);
    h.bot.wait_idle();
    assert!(hh.catalog().choices("milk").is_empty());
    assert!(hh.ledger().basket().is_empty());
    let next_btn = nav
        .buttons
        .unwrap()
        .into_iter()
        .find(|(l, _)| l == "Next ➡️")
        .map(|(_, d)| d)
        .unwrap();

    // Tap Next ➡️ to view page 2 (5–6 of 6), then pick item 5 (Milk Brand 5).
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": next_btn,
    }));
    h.sent("Choose new product for \"milk\" (5–6 of 6):", NEW, "");
    let pick_btn = h.said("Milk Brand 5", NEW).buttons.unwrap()[0].1.clone();
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": pick_btn,
    }));
    h.bot.wait_idle();

    // Saved to catalog without adding to basket or ordering.
    let saved = hh.catalog().choices("milk");
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].sizes[0].name, "Milk Brand 5");
    assert!(hh.ledger().basket().is_empty());
    assert_eq!(h.shop.state.lock().unwrap().orders, 0);
}

#[test]
fn natural_language_reset_and_order_shows_options_immediately() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.read.set_request(Request {
        reset: vec!["milk".into()],
        add: vec![("milk".into(), Qty::Packs(2))],
        ..Default::default()
    });
    h.bot
        .on_message(&message("reset milk and order 2 milk", NEW));
    h.said("Which \"milk\" (×2)?", NEW);
    h.bot.wait_idle();
    assert!(hh.catalog().choices("milk").is_empty());
}

#[test]
fn reset_all_clears_local_preferences_and_allows_past_orders_next_time() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let amul_p = Product {
        name: "Amul Taaza Milk".to_string(),
        size: "500 ml".to_string(),
        url: "https://shop.example/pn/amul/pvid/pv-500".to_string(),
        price: "₹30".to_string(),
        image: String::new(),
        mrp: String::new(),
        family: String::new(),
    };
    {
        let mut st = h.shop.state.lock().unwrap();
        st.past_orders_fn = Some(Box::new(|_, _| vec![("Amul Taaza Milk".to_string(), 6)]));
        let a = amul_p.clone();
        st.search_fn = Some(Box::new(move |_, _| vec![a.clone()]));
    }
    *h.decide.match_past.lock().unwrap() = Box::new(|_, _| vec![0]);

    h.bot.on_message(&message("/reset cheese", NEW));
    h.sent("No saved product for \"cheese\".", NEW, "");
    h.bot.on_message(&message("/reset", NEW));
    let list_msg = h.said("Saved products (tap to reset):", NEW);
    h.bot.wait_idle();
    let reset_all_btn = list_msg
        .buttons
        .unwrap()
        .into_iter()
        .find(|(l, _)| l == "🔄 Reset all")
        .map(|(_, d)| d)
        .unwrap();
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": reset_all_btn,
        "message": {"chat": {"id": NEW}, "message_id": list_msg.id},
    }));
    h.sent("Cleared all saved preferences.", NEW, "");
    h.bot.wait_idle();
    assert!(hh.catalog().saved().is_empty());
    h.bot.on_message(&message("/reset", NEW));
    h.sent("No saved products to reset.", NEW, "");
    h.bot.wait_idle();

    // Next time user speaks milk, past orders ARE checked and auto-selected.
    h.read.set_request(Request {
        add: vec![("milk".into(), Qty::Packs(1))],
        ..Default::default()
    });
    h.bot.on_message(&message("milk", NEW));
    h.sent(
        "Picked from past orders:",
        NEW,
        "milk → Amul Taaza Milk (500 ml)",
    );
    h.bot.wait_idle();
}

#[test]
fn past_order_not_in_initial_search_searches_by_past_name() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let usual = Product {
        name: "Akshayakalpa Organic Milk".to_string(),
        size: "500 ml".to_string(),
        url: "https://shop.example/pn/ak/pvid/pv-ak".to_string(),
        price: "₹48".to_string(),
        image: String::new(),
        mrp: String::new(),
        family: String::new(),
    };
    {
        let mut st = h.shop.state.lock().unwrap();
        st.past_orders_fn = Some(Box::new(|_, _| {
            vec![("Akshayakalpa Organic Milk".to_string(), 8)]
        }));
        let u = usual.clone();
        st.search_fn = Some(Box::new(move |query, _| {
            if query == "Akshayakalpa Organic Milk" {
                vec![u.clone()]
            } else {
                vec![Product {
                    name: "Other Milk".to_string(),
                    size: "500 ml".to_string(),
                    url: "https://shop.example/pn/o/pvid/pv-o".to_string(),
                    price: "₹30".to_string(),
                    image: String::new(),
                    mrp: String::new(),
                    family: String::new(),
                }]
            }
        }));
    }
    *h.decide.match_past.lock().unwrap() = Box::new(|_, _| vec![0]);

    h.read.set_request(Request {
        add: vec![("organic milk".into(), Qty::Packs(1))],
        ..Default::default()
    });
    h.bot.on_message(&message("organic milk", NEW));
    h.sent(
        "Picked from past orders:",
        NEW,
        "organic milk → Akshayakalpa Organic Milk (500 ml)",
    );
    h.bot.wait_idle();
    let saved = hh.catalog().choices("organic milk");
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].sizes[0].variant(), "pv-ak");
    assert_eq!(saved[0].sizes[0].price, "₹48");
}

#[test]
fn duplicate_reset_names_and_open_picking_and_long_key_hint() {
    let h = Harness::new();
    let hh = h.connect_shop();

    // Duplicate/aliased reset names don't emit a spurious "No saved product".
    let mut cat = store::read_map(&hh.catalog().path);
    cat.insert(
        "milk".to_string(),
        json!({
            "aliases": ["doodh"],
            "choices": [one(Product {
                name: "Milk".to_string(),
                size: "500 ml".to_string(),
                url: "https://shop.example/milk".to_string(),
                price: "₹30".to_string(),
                image: String::new(),
                mrp: String::new(),
                family: String::new(),
            }).to_value()],
        }),
    );
    store::write(&hh.catalog().path, &Value::Object(cat)).unwrap();

    h.read.set_request(Request {
        reset: vec!["milk".into(), "doodh".into()],
        ..Default::default()
    });
    h.bot.on_message(&message("reset milk and doodh", NEW));
    h.sent("Choose new product for \"milk\":", NEW, "");
    h.bot.wait_idle();
    assert!(
        !h.tg
            .sent()
            .iter()
            .any(|m| m.text.contains("No saved product for \"doodh\""))
    );

    // Long UTF-8 item key exceeding 64-byte callback_data omits its button and shows the /reset <item> hint.
    let long_key = "दूध".repeat(10);
    hh.catalog().learn(
        &long_key,
        &one(Product {
            name: "Long Milk".to_string(),
            size: "500 ml".to_string(),
            url: "https://shop.example/lm".to_string(),
            price: "₹30".to_string(),
            image: String::new(),
            mrp: String::new(),
            family: String::new(),
        }),
        None,
    );
    h.bot.on_message(&message("/reset", NEW));
    h.sent(
        "Saved products (tap to reset):",
        NEW,
        "Or send /reset <item>.",
    );
    h.bot.wait_idle();

    // Resetting an item already picked in an open Picking session does not re-add it in _settled.
    let mut p = Picking::new(NEW, &hh.id);
    p.picked.push(("bread".into(), Qty::Packs(1)));
    h.bot.with_picking(|map| {
        map.insert("pid1".to_string(), p);
    });
    h.bot.reset_items(NEW, &hh, &["bread".to_string()]);
    let p_after = h.bot.with_picking(|map| map.shift_remove("pid1").unwrap());
    assert!(p_after.picked.is_empty());
    h.bot.settled(NEW, &hh, p_after);
    h.sent("Nothing left to order.", NEW, "");
}

// ---------------------------------------------------------------------------
// Additional coverage: voice notes, access control, commands, solo-owner rules
// ---------------------------------------------------------------------------

#[test]
fn voice_note_transcribes_deletes_audio_and_handles_request() {
    let h = Harness::new();
    let _hh = h.connect_shop();
    let audio_path = h.cfg.data_dir.join("voice.oga");
    fs::write(&audio_path, b"fake audio").unwrap();
    h.tg.set_download_path(audio_path.clone());
    h.transcribe.set_text("2 bread");

    h.bot.on_message(&json!({
        "message_id": 11,
        "chat": {"id": NEW, "type": "private"},
        "from": {"id": NEW, "first_name": "Asha"},
        "voice": {"file_id": "voice-file-1"},
    }));
    h.said("🎙️ Heard: \"2 bread\"", NEW);
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    assert!(!audio_path.exists());
}

#[test]
fn id_command_bypasses_allow_check_and_solo_owner_cannot_accept_invite() {
    let h = Harness::new();
    h.bot.on_message(&message("/id", 999));
    h.said("Your Telegram id is 999.", 999);

    let hh = h.connect_shop();
    let session = h.cfg.data_dir.join("other2.json");
    fs::write(&session, "{}").unwrap();
    let addr = addr_home();
    let other = h
        .bot
        .accounts()
        .connect(ADMIN, "Meera", &addr.id, &addr.to_string(), &session);
    let code = h.bot.accounts().invite(&other.id);
    h.bot.on_message(&message(&format!("/start {code}"), NEW));
    h.said(
        "You have your own shop account here. /leave it first, then open the link.",
        NEW,
    );
    assert_eq!(h.bot.accounts().household_of(NEW).unwrap().id, hh.id);
}

#[test]
fn leave_solo_requires_yes_and_members_remove_works() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("/leave", NEW));
    h.said("You're the only one here", NEW);
    assert!(h.bot.accounts().household_of(NEW).is_some());

    let code = h.bot.accounts().invite(&hh.id);
    h.bot.accounts().join(7, "Ravi", &code);
    h.bot.on_message(&message("/members", NEW));
    let mem_msg = h.said("Ordering with this account:", NEW);
    let rm_btn = mem_msg
        .buttons
        .unwrap()
        .into_iter()
        .find(|(l, _)| l == "Remove Ravi")
        .map(|(_, d)| d)
        .unwrap();
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": rm_btn,
        "message": {"chat": {"id": NEW}, "message_id": mem_msg.id},
    }));
    h.said("Removed Ravi.", NEW);
    h.said("You no longer order with that account.", 7);
    h.bot.wait_idle();
    assert!(h.bot.accounts().household_of(7).is_none());

    h.bot.on_message(&message("/leave yes", NEW));
    h.said("You no longer order with that account.", NEW);
    h.bot.wait_idle();
    assert!(h.bot.accounts().household_of(NEW).is_none());
}

#[test]
fn access_request_alerts_are_deduped_and_group_setup_is_refused() {
    let h = Harness::new();
    h.bot.on_message(&message("hi", 77));
    h.bot.on_message(&message("hi again", 77));
    let admin_alerts: Vec<_> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == ADMIN && m.text.contains("wants to use the bot."))
            .collect();
    assert_eq!(admin_alerts.len(), 1);

    let _hh = h.connect_shop();
    h.bot.on_message(&group_message("/setup", NEW, -9));
    h.said(
        "Send /setup in a private chat with me: it needs your phone number and OTP.",
        -9,
    );
}

#[test]
fn setup_cancel_cleans_up_reply_channel_and_temp_file() {
    let h = Harness::new();
    h.bot.accounts().allow(NEW);
    h.bot.on_message(&message("/setup", NEW));
    h.said("Let's connect", NEW);
    h.bot.on_message(&message("/cancel", NEW));
    h.said(
        "❌ Stopped. Nothing changed; send /setup to try again.",
        NEW,
    );
    assert!(!h.cfg.data_dir.join(format!(".login-{NEW}.json")).exists());
}

#[test]
fn send_ask_uses_prefetched_photo_bytes_and_falls_back_to_url() {
    let h = Harness::new();
    let _hh = h.connect_shop();

    let url1 = "https://cdn.zeptonow.com/milk-1.webp";
    let url2 = "https://cdn.zeptonow.com/milk-2.jpg";
    let photo1 = PrefetchedPhoto {
        bytes: b"prefetched-webp".to_vec(),
        content_type: "image/webp".to_string(),
        filename: "photo.webp".to_string(),
    };
    h.tg.set_prefetched(url1, photo1.clone());

    h.shop.state.lock().unwrap().search_fn = Some(Box::new(move |_, _| {
        vec![
            Product {
                name: "Prefetched Curd".to_string(),
                size: "400 g".to_string(),
                url: "https://shop.example/curd/1".to_string(),
                price: "₹45".to_string(),
                image: url1.to_string(),
                mrp: String::new(),
                family: "curd1".to_string(),
            },
            Product {
                name: "Fallback Curd".to_string(),
                size: "400 g".to_string(),
                url: "https://shop.example/curd/2".to_string(),
                price: "₹50".to_string(),
                image: url2.to_string(),
                mrp: String::new(),
                family: "curd2".to_string(),
            },
            Product {
                name: "No Photo Curd".to_string(),
                size: "400 g".to_string(),
                url: "https://shop.example/curd/3".to_string(),
                price: "₹55".to_string(),
                image: String::new(),
                mrp: String::new(),
                family: "curd3".to_string(),
            },
        ]
    }));

    h.bot.on_message(&message("curd", NEW));
    h.said("No Photo Curd", NEW);
    h.bot.wait_idle();

    assert_eq!(
        h.tg.prefetch_batches(),
        vec![vec![url1.to_string(), url2.to_string(), String::new()]]
    );

    let bytes_calls = h.tg.photo_bytes_calls();
    assert_eq!(bytes_calls.len(), 1);
    assert_eq!(bytes_calls[0].0, NEW);
    assert_eq!(bytes_calls[0].1, photo1);
    assert!(bytes_calls[0].2.starts_with("Prefetched Curd\n"));

    let url_calls = h.tg.photo_url_calls();
    assert_eq!(url_calls.len(), 1);
    assert_eq!(url_calls[0].0, NEW);
    assert_eq!(url_calls[0].1, url2);
    assert!(url_calls[0].2.starts_with("Fallback Curd\n"));

    // Card order in chat remains strictly 1, 2, 3 after the header.
    let card_texts: Vec<String> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == NEW && m.text.contains("Curd"))
            .map(|m| m.text)
            .collect();
    assert_eq!(card_texts.len(), 3);
    assert!(card_texts[0].starts_with("Prefetched Curd\n"));
    assert!(card_texts[1].starts_with("Fallback Curd\n"));
    assert!(card_texts[2].starts_with("No Photo Curd\n"));
}

#[derive(Debug, Clone)]
struct CapturedEvent {
    level: tracing::Level,
    message: String,
    fields: HashMap<String, String>,
    ctx: LogContext,
}

struct EventCapture(Arc<Mutex<Vec<CapturedEvent>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for EventCapture {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct FieldVisitor {
            message: String,
            fields: HashMap<String, String>,
        }
        impl tracing::field::Visit for FieldVisitor {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "message" {
                    self.message = value.to_string();
                } else {
                    self.fields
                        .insert(field.name().to_string(), value.to_string());
                }
            }
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                self.fields
                    .insert(field.name().to_string(), value.to_string());
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.message = format!("{value:?}");
                } else {
                    self.fields
                        .insert(field.name().to_string(), format!("{value:?}"));
                }
            }
        }
        let mut visitor = FieldVisitor {
            message: String::new(),
            fields: HashMap::new(),
        };
        event.record(&mut visitor);
        self.0.lock().unwrap().push(CapturedEvent {
            level: *event.metadata().level(),
            message: visitor.message,
            fields: visitor.fields,
            ctx: logs::get_context(),
        });
    }
}

fn capture_events(f: impl FnOnce()) -> Vec<CapturedEvent> {
    use tracing_subscriber::prelude::*;
    let events = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(EventCapture(Arc::clone(&events)));
    logs::clear_context();
    tracing::subscriber::with_default(subscriber, f);
    logs::clear_context();
    events.lock().unwrap().clone()
}

fn ctx_for_household(hid: &str) -> LogContext {
    logs::clear_context();
    logs::with_bound("household_id", hid.to_string(), logs::get_context)
}

#[test]
fn health_check_skips_unconnected_accounts_and_alerts_expired_ones() {
    let h = Harness::new();
    let expired = h.connect_shop();

    let empty_addr_session = h.cfg.data_dir.join("empty-addr.json");
    fs::write(&empty_addr_session, "{}").unwrap();
    h.bot.accounts().allow(ADMIN);
    let empty_addr = h
        .bot
        .accounts()
        .connect(ADMIN, "Admin", "", "", &empty_addr_session);

    let handed_over_session = h.cfg.data_dir.join("handed-over.json");
    fs::write(&handed_over_session, "{}").unwrap();
    let other_uid = 99;
    h.bot.accounts().allow(other_uid);
    let addr = addr_home();
    let handed_over = h.bot.accounts().connect(
        other_uid,
        "Ravi",
        &addr.id,
        &addr.to_string(),
        &handed_over_session,
    );

    let opened_files = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let opened_hook = Arc::clone(&opened_files);
    let expired_state = expired.state_file();
    let handed_over_state = handed_over.state_file();
    h.shop.state.lock().unwrap().deliver_hook = Some(Arc::new(move |login_file, _addr_id| {
        opened_hook.lock().unwrap().push(login_file.to_path_buf());
        if login_file == expired_state {
            Err(ShopError::new(shop::LOGIN_EXPIRED))
        } else if login_file == handed_over_state {
            Err(ShopError::new(shop::NOT_CONNECTED))
        } else {
            panic!("unexpected health check for {login_file:?}");
        }
    }));

    let events = capture_events(|| h.bot.health());

    // Household with empty address_id never even opens the shop.
    let opened = opened_files.lock().unwrap().clone();
    assert!(!opened.contains(&empty_addr.state_file()));
    assert!(opened.contains(&handed_over.state_file()));
    assert!(opened.contains(&expired.state_file()));

    // Both unconnected households log info "health check skipped", no warnings, no DMs.
    for hid in [&empty_addr.id, &handed_over.id] {
        let expected_ctx = ctx_for_household(hid);
        assert!(
            events.iter().any(|e| {
                e.level == tracing::Level::INFO
                    && e.message == "health check skipped"
                    && e.ctx == expected_ctx
            }),
            "expected info skip log for {hid}, got: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| e.level == tracing::Level::WARN && e.ctx == expected_ctx),
            "unexpected warn log for unconnected {hid}: {events:?}"
        );
    }
    assert!(
        !h.tg
            .sent()
            .iter()
            .any(|m| m.chat_id == ADMIN || m.chat_id == other_uid)
    );

    // Connected expired account still logs warn and alerts its owner.
    let expired_ctx = ctx_for_household(&expired.id);
    assert!(events.iter().any(|e| {
        e.level == tracing::Level::WARN
            && e.message == "health check failed"
            && e.ctx == expired_ctx
    }));
    h.sent(
        "⚠️ Daily check of your shop account failed:",
        NEW,
        shop::LOGIN_EXPIRED,
    );
}

#[test]
fn restart_does_not_resend_reconnect_even_after_send_failure_or_stale_state() {
    let h = Harness::new();
    let session = h.cfg.data_dir.join("old.json");
    fs::write(&session, "{}").unwrap();
    h.bot.accounts().allow(ADMIN);
    let old = h.bot.accounts().connect(ADMIN, "Admin", "", "", &session);

    // First start fails to deliver RECONNECT (e.g. HTTP 400 chat not found).
    h.tg.set_fail_send(true);
    let events = capture_events(|| h.bot.resume());
    let expected_ctx = ctx_for_household(&old.id);
    assert!(
        events.iter().any(|e| {
            e.level == tracing::Level::WARN
                && e.message == "telegram send failed"
                && e.ctx == expected_ctx
        }),
        "expected telegram send failed with household_id bound, got: {events:?}"
    );
    let saved = store::read_map(h.bot.saved_path());
    assert_eq!(saved["reconnected"][&old.id], json!(ADMIN));

    // Subsequent restart does not re-send RECONNECT even once Telegram succeeds.
    h.tg.set_fail_send(false);
    let r1 = h.restarted();
    r1.resume();
    assert!(h.tg.sent().iter().all(|m| m.text != RECONNECT));

    // Quiet period longer than KEEP_SECS (>24h) drops offset but still suppresses RECONNECT.
    let mut data = store::read_map(h.bot.saved_path());
    data.insert("offset".to_string(), json!(42));
    data.insert("at".to_string(), json!(now_epoch() - 2.0 * 86400.0));
    store::write(h.bot.saved_path(), &Value::Object(data)).unwrap();
    let r2 = h.restarted();
    assert_eq!(r2.offset(), None);
    r2.resume();
    assert!(h.tg.sent().iter().all(|m| m.text != RECONNECT));

    // A different bot token starts fresh and prompts once.
    let mut data = store::read_map(h.bot.saved_path());
    data.insert("bot".to_string(), json!("other-bot"));
    store::write(h.bot.saved_path(), &Value::Object(data)).unwrap();
    let r3 = h.restarted();
    r3.resume();
    let reconnects: Vec<_> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.text == RECONNECT)
            .collect();
    assert_eq!(reconnects.len(), 1);
    assert_eq!(reconnects[0].chat_id, ADMIN);
}

#[test]
fn reconnect_resets_when_account_connects_changes_owner_or_disappears() {
    let h = Harness::new();
    let session = h.cfg.data_dir.join("old.json");
    fs::write(&session, "{}").unwrap();
    h.bot.accounts().allow(ADMIN);
    let old = h.bot.accounts().connect(ADMIN, "Admin", "", "", &session);

    h.bot.resume();
    assert_eq!(
        h.tg.sent().iter().filter(|m| m.text == RECONNECT).count(),
        1
    );

    // Connecting the household clears the persisted entry so a future disconnect prompts again.
    h.bot.accounts().update(
        &old.id,
        HouseholdUpdate {
            address_id: Some("addr-home".to_string()),
            ..Default::default()
        },
    );
    let r1 = h.restarted();
    r1.resume();
    assert!(
        store::read_map(h.bot.saved_path())["reconnected"]
            .as_object()
            .unwrap()
            .get(&old.id)
            .is_none()
    );

    h.bot.accounts().update(
        &old.id,
        HouseholdUpdate {
            address_id: Some(String::new()),
            ..Default::default()
        },
    );
    let r2 = h.restarted();
    r2.resume();
    assert_eq!(
        h.tg.sent().iter().filter(|m| m.text == RECONNECT).count(),
        2
    );

    // Owner handover (/leave) clears the old owner's entry so the new owner is prompted once.
    let code = r2.accounts().invite(&old.id);
    r2.accounts().join(7, "Ravi", &code);
    r2.on_message(&message("/leave", ADMIN));
    h.said("You now own this shop account.", 7);
    r2.wait_idle();
    assert!(
        store::read_map(h.bot.saved_path())["reconnected"]
            .as_object()
            .unwrap()
            .get(&old.id)
            .is_none()
    );

    let r3 = h.restarted();
    r3.resume();
    let new_owner_reconnects: Vec<_> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == 7 && m.text == RECONNECT)
            .collect();
    assert_eq!(new_owner_reconnects.len(), 1);
    assert_eq!(
        store::read_map(h.bot.saved_path())["reconnected"][&old.id],
        json!(7)
    );

    // Subsequent restart does not re-send to the new owner.
    let r4 = h.restarted();
    r4.resume();
    assert_eq!(
        h.tg.sent()
            .iter()
            .filter(|m| m.chat_id == 7 && m.text == RECONNECT)
            .count(),
        1
    );

    // Deleting the household removes it from persisted state.
    r4.on_message(&message("/leave yes", 7));
    r4.wait_idle();
    assert!(
        store::read_map(h.bot.saved_path())["reconnected"]
            .as_object()
            .unwrap()
            .get(&old.id)
            .is_none()
    );

    // Ghost household ids left in bot.json are pruned on resume.
    let mut data = store::read_map(h.bot.saved_path());
    data.insert("reconnected".to_string(), json!({"ghost": 123}));
    store::write(h.bot.saved_path(), &Value::Object(data)).unwrap();
    let r5 = h.restarted();
    r5.resume();
    assert!(
        store::read_map(h.bot.saved_path())["reconnected"]
            .as_object()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn access_request_dedups_by_uid_and_throttles_unapproved_replies() {
    let h = Harness::new();
    for (name, username) in [("Alice", "alice1"), ("Bob", "bob2"), ("Carol", "carol3")] {
        h.bot.on_message(&json!({
            "message_id": 1,
            "chat": {"id": 77, "type": "private"},
            "from": {"id": 77, "first_name": name, "username": username},
            "text": "hi",
        }));
    }
    let admin_alerts: Vec<_> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == ADMIN && m.text.contains("wants to use the bot."))
            .collect();
    assert_eq!(admin_alerts.len(), 1);
    let welcomes: Vec<_> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == 77 && m.text.starts_with("👋 Hi "))
            .collect();
    assert_eq!(welcomes.len(), 1);

    for _ in 0..4 {
        h.bot.on_message(&message("/id", 77));
        h.bot.on_message(&message("/start BOGUSCODE123", 77));
    }
    let id_replies: Vec<_> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == 77 && m.text == "Your Telegram id is 77.")
            .collect();
    assert_eq!(id_replies.len(), 1);
    let bad_invite_replies: Vec<_> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == 77 && m.text.starts_with("That invite link has expired"))
            .collect();
    assert_eq!(bad_invite_replies.len(), 1);
}

#[test]
fn join_switch_serializes_through_worker_and_notifies_new_owner() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let session = h.cfg.data_dir.join("other_join.json");
    fs::write(&session, "{}").unwrap();
    let addr = addr_home();
    let other = h
        .bot
        .accounts()
        .connect(ADMIN, "Meera", &addr.id, &addr.to_string(), &session);

    let hh_code = h.bot.accounts().invite(&hh.id);
    h.bot.accounts().join(7, "Ravi", &hh_code);

    // Record a reconnected marker for hh to verify join cleans it up on handover.
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            address_id: Some(String::new()),
            ..Default::default()
        },
    );
    h.bot.resume();
    assert_eq!(
        store::read_map(h.bot.saved_path())["reconnected"][&hh.id],
        json!(NEW)
    );

    let other_code = h.bot.accounts().invite(&other.id);
    // Space-padded lowercase code produces normalized join:{UPPER} callback_data.
    h.bot.on_message(&message(
        &format!("/start   {}   ", other_code.to_lowercase()),
        NEW,
    ));
    let confirm = h.said("This link moves you", NEW);
    let btn_data = confirm.buttons.unwrap()[0].1.clone();
    assert_eq!(btn_data, format!("join:{other_code}"));

    let pause = h.pause_worker();
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW, "first_name": "Asha"},
        "data": btn_data,
        "message": {"chat": {"id": NEW}, "message_id": confirm.id},
    }));
    // Still in old household while worker is paused.
    assert_eq!(h.bot.accounts().household_of(NEW).unwrap().id, hh.id);
    assert!(hh.state_file().exists());

    pause.resume();
    h.sent("🎉 Welcome! You now order with Meera's", NEW, "");
    h.said(
        "You now own this shop account. /setup to log it in with yours.",
        7,
    );
    h.bot.wait_idle();
    assert_eq!(h.bot.accounts().household_of(NEW).unwrap().id, other.id);
    assert_eq!(h.bot.accounts().get(&hh.id).unwrap().owner, 7);
    assert!(!hh.state_file().exists());
    assert!(
        store::read_map(h.bot.saved_path())["reconnected"]
            .as_object()
            .unwrap()
            .get(&hh.id)
            .is_none()
    );
}

#[test]
fn ordering_off_downgrades_llm_now_until_order_now_button() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            place_orders: Some(false),
            ..Default::default()
        },
    );

    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(2))],
        now: true,
        ..Default::default()
    });
    h.bot.on_message(&message("2 bread abhi", NEW));
    h.sent("🧺 Your basket", NEW, "Ordering is off");
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().opened, 0);
    assert!(placed(&hh).is_empty());

    // Standalone "order now" text with LLM now=true is also downgraded.
    h.read.set_request(Request {
        now: true,
        ..Default::default()
    });
    h.bot.on_message(&message("order now", NEW));
    h.bot.wait_idle();
    assert_eq!(h.shop.state.lock().unwrap().opened, 0);
    assert!(placed(&hh).is_empty());

    // Explicit Order now button tap still places the order.
    h.tap(&hh, None, NEW, None);
    h.said("✅ Ordered", NEW);
    h.bot.wait_idle();
    assert_eq!(placed(&hh), vec![vec![("bread".into(), Qty::Packs(2))]]);
}

#[test]
fn group_chat_restricts_invite_and_redacts_settings_address() {
    let h = Harness::new();
    let _hh = h.connect_shop();

    h.bot.on_message(&group_message("/invite", NEW, -5));
    h.said("Send /invite in a private chat", -5);
    assert!(
        !h.tg
            .sent()
            .iter()
            .any(|m| m.chat_id == -5 && m.text.contains("https://t.me/"))
    );

    h.bot.on_message(&group_message("/settings", NEW, -5));
    let grp_settings = h.said("Delivery:", -5);
    assert!(
        grp_settings
            .text
            .starts_with("Delivery: Home (/setup to change)")
    );
    assert!(!grp_settings.text.contains("T6/503"));
    assert!(!grp_settings.text.contains("MG Road"));

    h.bot.on_message(&group_message("/limit 2000", NEW, -5));
    let grp_change = h.sent("Delivery:", -5, "Daily limit: ₹2000");
    assert!(grp_change.starts_with("Delivery: Home (/setup to change)"));
    assert!(!grp_change.contains("T6/503"));

    // Private chat still shows the full address.
    h.bot.on_message(&message("/settings", NEW));
    let dm_settings = h.said("Delivery:", NEW);
    assert!(
        dm_settings
            .text
            .starts_with("Delivery: Home: T6/503, MG Road (/setup to change)")
    );
}

#[test]
fn guest_cannot_setup_until_approved_and_loses_access_when_removed() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let code = h.bot.accounts().invite(&hh.id);
    h.bot.accounts().join(7, "Ravi", &code);

    h.bot.on_message(&message("/setup", 7));
    h.said("Only admin-approved users can connect", 7);
    assert!(
        !h.tg
            .sent()
            .iter()
            .any(|m| m.chat_id == 7 && m.text.starts_with("Let's connect"))
    );
    let alert = h.said("Asha wants to use the bot.", ADMIN);
    assert_eq!(alert.buttons.unwrap()[0].1, "allow:7");

    // Admin approval grants setup access and starts setup.
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": ADMIN},
        "data": "allow:7",
    }));
    h.said("Let's connect", 7);

    // Another guest who is removed loses access immediately.
    let code2 = h.bot.accounts().invite(&hh.id);
    h.bot.accounts().join(8, "Meera", &code2);
    h.bot.on_message(&message("/members", NEW));
    let mem_msg = h.said("Ordering with this account:", NEW);
    let rm_btn = mem_msg
        .buttons
        .unwrap()
        .into_iter()
        .find(|(l, _)| l == "Remove Meera")
        .map(|(_, d)| d)
        .unwrap();
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": NEW},
        "data": rm_btn,
        "message": {"chat": {"id": NEW}, "message_id": mem_msg.id},
    }));
    h.said("Removed Meera.", NEW);
    h.bot.wait_idle();
    assert!(!h.bot.accounts().allowed(8));

    h.bot.on_message(&message("2 bread", 8));
    h.said("👋 Hi ", 8);
    assert_eq!(h.bot.unfinished_tasks(), 0);
}

#[test]
fn order_finished_and_worker_failure_logs_redact_pii_and_upstream_bodies() {
    use tracing_subscriber::prelude::*;

    let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
    let subscriber = tracing_subscriber::registry().with(EventCapture(Arc::clone(&events)));
    let _guard = tracing::subscriber::set_default(subscriber);

    // Run synchronously via a dedicated Bot instance's worker with the subscriber installed
    // by driving orders via `settled` (on current thread) for order finished, and checking
    // `IntentError::Api` redaction.
    let h = Harness::new();
    let hh = h.connect_shop();
    h.shop.state.lock().unwrap().place_fail = Some(FailKind::Shop(ShopError::with_logged(
        "the shop said: Flat 42B Secret Street is outside delivery zone",
        "the shop refused the request",
    )));
    let mut p = Picking::new(NEW, &hh.id);
    p.picked.push(("bread".into(), Qty::Packs(2)));
    p.when = "now".to_string();
    h.bot.settled(NEW, &hh, p);

    // Telegram reply to user still includes the helpful shop text.
    h.sent(
        "⚠️ I couldn't confirm the order",
        NEW,
        "Flat 42B Secret Street",
    );

    // `order finished` log contains only the redacted problem.
    let captured = events.lock().unwrap().clone();
    let finished = captured
        .iter()
        .find(|e| e.message == "order finished")
        .expect("order finished event logged");
    let ctx_dbg = format!("{:?}", finished.ctx);
    assert!(ctx_dbg.contains("the shop refused the request"));
    assert!(!ctx_dbg.contains("Flat 42B Secret Street"));

    // Worker failure on IntentError::Api logs kind + status only, never raw response body.
    drop(_guard);
    let h2 = Harness::new();
    let _hh2 = h2.connect_shop();
    let events2 = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
    let ev2_clone = Arc::clone(&events2);
    h2.read.set_fn(move |_, _, _| {
        Err(IntentError::Api {
            status: 400,
            detail: "SENSITIVE_UPSTREAM_BODY_LEAK".to_string(),
        })
    });
    // Install subscriber on the worker thread via a custom job.
    let sub_installed = Arc::new((Mutex::new(false), Condvar::new()));
    let si = Arc::clone(&sub_installed);
    h2.bot.enqueue_custom(NEW, "install_sub", move || {
        let sub = tracing_subscriber::registry().with(EventCapture(ev2_clone));
        let _ = tracing::subscriber::set_global_default(sub);
        let (lock, cvar) = &*si;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    });
    {
        let (lock, cvar) = &*sub_installed;
        let guard = lock.lock().unwrap();
        drop(cvar.wait_while(guard, |v| !*v).unwrap());
    }
    h2.bot.on_message(&message("2 bread", NEW));
    h2.said("Something went wrong.", NEW);
    h2.bot.wait_idle();

    let captured2 = events2.lock().unwrap().clone();
    let fail_ev = captured2
        .iter()
        .find(|e| e.message == "job failed")
        .expect("job failed event logged");
    assert_eq!(
        fail_ev.fields.get("kind").map(String::as_str),
        Some("ApiError")
    );
    assert_eq!(
        fail_ev.fields.get("status").map(String::as_str),
        Some("400")
    );
    assert!(
        !fail_ev
            .fields
            .values()
            .any(|v| v.contains("SENSITIVE_UPSTREAM_BODY_LEAK"))
    );
}

#[test]
fn per_household_queue_cap_basket_isolation_and_picking_sweep() {
    let h = Harness::new();
    let hh = h.connect_shop();

    h.read.set_request(Request::default());
    let pause = h.pause_worker();
    for i in 0..(MAX_QUEUED_PER_HOUSEHOLD + 2) {
        h.bot.on_message(&message(&format!("msg {i}"), NEW));
    }
    let full_msgs: Vec<_> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == NEW && m.text.starts_with("Too many requests"))
            .collect();
    assert_eq!(full_msgs.len(), 2);
    pause.resume();
    h.bot.wait_idle();

    // Household B can view /basket while household A has a job running on the worker.
    let session_b = h.cfg.data_dir.join("b.json");
    fs::write(&session_b, "{}").unwrap();
    let addr = addr_home();
    let _hh_b = h
        .bot
        .accounts()
        .connect(ADMIN, "Meera", &addr.id, &addr.to_string(), &session_b);
    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let e_clone = Arc::clone(&entered);
    let r_clone = Arc::clone(&release);
    h.read.set_fn(move |_, _, _| {
        {
            let (lock, cvar) = &*e_clone;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let (lock, cvar) = &*r_clone;
        let guard = lock.lock().unwrap();
        drop(cvar.wait_while(guard, |go| !*go).unwrap());
        Ok(Request::default())
    });
    h.bot.on_message(&message("hello", NEW));
    {
        let (lock, cvar) = &*entered;
        let guard = lock.lock().unwrap();
        drop(cvar.wait_while(guard, |v| !*v).unwrap());
    }
    // Household A is busy, but Household B's /basket succeeds immediately.
    h.bot.on_message(&message("/basket", NEW));
    h.said("An order is in progress", NEW);
    h.bot.on_message(&message("/basket", ADMIN));
    h.said("The basket is empty.", ADMIN);
    {
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    h.bot.wait_idle();

    // Expired picking entries are swept during health().
    let mut old_pick = Picking::new(NEW, &hh.id);
    old_pick.started -= (PICK_WAIT_SECS + 10) as f64;
    h.bot.with_picking(|p| {
        p.insert("expired1".to_string(), old_pick);
    });
    h.bot.health();
    assert!(h.bot.with_picking(|p| p.is_empty()));
}

#[test]
fn combined_basket_and_incoming_qty_triggers_unusual_without_double_counting() {
    let h = Harness::new();
    let hh = h.connect_shop();
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(6))]);

    h.read.set_request(Request {
        add: vec![("bread".into(), Qty::Packs(6))],
        ..Default::default()
    });
    h.bot.on_message(&message("6 bread", NEW));
    h.press("❓ bread ×12? That's a lot for a first order.", "Yes, ×12");
    h.sent("⏳ I'll order this", NEW, "Total ₹720");
    h.bot.wait_idle();
    assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(12))]);
}

#[test]
fn remove_checks_membership_and_group_hold_pauses_when_initiator_leaves() {
    let h = Harness::with_durations(
        Duration::from_millis(120),
        Duration::from_secs(60),
        Duration::from_secs(PICK_WAIT_SECS),
    );
    let hh = h.connect_shop();
    let code = h.bot.accounts().invite(&hh.id);
    h.bot.accounts().join(7, "Ravi", &code);

    // Owner of another household cannot strip buttons off hh's /members message.
    let session_b = h.cfg.data_dir.join("other_owner.json");
    fs::write(&session_b, "{}").unwrap();
    let addr = addr_home();
    let _other = h
        .bot
        .accounts()
        .connect(ADMIN, "Meera", &addr.id, &addr.to_string(), &session_b);
    h.bot.on_button(&json!({
        "id": "q",
        "from": {"id": ADMIN},
        "data": "remove:7",
        "message": {"chat": {"id": -5}, "message_id": 99},
    }));
    assert!(!h.tg.unbuttoned().contains(&(-5, 99)));
    assert_eq!(h.bot.accounts().household_of(7).unwrap().id, hh.id);

    // Hold initiated in a group chat by member 7 pauses when 7 leaves before expiry.
    h.bot.on_message(&group_message("2 bread", 7, -5));
    h.said("⏳ I'll order this", -5);
    h.bot.wait_idle();
    h.bot.accounts().leave(7, &hh.id);
    assert_eq!(
        h.said("⏸ The waiting order wasn't placed, since Ravi left", NEW)
            .buttons,
        Some(order_now(&hh))
    );
    assert!(placed(&hh).is_empty());
}

#[test]
fn skipping_unusual_change_never_places_and_change_now_with_ordering_off_offers_button() {
    for place_orders in [false, true] {
        let h = Harness::new();
        let hh = h.connect_shop();
        h.bot.accounts().update(
            &hh.id,
            HouseholdUpdate {
                place_orders: Some(place_orders),
                ..Default::default()
            },
        );
        hh.ledger().set_basket(&[("bread".into(), Qty::Packs(2))]);
        h.read.set_request(Request {
            change: vec![("bread".into(), Qty::Packs(30))],
            ..Default::default()
        });
        h.bot.on_message(&message("make it 30 bread", NEW));
        h.press("❓ bread ×30? That's a lot for a first order.", "Skip");
        h.sent("🧺 Your basket", NEW, "Bread ×2");
        h.bot.wait_idle();
        assert_eq!(h.shop.state.lock().unwrap().opened, 0);
        assert!(placed(&hh).is_empty());
        assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(2))]);
    }

    // "make it 30 bread now" with /ordering off downgrades to hold and shows Ordering is off + button.
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.accounts().update(
        &hh.id,
        HouseholdUpdate {
            place_orders: Some(false),
            ..Default::default()
        },
    );
    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(2))]);
    h.read.set_request(Request {
        change: vec![("bread".into(), Qty::Packs(30))],
        now: true,
        ..Default::default()
    });
    h.bot.on_message(&message("make it 30 bread now", NEW));
    h.press("❓ bread ×30? That's a lot for a first order.", "Yes, ×30");
    let msg = h.sent("🧺 Your basket", NEW, "Ordering is off");
    h.bot.wait_idle();
    assert!(msg.contains("Bread ×30"));
    assert!(hh.ledger().offer().is_some());
    assert_eq!(h.shop.state.lock().unwrap().opened, 0);
    assert!(placed(&hh).is_empty());
}

#[test]
fn leaving_last_member_with_active_hold_does_not_resurrect_household_dir() {
    let h = Harness::new();
    let hh = h.connect_shop();
    h.bot.on_message(&message("2 bread", NEW));
    h.said("⏳ I'll order this", NEW);
    h.bot.wait_idle();
    assert!(h.bot.has_hold(&hh.id));
    assert!(hh.dir.exists());

    h.bot.on_message(&message("/leave yes", NEW));
    h.said("You no longer order with that account.", NEW);
    h.bot.wait_idle();
    assert!(!h.bot.has_hold(&hh.id));
    assert!(!hh.dir.exists());
    assert!(
        store::read_map(h.bot.saved_path())["hold_by"]
            .as_object()
            .unwrap()
            .get(&hh.id)
            .is_none()
    );
}

#[test]
fn unapproved_short_ttl_id_does_not_evict_six_hour_welcome_cooldown() {
    let h = Harness::new();
    // Unapproved user triggers 6h welcome cooldown.
    h.bot.on_message(&message("hi", 77));
    let count_welcomes = || {
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == 77 && m.text.starts_with("👋 Hi "))
            .count()
    };
    let count_ids = || {
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == 77 && m.text == "Your Telegram id is 77.")
            .count()
    };
    assert_eq!(count_welcomes(), 1);

    // Advance 61s and send /id (60s TTL); must NOT evict the 6h welcome entry.
    h.bot.age_unapproved_replies(ChronoDuration::seconds(61));
    h.bot.on_message(&message("/id", 77));
    assert_eq!(count_ids(), 1);

    // Another message must still be throttled by the 6h welcome cooldown.
    h.bot.on_message(&message("hi again", 77));
    assert_eq!(count_welcomes(), 1);

    // Advance another 61s: /id expires and replies again, while welcome is still throttled.
    h.bot.age_unapproved_replies(ChronoDuration::seconds(61));
    h.bot.on_message(&message("/id", 77));
    h.bot.on_message(&message("hi a third time", 77));
    assert_eq!(count_ids(), 2);
    assert_eq!(count_welcomes(), 1);

    // Advance past 6h: welcome cooldown expires and replies again.
    h.bot.age_unapproved_replies(ChronoDuration::hours(6));
    h.bot.on_message(&message("hi after 6h", 77));
    assert_eq!(count_welcomes(), 2);
}

#[test]
fn duplicate_valid_invite_join_is_deduplicated_while_worker_busy() {
    let h = Harness::new();
    let hh = h.connect_shop();
    let code = h.bot.accounts().invite(&hh.id);

    let pause = h.pause_worker();
    for _ in 0..4 {
        h.bot.on_message(&message(&format!("/start {code}"), 88));
    }
    // 1 paused custom blocker + 1 deduplicated Job::Join (not 4).
    assert_eq!(h.bot.unfinished_tasks(), 2);

    pause.resume();
    h.sent("🎉 Welcome! You now order with", 88, "");
    h.bot.wait_idle();

    let welcomes: Vec<_> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == 88 && m.text.starts_with("🎉 Welcome!"))
            .collect();
    let expired: Vec<_> =
        h.tg.sent()
            .into_iter()
            .filter(|m| m.chat_id == 88 && m.text.contains("expired or was used"))
            .collect();
    assert_eq!(welcomes.len(), 1);
    assert!(
        expired.is_empty(),
        "unexpected expired replies: {expired:?}"
    );
    assert_eq!(h.bot.accounts().household_of(88).unwrap().id, hh.id);
}
