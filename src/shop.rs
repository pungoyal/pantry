//! Zepto through its official MCP server.
//! Sign-in is its OAuth page's own two calls: phone, then the texted code.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fs4::FileExt;
use indexmap::IndexMap;
use regex::{Regex, bytes::Regex as BytesRegex};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::{Url, form_urlencoded};

use crate::catalog::Product;
use crate::fmt::{fmt_g, rupees_from_paise};
use crate::http::{HttpClient, HttpMethod, HttpRequest, HttpResponse, UreqHttpClient};
use crate::store;

pub const SITE: &str = "https://www.zepto.com";
pub const MCP: &str = "https://mcp.zepto.co.in/mcp";
pub const RESOURCE: &str = "https://mcp.zepto.co.in";
pub const AUTH: &str = "https://auth.zepto.co.in";
pub const REDIRECT: &str = "http://localhost/callback";
pub const SCOPES: &str = "tools:read tools:write dev.ucp.shopping.cart:manage dev.ucp.shopping.catalog.search:read dev.ucp.shopping.catalog.lookup:read dev.ucp.common.location.search:read dev.ucp.common.location.lookup:read dev.ucp.shopping.order:manage dev.ucp.shopping.checkout:manage";
pub const TIMEOUT_SECS: u64 = 60;
pub const RENEW_SECS: f64 = 3.0 * 86400.0;
pub const DEVICE: &str = "pantry";
pub const NOT_CONNECTED: &str =
    "this account is not connected to the shop; its owner can /setup again";
pub const LOGIN_EXPIRED: &str = "the shop login has expired; the account's owner can /setup again";
pub const NOT_ANSWERING: &str = "the shop is not answering; try again in a minute";

const DEFAULT_TOKEN_TTL_SECS: f64 = 7.0 * 86400.0;
const CONFIRM_DELAY: Duration = Duration::from_secs(5);
const ADDRESSED: &[&str] = &[
    "select_saved_address",
    "create_order",
    "create_wallet_order",
];

static PACK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^1 (?:pack|pc|unit) \((.+)\)$").expect("valid pack regex"));
static SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-z0-9]+").expect("valid slug regex"));
static SESSION_ID_RE: LazyLock<BytesRegex> =
    LazyLock::new(|| BytesRegex::new(r#""sessionId":"([^"]+)""#).expect("valid sessionId regex"));

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{text}")]
pub struct ShopError {
    pub text: String,
    pub logged: String,
}

impl ShopError {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            logged: text.clone(),
            text,
        }
    }

    pub fn with_logged(text: impl Into<String>, logged: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            logged: logged.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    pub address_id: String,
    pub budget: f64,
}

impl Rules {
    pub fn over(&self, total: f64) -> Option<String> {
        if total > self.budget {
            Some(format!(
                "₹{} is more than what is left of today's limit (₹{})",
                fmt_g(total),
                fmt_g(self.budget)
            ))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub id: String,
    pub label: String,
    pub line: String,
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.label, self.line)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cart {
    pub total: Option<f64>,
    pub item_total: f64,
    pub problems: Vec<String>,
    pub cod: bool,
    pub prices: IndexMap<Product, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stock {
    Available(i64),
    Unavailable(String),
}

pub trait ShopLogin: Send {
    fn request_otp(&mut self, phone: &str) -> Result<(), ShopError>;
    fn enter_otp(&mut self, code: &str) -> Result<Value, ShopError>;
}

pub trait LoginFactory: Send + Sync {
    fn create(&self) -> Box<dyn ShopLogin>;
}

pub trait ShopSession: Send {
    fn addresses(&mut self) -> Result<Vec<Address>, ShopError>;
    fn deliver_to(&mut self, address_id: &str) -> Result<Address, ShopError>;
    fn search(&mut self, query: &str, limit: usize) -> Result<Vec<Product>, ShopError>;
    fn stock(&mut self, product: &Product) -> Result<Stock, ShopError>;
    fn price(&self, product: &Product) -> String;
    fn fill(&mut self, items: &IndexMap<Product, i64>) -> Result<(), ShopError>;
    fn review(
        &mut self,
        expected: &IndexMap<Product, i64>,
        rules: &Rules,
    ) -> Result<Cart, ShopError>;
    fn place(&mut self, rules: &Rules, cod: bool) -> Result<Option<String>, ShopError>;
    fn confirm(&mut self, placed: Option<&str>) -> bool;
    fn past_orders(&mut self, limit: usize, detail_limit: usize) -> Vec<(Product, i64)>;
}

pub trait ShopFactory: Send + Sync {
    fn open(&self, login_file: &Path) -> Result<Box<dyn ShopSession>, ShopError>;
}

fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn random_urlsafe(nbytes: usize) -> String {
    let mut buf = vec![0u8; nbytes];
    rand::fill(&mut buf[..]);
    URL_SAFE_NO_PAD.encode(&buf)
}

fn is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn value_to_str(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn first_truthy<'a>(candidates: &[Option<&'a Value>]) -> Option<&'a Value> {
    candidates.iter().flatten().copied().find(|v| is_truthy(v))
}

fn first_truthy_str(candidates: &[Option<&Value>]) -> String {
    first_truthy(candidates)
        .map(value_to_str)
        .unwrap_or_default()
}

fn has_tokens(val: &Value) -> bool {
    val.as_object()
        .is_some_and(|m| m.contains_key("access_token") && m.contains_key("refresh_token"))
}

fn clean_size(pack: Option<&str>) -> String {
    let trimmed = pack.unwrap_or("").trim();
    if let Some(caps) = PACK_RE.captures(trimmed) {
        caps[1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn product_url(name: &str, variant: &str) -> String {
    let lowered = name.to_lowercase();
    let replaced = SLUG_RE.replace_all(&lowered, "-");
    let slug = replaced.trim_matches('-');
    let slug = if slug.is_empty() { "item" } else { slug };
    format!("{SITE}/pn/{slug}/pvid/{variant}")
}

fn order_items(order: &Value) -> &[Value] {
    for key in ["items", "products", "orderItems", "lineItems"] {
        if let Some(val) = order.get(key)
            && is_truthy(val)
        {
            return val.as_array().map(Vec::as_slice).unwrap_or(&[]);
        }
    }
    &[]
}

fn past_product(item: &Value) -> Option<Product> {
    let pv = item.get("productVariant").filter(|v| v.is_object());
    let prod = item.get("product").filter(|v| v.is_object());
    let variant = first_truthy_str(&[
        item.get("productVariantId"),
        item.get("variantId"),
        pv.and_then(|v| v.get("id")),
    ]);
    let variant = variant.trim();
    let name = first_truthy_str(&[
        item.get("name"),
        item.get("productName"),
        prod.and_then(|v| v.get("name")),
        pv.and_then(|v| v.get("name")),
    ]);
    let name = name.trim();
    if variant.is_empty() || name.is_empty() {
        return None;
    }

    let size_raw = first_truthy_str(&[
        item.get("packSize"),
        item.get("formattedPacksize"),
        item.get("size"),
        pv.and_then(|v| v.get("formattedPacksize")),
        pv.and_then(|v| v.get("packSize")),
    ]);
    let size = clean_size(Some(&size_raw));

    let price_int = first_truthy(&[
        item.get("sellingPrice"),
        item.get("price"),
        pv.and_then(|v| v.get("sellingPrice")),
    ])
    .and_then(Value::as_i64);
    let mrp_int =
        first_truthy(&[item.get("mrp"), pv.and_then(|v| v.get("mrp"))]).and_then(Value::as_i64);
    let price = match price_int {
        Some(p) if p > 0 => rupees_from_paise(p),
        _ => String::new(),
    };
    let mrp = match (mrp_int, price_int) {
        (Some(m), Some(p)) if m > p => rupees_from_paise(m),
        _ => String::new(),
    };

    let image = first_truthy_str(&[
        item.get("imageUrl"),
        item.get("image"),
        pv.and_then(|v| v.get("imageUrl")),
    ])
    .replace("f-auto", "f-jpg");

    let family = first_truthy_str(&[
        item.get("productId"),
        prod.and_then(|v| v.get("id")),
        pv.and_then(|v| v.get("productId")),
    ]);

    Some(Product {
        name: name.to_string(),
        size,
        url: product_url(name, variant),
        price,
        image,
        mrp,
        family,
    })
}

fn is_cancelled(order: &Value) -> bool {
    let status =
        first_truthy_str(&[order.get("formattedStatus"), order.get("status")]).to_ascii_uppercase();
    status.contains("CANCEL") || status.contains("FAIL")
}

fn host_of(url: &str) -> String {
    Url::parse(url)
        .ok()
        .map(|u| match (u.host_str(), u.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default()
}

fn send_request(
    http: &dyn HttpClient,
    url: &str,
    body: Option<Vec<u8>>,
    headers: Vec<(String, String)>,
) -> Result<HttpResponse, ShopError> {
    let method = if body.is_some() {
        HttpMethod::Post
    } else {
        HttpMethod::Get
    };
    let req = HttpRequest {
        method,
        url: url.to_string(),
        headers,
        body,
        timeout: Duration::from_secs(TIMEOUT_SECS),
    };
    http.send(req).map_err(|e| {
        tracing::info!(host = %host_of(url), error = %e.kind, "shop unreachable");
        ShopError::new(NOT_ANSWERING)
    })
}

fn request_json_get(http: &dyn HttpClient, url: &str) -> Result<(u16, Value), ShopError> {
    let resp = send_request(http, url, None, Vec::new())?;
    let parsed = parse_json_or_empty(&resp.body);
    Ok((resp.status, parsed))
}

fn request_json_post(
    http: &dyn HttpClient,
    url: &str,
    data: &Value,
) -> Result<(u16, Value), ShopError> {
    let body = serde_json::to_vec(data).expect("Value serialization cannot fail");
    let headers = vec![("content-type".to_string(), "application/json".to_string())];
    let resp = send_request(http, url, Some(body), headers)?;
    let parsed = parse_json_or_empty(&resp.body);
    Ok((resp.status, parsed))
}

fn request_form_post(
    http: &dyn HttpClient,
    url: &str,
    pairs: &[(&str, &str)],
) -> Result<(u16, Value), ShopError> {
    let encoded: String = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter().copied())
        .finish();
    let headers = vec![(
        "content-type".to_string(),
        "application/x-www-form-urlencoded".to_string(),
    )];
    let resp = send_request(http, url, Some(encoded.into_bytes()), headers)?;
    let parsed = parse_json_or_empty(&resp.body);
    Ok((resp.status, parsed))
}

fn parse_json_or_empty(raw: &[u8]) -> Value {
    if raw.is_empty() {
        return json!({});
    }
    serde_json::from_slice(raw).unwrap_or_else(|_| json!({}))
}

fn extract_tokens(reply: &Value, client_id: &str) -> Value {
    let expires_in = reply
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|&v| v != 0.0)
        .unwrap_or(DEFAULT_TOKEN_TTL_SECS);
    json!({
        "client_id": client_id,
        "access_token": reply.get("access_token").cloned().unwrap_or(Value::Null),
        "refresh_token": reply.get("refresh_token").cloned().unwrap_or(Value::Null),
        "expires_at": now_epoch_secs() + expires_in,
    })
}

fn check_problems(bill: &Value, expected: &IndexMap<Product, i64>, rules: &Rules) -> Vec<String> {
    if !bill.get("isPreview").is_some_and(is_truthy) {
        return vec!["the shop did not show the bill".to_string()];
    }
    let mut problems = Vec::new();
    if !bill.get("deliverable").is_some_and(is_truthy) {
        problems.push("the shop can't deliver there right now".to_string());
    }
    let addr_id = bill
        .get("deliveryAddress")
        .and_then(|a| a.get("id"))
        .and_then(Value::as_str);
    if addr_id != Some(rules.address_id.as_str()) {
        problems.push("the bill is not for your saved address (/settings)".to_string());
    }

    let mut rows: HashMap<Option<String>, Option<i64>> = HashMap::new();
    if let Some(items) = bill.get("items").and_then(Value::as_array) {
        for item in items {
            let vid = item
                .get("productVariantId")
                .and_then(Value::as_str)
                .map(str::to_string);
            let qty = item.get("quantity").and_then(Value::as_i64);
            rows.insert(vid, qty);
        }
    }

    for (product, &want) in expected {
        match rows.remove(&Some(product.variant().to_string())).flatten() {
            None => problems.push(format!("{} did not make it into the cart", product.name)),
            Some(got) if got != want => problems.push(format!(
                "{}: {} in the cart, expected {}",
                product.name, got, want
            )),
            Some(_) => {}
        }
    }
    for _ in 0..rows.len() {
        problems.push("an item the bot did not add is in the cart".to_string());
    }
    problems
}

fn parse_query_non_empty(redirect: &str) -> HashMap<String, Vec<String>> {
    let query = redirect
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q))
        .unwrap_or("");
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in form_urlencoded::parse(query.as_bytes()) {
        if !v.is_empty() {
            map.entry(k.into_owned()).or_default().push(v.into_owned());
        }
    }
    map
}

/// Without a login: the MCP server's public metadata.
pub fn reachable(http: &dyn HttpClient) -> bool {
    let url = format!("{RESOURCE}/.well-known/oauth-protected-resource");
    matches!(request_json_get(http, &url), Ok((200, _)))
}

pub struct ZeptoLogin {
    http: Arc<dyn HttpClient>,
    verifier: String,
    state: String,
    client_id: String,
    session: String,
    phone: String,
}

impl ZeptoLogin {
    pub fn new(http: Arc<dyn HttpClient>) -> Self {
        Self {
            http,
            verifier: random_urlsafe(48),
            state: random_urlsafe(8),
            client_id: String::new(),
            session: String::new(),
            phone: String::new(),
        }
    }
}

impl ShopLogin for ZeptoLogin {
    fn request_otp(&mut self, phone: &str) -> Result<(), ShopError> {
        let (status, client) = request_json_post(
            self.http.as_ref(),
            &format!("{AUTH}/register"),
            &json!({
                "client_name": "pantry",
                "redirect_uris": [REDIRECT],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
            }),
        )?;
        let client_id = client
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(client_id) = client_id.filter(|_| status < 300) else {
            tracing::info!(step = "register", status = status, "sign-in refused");
            return Err(ShopError::new(
                "the shop's sign-in is not working right now; try again later",
            ));
        };
        self.client_id = client_id.to_string();

        let digest = Sha256::digest(self.verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(digest);
        let query: String = form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("response_type", "code"),
                ("client_id", self.client_id.as_str()),
                ("redirect_uri", REDIRECT),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("state", self.state.as_str()),
                ("resource", RESOURCE),
                ("scope", SCOPES),
            ])
            .finish();
        let resp = send_request(
            self.http.as_ref(),
            &format!("{AUTH}/authorize?{query}"),
            None,
            Vec::new(),
        )?;
        let session = SESSION_ID_RE
            .captures(&resp.body)
            .and_then(|c| c.get(1))
            .and_then(|m| std::str::from_utf8(m.as_bytes()).ok());
        let Some(session) = session else {
            tracing::info!(step = "authorize", status = resp.status, "sign-in refused");
            return Err(ShopError::new(
                "the shop's sign-in page changed; the bot needs an update",
            ));
        };
        self.session = session.to_string();
        self.phone = phone.to_string();

        let (status, _) = request_json_post(
            self.http.as_ref(),
            &format!("{AUTH}/api/send-otp"),
            &json!({
                "mobileNumber": phone,
                "countryCode": "+91",
            }),
        )?;
        if status >= 300 {
            tracing::info!(step = "send-otp", status = status, "sign-in refused");
            return Err(ShopError::new(
                "the shop did not send a code; is the number right?",
            ));
        }
        Ok(())
    }

    fn enter_otp(&mut self, code: &str) -> Result<Value, ShopError> {
        let (status, reply) = request_json_post(
            self.http.as_ref(),
            &format!("{AUTH}/api/login"),
            &json!({
                "mobileNumber": self.phone,
                "countryCode": "+91",
                "otpToken": code,
                "sessionId": self.session,
                "clientId": self.client_id,
                "resource": RESOURCE,
                "state": self.state,
            }),
        )?;
        let redirect = reply.get("redirect").and_then(Value::as_str).unwrap_or("");
        let query = parse_query_non_empty(redirect);
        let state_ok = query
            .get("state")
            .is_some_and(|vals| vals.len() == 1 && vals[0] == self.state);
        let auth_code = query.get("code").and_then(|vals| vals.first());
        let Some(auth_code) = auth_code.filter(|_| status < 300 && state_ok) else {
            tracing::info!(step = "login", status = status, "sign-in refused");
            return Err(ShopError::new("the shop did not accept that code"));
        };

        let (status, reply) = request_form_post(
            self.http.as_ref(),
            &format!("{AUTH}/token"),
            &[
                ("grant_type", "authorization_code"),
                ("client_id", self.client_id.as_str()),
                ("redirect_uri", REDIRECT),
                ("code_verifier", self.verifier.as_str()),
                ("resource", RESOURCE),
                ("code", auth_code.as_str()),
            ],
        )?;
        if status >= 300 || !has_tokens(&reply) {
            tracing::info!(step = "token", status = status, "sign-in refused");
            return Err(ShopError::new(
                "the shop did not finish the sign-in; try again",
            ));
        }
        Ok(extract_tokens(&reply, &self.client_id))
    }
}

pub struct ZeptoLoginFactory {
    http: Arc<dyn HttpClient>,
}

impl ZeptoLoginFactory {
    pub fn new(http: Arc<dyn HttpClient>) -> Self {
        Self { http }
    }

    pub fn default_client() -> Self {
        Self::new(Arc::new(UreqHttpClient::new()))
    }
}

impl LoginFactory for ZeptoLoginFactory {
    fn create(&self) -> Box<dyn ShopLogin> {
        Box::new(ZeptoLogin::new(self.http.clone()))
    }
}

struct FileLockGuard(File);

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

/// One MCP session on one account. `login_file` holds its tokens; renewals are written back.
pub struct ZeptoSession {
    login_file: PathBuf,
    http: Arc<dyn HttpClient>,
    confirm_delay: Duration,
    login: Value,
    sid: Option<String>,
    spid: HashMap<String, String>,
    prices: HashMap<String, String>,
    n: u64,
}

impl ZeptoSession {
    pub fn open(
        login_file: impl Into<PathBuf>,
        http: Arc<dyn HttpClient>,
    ) -> Result<Self, ShopError> {
        Self::open_with_confirm_delay(login_file, http, CONFIRM_DELAY)
    }

    pub fn open_with_confirm_delay(
        login_file: impl Into<PathBuf>,
        http: Arc<dyn HttpClient>,
        confirm_delay: Duration,
    ) -> Result<Self, ShopError> {
        let login_file = login_file.into();
        let login = Value::Object(store::read_map(&login_file));
        if !login
            .as_object()
            .is_some_and(|m| m.contains_key("refresh_token"))
        {
            return Err(ShopError::new(NOT_CONNECTED));
        }

        let mut session = Self {
            login_file,
            http,
            confirm_delay,
            login,
            sid: None,
            spid: HashMap::new(),
            prices: HashMap::new(),
            n: 0,
        };

        let expires_at = session
            .login
            .get("expires_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if expires_at - now_epoch_secs() < RENEW_SECS {
            session.renew()?;
        }

        session.rpc(
            "initialize",
            Some(json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "pantry", "version": "1"},
            })),
            false,
        )?;
        session.rpc("notifications/initialized", None, false)?;
        Ok(session)
    }

    /// Locked across processes (`check` runs beside the bot): a refresh token works once.
    fn renew(&mut self) -> Result<(), ShopError> {
        let lock_path = self.login_file.with_extension("lock");
        let lock_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| {
                tracing::info!(error = %e, "login lock failed");
                ShopError::new(NOT_ANSWERING)
            })?;
        FileExt::lock(&lock_file).map_err(|e| {
            tracing::info!(error = %e, "login lock failed");
            ShopError::new(NOT_ANSWERING)
        })?;
        let _guard = FileLockGuard(lock_file);

        let saved = Value::Object(store::read_map(&self.login_file));
        if has_tokens(&saved) && saved.get("refresh_token") != self.login.get("refresh_token") {
            self.login = saved;
            return Ok(());
        }
        self.renew_now()
    }

    fn renew_now(&mut self) -> Result<(), ShopError> {
        let client_id = self
            .login
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let refresh_token = self
            .login
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (status, reply) = request_form_post(
            self.http.as_ref(),
            &format!("{AUTH}/token"),
            &[
                ("grant_type", "refresh_token"),
                ("client_id", client_id.as_str()),
                ("refresh_token", refresh_token),
                ("resource", RESOURCE),
            ],
        )?;
        if status >= 300 || !has_tokens(&reply) {
            tracing::info!(status = status, "login not renewed");
            return Err(ShopError::new(if status == 400 || status == 401 {
                LOGIN_EXPIRED
            } else {
                NOT_ANSWERING
            }));
        }
        self.login = extract_tokens(&reply, &client_id);
        // The old refresh token no longer works; persist immediately.
        if let Err(e) = store::write(&self.login_file, &self.login) {
            tracing::warn!(error = %e, "failed to save renewed login");
        }
        tracing::info!("login renewed");
        Ok(())
    }

    fn rpc(
        &mut self,
        method: &str,
        params: Option<Value>,
        renewed: bool,
    ) -> Result<Value, ShopError> {
        self.n += 1;
        let params_val = params.unwrap_or_else(|| json!({}));
        let mut body = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params_val.clone(),
        });
        if !method.starts_with("notifications/") {
            body["id"] = json!(self.n);
        }

        let access_token = self
            .login
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            (
                "accept".to_string(),
                "application/json, text/event-stream".to_string(),
            ),
            (
                "authorization".to_string(),
                format!("Bearer {access_token}"),
            ),
        ];
        if let Some(sid) = &self.sid {
            headers.push(("mcp-session-id".to_string(), sid.clone()));
        }

        let raw_body = serde_json::to_vec(&body).expect("JSON-RPC body serialization cannot fail");
        let resp = send_request(self.http.as_ref(), MCP, Some(raw_body), headers)?;
        if resp.status == 401 && !renewed {
            self.renew()?;
            return self.rpc(method, Some(params_val), true);
        }
        if resp.status >= 300 {
            tracing::info!(method = method, status = resp.status, "shop refused");
            return Err(ShopError::new(if resp.status == 401 {
                LOGIN_EXPIRED
            } else {
                NOT_ANSWERING
            }));
        }

        if let Some(sid) = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("mcp-session-id"))
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
        {
            self.sid = Some(sid.to_string());
        }

        let mut text = std::str::from_utf8(&resp.body).map_err(|_| {
            tracing::info!(method = method, "shop reply unreadable");
            ShopError::new(NOT_ANSWERING)
        })?;
        if text.contains("data:")
            && !text.trim_start().starts_with('{')
            && let Some(last_data) = text
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .next_back()
        {
            text = last_data;
        }
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_str(text).map_err(|_| {
            tracing::info!(method = method, "shop reply unreadable");
            ShopError::new(NOT_ANSWERING)
        })
    }

    /// Calls an MCP tool and returns its structured content.
    /// A refusal raises `ShopError` with the shop's words, or returns `Ok(None)` when `quiet` is true.
    pub fn tool(
        &mut self,
        name: &str,
        quiet: bool,
        args: Value,
    ) -> Result<Option<Value>, ShopError> {
        let reply = self.rpc(
            "tools/call",
            Some(json!({
                "name": name,
                "arguments": args,
            })),
            false,
        )?;
        let result = reply.get("result").filter(|v| v.is_object());
        let has_error = reply.as_object().is_some_and(|m| m.contains_key("error"))
            || result.and_then(|r| r.get("isError")).is_some_and(is_truthy);
        if has_error {
            let content_text = result
                .and_then(|r| r.get("content"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|c| c.get("text").and_then(Value::as_str).unwrap_or(""))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            let raw_said = if !content_text.is_empty() {
                content_text
            } else {
                reply
                    .get("error")
                    .map(|e| match e {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_else(|| "None".to_string())
            };
            let first_line = raw_said
                .strip_prefix("Error:")
                .unwrap_or(&raw_said)
                .trim()
                .split('\n')
                .next()
                .unwrap_or("");
            let said: String = first_line.chars().take(200).collect();

            if ADDRESSED.contains(&name) {
                tracing::info!(tool = name, "tool refused");
            } else {
                tracing::info!(tool = name, said = %said, "tool refused");
            }
            if quiet {
                return Ok(None);
            }
            return Err(ShopError::with_logged(
                format!("the shop said: {said}"),
                format!("{name} refused"),
            ));
        }

        let structured = result
            .and_then(|r| r.get("structuredContent"))
            .filter(|v| is_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!({}));
        Ok(Some(structured))
    }
}

impl ShopSession for ZeptoSession {
    fn addresses(&mut self) -> Result<Vec<Address>, ShopError> {
        let reply = self
            .tool("list_saved_addresses", false, json!({}))?
            .unwrap_or_else(|| json!({}));
        let found = reply
            .get("addresses")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        Ok(found
            .iter()
            .map(|a| Address {
                id: a
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                label: a
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                line: a
                    .get("addressLine")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
            .collect())
    }

    fn deliver_to(&mut self, address_id: &str) -> Result<Address, ShopError> {
        if address_id.is_empty() {
            return Err(ShopError::new(NOT_CONNECTED));
        }
        let a = self
            .tool(
                "select_saved_address",
                false,
                json!({"addressId": address_id}),
            )?
            .unwrap_or_else(|| json!({}));
        let got = a.get("address").filter(|v| v.is_object());
        let ok = a.get("success").is_some_and(is_truthy)
            && got.and_then(|g| g.get("id")).and_then(Value::as_str) == Some(address_id);
        if !ok {
            return Err(ShopError::new(
                "the shop would not deliver to the saved address; its owner can /setup again",
            ));
        }
        Ok(Address {
            id: address_id.to_string(),
            label: got
                .and_then(|g| g.get("label"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            line: got
                .and_then(|g| g.get("addressLine"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
    }

    fn search(&mut self, query: &str, limit: usize) -> Result<Vec<Product>, ShopError> {
        let reply = self
            .tool("search_products", false, json!({"query": query}))?
            .unwrap_or_else(|| json!({}));
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        let products = reply
            .get("products")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for p in products {
            if p.get("isAd").is_some_and(is_truthy)
                || !p.get("availableQuantity").is_some_and(is_truthy)
                || !p.get("storeProductId").is_some_and(is_truthy)
            {
                continue;
            }
            let name = p.get("name").and_then(Value::as_str).unwrap_or_default();
            let variant = p
                .get("productVariantId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let spid = value_to_str(p.get("storeProductId").unwrap_or(&Value::Null));
            let price_int = p.get("price").and_then(Value::as_i64).filter(|&v| v != 0);
            let mrp_int = p.get("mrp").and_then(Value::as_i64).filter(|&v| v != 0);
            let price = price_int.map(rupees_from_paise).unwrap_or_default();
            let mrp = match (price_int, mrp_int) {
                (Some(pr), Some(m)) if m > pr => rupees_from_paise(m),
                _ => String::new(),
            };
            // Telegram cannot render the shop's AVIF; request JPEG instead.
            let image = p
                .get("imageUrl")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .replace("f-auto", "f-jpg");
            let family = first_truthy_str(&[p.get("productId")]);

            found.push(Product {
                name: name.to_string(),
                size: clean_size(p.get("packSize").and_then(Value::as_str)),
                url: product_url(name, variant),
                price,
                image,
                mrp,
                family,
            });
            self.spid.insert(variant.to_string(), spid);
            if found.len() == limit {
                break;
            }
        }
        Ok(found)
    }

    fn stock(&mut self, product: &Product) -> Result<Stock, ShopError> {
        let p = self.tool(
            "get_product_details",
            true,
            json!({"product_variant_id": product.variant()}),
        )?;
        let Some(p) = p.filter(is_truthy) else {
            return Ok(Stock::Unavailable(
                "the shop no longer sells this".to_string(),
            ));
        };
        if !p.get("storeProductId").is_some_and(is_truthy) {
            return Ok(Stock::Unavailable(
                "the shop no longer sells this".to_string(),
            ));
        }
        if !p.get("isActive").is_some_and(is_truthy) || !p.get("isInStock").is_some_and(is_truthy) {
            return Ok(Stock::Unavailable("out of stock".to_string()));
        }

        let variant = product.variant().to_string();
        let spid = value_to_str(p.get("storeProductId").unwrap_or(&Value::Null));
        self.spid.insert(variant.clone(), spid);
        if let Some(selling_price) = p
            .get("sellingPrice")
            .and_then(Value::as_i64)
            .filter(|&v| v != 0)
        {
            self.prices
                .insert(variant, rupees_from_paise(selling_price));
        }

        let available = p
            .get("availableQuantity")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let max_allowed = p
            .get("maxAllowedQuantity")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let limit = available.min(max_allowed).max(0);
        if limit == 0 {
            Ok(Stock::Unavailable("out of stock".to_string()))
        } else {
            Ok(Stock::Available(limit))
        }
    }

    fn price(&self, product: &Product) -> String {
        self.prices
            .get(product.variant())
            .cloned()
            .unwrap_or_default()
    }

    fn fill(&mut self, items: &IndexMap<Product, i64>) -> Result<(), ShopError> {
        let cart: Vec<Value> = items
            .iter()
            .map(|(p, &q)| {
                let spid = self.spid.get(p.variant()).cloned().unwrap_or_default();
                json!({
                    "productVariantId": p.variant(),
                    "storeProductId": spid,
                    "quantity": q,
                })
            })
            .collect();
        self.tool(
            "update_cart",
            false,
            json!({
                "deviceId": DEVICE,
                "replaceCart": true,
                "cartItems": cart,
            }),
        )?;
        tracing::info!(items = items.len(), "cart filled");
        Ok(())
    }

    fn review(
        &mut self,
        expected: &IndexMap<Product, i64>,
        rules: &Rules,
    ) -> Result<Cart, ShopError> {
        let bill = self
            .tool(
                "create_order",
                false,
                json!({
                    "confirmOrder": false,
                    "userAddressId": rules.address_id,
                }),
            )?
            .unwrap_or_else(|| json!({}));

        let mut result = Cart {
            problems: check_problems(&bill, expected, rules),
            prices: expected
                .keys()
                .filter_map(|p| {
                    self.prices
                        .get(p.variant())
                        .map(|pr| (p.clone(), pr.clone()))
                })
                .collect(),
            // subTotal is at MRP.
            item_total: (bill.get("subTotal").and_then(Value::as_f64).unwrap_or(0.0)
                - bill.get("discount").and_then(Value::as_f64).unwrap_or(0.0))
                / 100.0,
            total: bill
                .get("toPayAmount")
                .and_then(Value::as_i64)
                .map(|v| v as f64 / 100.0),
            cod: true,
        };

        let wallet = self.tool(
            "create_wallet_order",
            true,
            json!({
                "confirmOrder": false,
                "userAddressId": rules.address_id,
            }),
        )?;
        let wallet_covers = wallet.as_ref().is_some_and(|w| {
            is_truthy(w)
                && w.get("isPreview").is_some_and(is_truthy)
                && w.get("toPayAmount").and_then(Value::as_i64) == Some(0)
        });
        result.cod = !wallet_covers;
        if !result.cod
            && let Some(w) = wallet.as_ref()
        {
            for p in check_problems(w, expected, rules) {
                if !result.problems.contains(&p) {
                    result.problems.push(p);
                }
            }
        }

        let item_count = bill
            .get("items")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let delivery_fee = bill.get("deliveryFee").and_then(Value::as_i64);
        tracing::info!(
            item_total = result.item_total,
            total = result.total,
            delivery_fee = delivery_fee,
            cod = result.cod,
            items = item_count,
            "bill read"
        );

        match result.total {
            None => result
                .problems
                .push("could not read the amount to pay".to_string()),
            Some(total) => {
                if let Some(over) = rules.over(total) {
                    result.problems.push(over);
                }
            }
        }
        Ok(result)
    }

    fn place(&mut self, rules: &Rules, cod: bool) -> Result<Option<String>, ShopError> {
        let tool_name = if cod {
            "create_order"
        } else {
            "create_wallet_order"
        };
        let reply = self
            .tool(
                tool_name,
                false,
                json!({
                    "confirmOrder": true,
                    "userAddressId": rules.address_id,
                }),
            )?
            .unwrap_or_else(|| json!({}));
        let summary = reply.get("summary").filter(|v| v.is_object());
        let success = reply.get("success").and_then(Value::as_bool);
        let status = summary
            .and_then(|s| s.get("status"))
            .and_then(Value::as_str);
        let payment = summary
            .and_then(|s| s.get("paymentMethod"))
            .and_then(Value::as_str);
        let wallet_used = summary
            .and_then(|s| s.get("walletBalanceUsed"))
            .and_then(Value::as_i64);
        let to_pay = summary
            .and_then(|s| s.get("toPayAmount"))
            .and_then(Value::as_i64);
        tracing::info!(
            success = success,
            status = status,
            payment = payment,
            wallet_used = wallet_used,
            to_pay = to_pay,
            "order reply"
        );
        Ok(summary
            .and_then(|s| s.get("orderId"))
            .and_then(|v| match v {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            }))
    }

    fn confirm(&mut self, placed: Option<&str>) -> bool {
        let Some(placed_id) = placed.filter(|s| !s.is_empty()) else {
            tracing::info!("no new order in the history");
            return false;
        };
        for attempt in 0..3 {
            if attempt > 0 && !self.confirm_delay.is_zero() {
                std::thread::sleep(self.confirm_delay);
            }
            let reply = match self.tool(
                "list_order_history",
                false,
                json!({"limit": 1, "pageNumber": 1}),
            ) {
                Ok(Some(v)) => v,
                Ok(None) | Err(_) => continue,
            };
            let first = reply
                .get("orders")
                .and_then(Value::as_array)
                .and_then(|a| a.first());
            if let Some(o) = first
                && o.get("id").and_then(Value::as_str) == Some(placed_id)
            {
                let status = o.get("formattedStatus").and_then(Value::as_str);
                let total = o.get("grandTotalAmount").and_then(Value::as_f64);
                tracing::info!(status = status, total = total, "order found");
                return true;
            }
        }
        tracing::info!("no new order in the history");
        false
    }

    fn past_orders(&mut self, limit: usize, detail_limit: usize) -> Vec<(Product, i64)> {
        let reply = match self.tool(
            "list_order_history",
            true,
            json!({"limit": limit, "pageNumber": 1}),
        ) {
            Ok(Some(v)) if is_truthy(&v) => v,
            Ok(_) => return Vec::new(),
            Err(e) => {
                tracing::warn!(error = %e.logged, "past orders skipped");
                return Vec::new();
            }
        };

        let orders: Vec<&Value> = reply
            .get("orders")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter(|o| !is_cancelled(o)).collect())
            .unwrap_or_default();

        let mut products: IndexMap<String, Product> = IndexMap::new();
        let mut counts: HashMap<String, i64> = HashMap::new();
        let mut recency: HashMap<String, usize> = HashMap::new();
        let mut details_ok = true;
        let mut details_fetched = 0usize;

        for (idx, order) in orders.iter().enumerate() {
            let mut items: Vec<Value> = order_items(order).to_vec();
            if items.is_empty()
                && details_ok
                && details_fetched < detail_limit
                && let Some(oid) = first_truthy(&[order.get("id"), order.get("orderId")])
            {
                details_fetched += 1;
                match self.tool("get_order_details", true, json!({"orderId": oid})) {
                    Ok(Some(detail)) => {
                        let from_detail = order_items(&detail);
                        if !from_detail.is_empty() {
                            items = from_detail.to_vec();
                        } else if let Some(inner) = detail.get("order") {
                            items = order_items(inner).to_vec();
                        }
                    }
                    Ok(None) => {
                        details_ok = false;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e.logged, "order details skipped");
                        details_ok = false;
                    }
                }
            }

            let mut seen: HashSet<String> = HashSet::new();
            for raw in &items {
                if !raw.is_object() {
                    continue;
                }
                let Some(p) = past_product(raw) else {
                    continue;
                };
                let vid = p.variant().to_string();
                if !seen.insert(vid.clone()) {
                    continue;
                }
                products.entry(vid.clone()).or_insert(p);
                recency.entry(vid.clone()).or_insert(idx);
                *counts.entry(vid).or_insert(0) += 1;
            }
        }

        let mut ranked: Vec<String> = products.keys().cloned().collect();
        ranked.sort_by_key(|v| (std::cmp::Reverse(counts[v]), recency[v]));
        tracing::info!(
            orders = orders.len(),
            variants = ranked.len(),
            "past orders read"
        );
        ranked
            .into_iter()
            .map(|v| {
                let count = counts[&v];
                let product = products.shift_remove(&v).expect("key exists in products");
                (product, count)
            })
            .collect()
    }
}

pub struct ZeptoFactory {
    http: Arc<dyn HttpClient>,
    confirm_delay: Duration,
}

impl ZeptoFactory {
    pub fn new(http: Arc<dyn HttpClient>) -> Self {
        Self {
            http,
            confirm_delay: CONFIRM_DELAY,
        }
    }

    pub fn with_confirm_delay(http: Arc<dyn HttpClient>, confirm_delay: Duration) -> Self {
        Self {
            http,
            confirm_delay,
        }
    }

    pub fn default_client() -> Self {
        Self::new(Arc::new(UreqHttpClient::new()))
    }
}

impl ShopFactory for ZeptoFactory {
    fn open(&self, login_file: &Path) -> Result<Box<dyn ShopSession>, ShopError> {
        Ok(Box::new(ZeptoSession::open_with_confirm_delay(
            login_file,
            self.http.clone(),
            self.confirm_delay,
        )?))
    }
}
