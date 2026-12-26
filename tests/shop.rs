use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use url::{Url, form_urlencoded};

use pantry::catalog::Product;
use pantry::http::{HttpClient, HttpError, HttpRequest, HttpResponse, MAX_API_BODY_BYTES};
use pantry::shop::{
    self, Address, Cart, NOT_ANSWERING, NOT_CONNECTED, REDIRECT, RESOURCE, Rules, ShopFactory,
    ShopLogin, ShopSession, Stock, ZeptoFactory, ZeptoLogin, ZeptoSession,
};
use pantry::store;

const HOME: &str = "addr-home";
const OTHER: &str = "addr-other";

fn milk() -> Product {
    Product {
        name: "Amul Taaza Toned Fresh Milk | Pouch".to_string(),
        size: "500 ml".to_string(),
        url: "https://shop.example/pn/milk/pvid/pv-milk".to_string(),
        price: "₹30".to_string(),
        image: String::new(),
        mrp: String::new(),
        family: String::new(),
    }
}

fn eggs() -> Product {
    Product {
        name: "Eggs".to_string(),
        size: "6 pcs".to_string(),
        url: "https://shop.example/pn/eggs/pvid/pv-eggs".to_string(),
        price: "₹60".to_string(),
        image: String::new(),
        mrp: String::new(),
        family: String::new(),
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

#[derive(Debug, Clone)]
struct FakeProduct {
    price: i64,
    mrp: i64,
    available: i64,
    max: i64,
    active: bool,
    in_stock: Option<bool>,
}

struct FakeState {
    calls: Vec<(String, Value)>,
    address: Option<String>,
    cart: IndexMap<String, i64>,
    wallet: i64,
    orders: Vec<String>,
    access: String,
    refresh: String,
    expired: bool,
    products: HashMap<String, FakeProduct>,
    refusals: HashMap<String, String>,
    bill_address: Option<String>,
    wallet_extra: IndexMap<String, i64>,
    history_down: usize,
    history_lag: usize,
    lagging: usize,
    challenge: HashMap<String, Vec<String>>,
    override_state: Option<String>,
    authorize_override: Option<(u16, Vec<u8>)>,
    token_status_override: Option<u16>,
    history_pages: HashMap<u64, Value>,
    transport_error: bool,
    seen_sids: Vec<Option<String>>,
    multi_sse: bool,
}

impl FakeState {
    fn new() -> Self {
        let mut products = HashMap::new();
        products.insert(
            "pv-milk".to_string(),
            FakeProduct {
                price: 3000,
                mrp: 3200,
                available: 30,
                max: 30,
                active: true,
                in_stock: None,
            },
        );
        products.insert(
            "pv-eggs".to_string(),
            FakeProduct {
                price: 6000,
                mrp: 6000,
                available: 2,
                max: 5,
                active: true,
                in_stock: None,
            },
        );
        Self {
            calls: Vec::new(),
            address: None,
            cart: IndexMap::new(),
            wallet: 100_000,
            orders: vec!["old-order".to_string()],
            access: "access-1".to_string(),
            refresh: "refresh-1".to_string(),
            expired: false,
            products,
            refusals: HashMap::new(),
            bill_address: None,
            wallet_extra: IndexMap::new(),
            history_down: 0,
            history_lag: 1,
            lagging: 0,
            challenge: HashMap::new(),
            override_state: None,
            authorize_override: None,
            token_status_override: None,
            history_pages: HashMap::new(),
            transport_error: false,
            seen_sids: Vec::new(),
            multi_sse: false,
        }
    }
}

/// Fake Zepto sign-in and MCP server matching `tests/test_shop.py::FakeZepto`.
#[derive(Clone)]
struct FakeZepto {
    state: Arc<Mutex<FakeState>>,
}

impl FakeZepto {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState::new())),
        }
    }

    fn json_response(status: u16, data: Value) -> HttpResponse {
        HttpResponse {
            status,
            headers: HashMap::new(),
            body: serde_json::to_vec(&data).unwrap(),
        }
    }

    fn header_val<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn handle_auth(st: &mut FakeState, path: &str, query: &str, body: &[u8]) -> HttpResponse {
        match path {
            "/register" => Self::json_response(201, json!({"client_id": "client-1"})),
            "/authorize" => {
                let mut map: HashMap<String, Vec<String>> = HashMap::new();
                for (k, v) in form_urlencoded::parse(query.as_bytes()) {
                    map.entry(k.into_owned()).or_default().push(v.into_owned());
                }
                st.challenge = map;
                if let Some((status, raw)) = &st.authorize_override {
                    return HttpResponse {
                        status: *status,
                        headers: HashMap::new(),
                        body: raw.clone(),
                    };
                }
                let page = r#"<script id="__NEXT_DATA__">{"props":{"pageProps":{"sessionId":"sess-1"}}}</script>"#;
                HttpResponse {
                    status: 200,
                    headers: HashMap::new(),
                    body: page.as_bytes().to_vec(),
                }
            }
            "/api/send-otp" => Self::json_response(200, json!({"data": {"msg": "OTP Sent."}})),
            "/api/login" => {
                let sent: Value = serde_json::from_slice(body).unwrap();
                if sent["otpToken"] != "123456" || sent["sessionId"] != "sess-1" {
                    return Self::json_response(400, json!({"message": "Invalid OTP"}));
                }
                let state_val = st
                    .override_state
                    .clone()
                    .unwrap_or_else(|| sent["state"].as_str().unwrap().to_string());
                Self::json_response(
                    200,
                    json!({"redirect": format!("{REDIRECT}?code=code-1&state={state_val}")}),
                )
            }
            "/token" => {
                if let Some(status) = st.token_status_override {
                    return HttpResponse {
                        status,
                        headers: HashMap::new(),
                        body: Vec::new(),
                    };
                }
                let form: HashMap<String, String> = form_urlencoded::parse(body)
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                if form.get("grant_type").map(String::as_str) == Some("refresh_token")
                    && form.get("refresh_token").map(String::as_str) != Some(st.refresh.as_str())
                {
                    return Self::json_response(400, json!({"error": "invalid_grant"}));
                }
                let n: u64 = st
                    .refresh
                    .rsplit_once('-')
                    .and_then(|(_, num)| num.parse().ok())
                    .unwrap_or(1)
                    + 1;
                st.access = format!("access-{n}");
                st.refresh = format!("refresh-{n}");
                st.expired = false;
                Self::json_response(
                    200,
                    json!({
                        "access_token": st.access,
                        "refresh_token": st.refresh,
                        "expires_in": 604800,
                        "token_type": "Bearer",
                    }),
                )
            }
            _ => HttpResponse {
                status: 404,
                headers: HashMap::new(),
                body: Vec::new(),
            },
        }
    }

    fn bill(st: &mut FakeState, cod: bool, args: &Value) -> Result<Value, ()> {
        let confirm = args
            .get("confirmOrder")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let user_address_id = args.get("userAddressId").and_then(Value::as_str);

        let mut mrp = 0i64;
        let mut sub = 0i64;
        for (v, &q) in &st.cart {
            let (p_price, p_mrp) = st
                .products
                .get(v)
                .map(|p| (p.price, p.mrp))
                .unwrap_or((500, 500));
            mrp += p_mrp * q;
            sub += p_price * q;
        }
        let total = sub + if sub >= 19900 { 0 } else { 3000 };
        if !cod && st.wallet == 0 {
            return Err(());
        }
        if confirm {
            let order_id = format!("order-{}", st.orders.len());
            st.orders.insert(0, order_id.clone());
            st.cart.clear();
            st.lagging = st.history_lag;
            return Ok(json!({
                "isConfirmation": true,
                "success": true,
                "summary": {
                    "orderId": order_id,
                    "status": "INITIATED",
                    "paymentMethod": if cod { "COD" } else { "ZEPTO_CASH" },
                }
            }));
        }
        let items: Vec<Value> = st
            .cart
            .iter()
            .map(|(v, &q)| json!({"productVariantId": v, "quantity": q, "price": Value::Null}))
            .collect();
        let addr = st
            .bill_address
            .clone()
            .or_else(|| user_address_id.map(str::to_string))
            .or_else(|| st.address.clone());
        Ok(json!({
            "isPreview": true,
            "items": items,
            "toPayAmount": if cod { total } else { (total - st.wallet).max(0) },
            "subTotal": mrp,
            "discount": mrp - sub,
            "deliveryFee": total - sub,
            "deliverable": true,
            "deliveryAddress": {"id": addr},
        }))
    }

    fn call_tool(st: &mut FakeState, name: &str, args: &Value) -> Result<Value, ()> {
        match name {
            "list_saved_addresses" => Ok(json!({
                "addresses": [
                    {"id": HOME, "label": "Home", "addressLine": "T6/503, MG Road"},
                    {"id": OTHER, "label": "Work", "addressLine": "Tower 3"},
                ]
            })),
            "select_saved_address" => {
                let address_id = args["addressId"].as_str().unwrap().to_string();
                st.address = Some(address_id.clone());
                Ok(json!({
                    "success": true,
                    "address": {"id": address_id, "label": "Home", "addressLine": "T6/503, MG Road"}
                }))
            }
            "search_products" => Ok(json!({
                "products": [
                    {
                        "productVariantId": "pv-ad",
                        "storeProductId": "sp-ad",
                        "name": "Ad",
                        "price": 100,
                        "isAd": true,
                        "availableQuantity": 9
                    },
                    {
                        "productVariantId": "pv-milk",
                        "storeProductId": "sp-milk",
                        "name": "Amul Taaza | Pouch",
                        "price": 3000,
                        "mrp": 3000,
                        "packSize": "1 pack (500 ml)",
                        "availableQuantity": 30,
                        "isAd": false,
                        "imageUrl": "https://cdn.example/tr:f-auto/milk.jpeg"
                    },
                    {
                        "productVariantId": "pv-gone",
                        "storeProductId": "sp-gone",
                        "name": "Gone",
                        "price": 100,
                        "availableQuantity": 0,
                        "isAd": false
                    },
                    {
                        "productVariantId": "pv-kajal",
                        "storeProductId": "sp-kajal",
                        "name": "Kajal",
                        "price": 13250,
                        "mrp": 22000,
                        "packSize": "1 pc (0.35 g)",
                        "availableQuantity": 3,
                        "isAd": false
                    }
                ]
            })),
            "get_product_details" => {
                let pvid = args["product_variant_id"].as_str().unwrap();
                let Some(p) = st.products.get(pvid) else {
                    return Err(());
                };
                Ok(json!({
                    "productVariantId": pvid,
                    "storeProductId": format!("sp-{}", &pvid[3..]),
                    "sellingPrice": p.price,
                    "availableQuantity": p.available,
                    "maxAllowedQuantity": p.max,
                    "isActive": p.active,
                    "isInStock": p.in_stock.unwrap_or(p.available > 0),
                }))
            }
            "update_cart" => {
                let device_id = args["deviceId"].as_str().unwrap_or("");
                assert!(!device_id.is_empty());
                if args
                    .get("replaceCart")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    st.cart.clear();
                }
                for item in args["cartItems"].as_array().unwrap() {
                    let pvid = item["productVariantId"].as_str().unwrap();
                    let spid = item["storeProductId"].as_str().unwrap();
                    assert_eq!(spid, format!("sp-{}", &pvid[3..]));
                    let q = item["quantity"].as_i64().unwrap();
                    st.cart.insert(pvid.to_string(), q);
                }
                st.cart.retain(|_, q| *q != 0);
                Ok(json!({"items": [], "isEmpty": st.cart.is_empty()}))
            }
            "create_order" => Self::bill(st, true, args),
            "create_wallet_order" => {
                let mut bill = Self::bill(st, false, args)?;
                if let Some(items) = bill.get_mut("items").and_then(Value::as_array_mut) {
                    for (v, &q) in &st.wallet_extra {
                        items.push(json!({"productVariantId": v, "quantity": q}));
                    }
                }
                Ok(bill)
            }
            "list_order_history" => {
                if !st.history_pages.is_empty() {
                    let page = args.get("pageNumber").and_then(Value::as_u64).unwrap_or(1);
                    return Ok(st
                        .history_pages
                        .get(&page)
                        .cloned()
                        .unwrap_or_else(|| json!({"orders": []})));
                }
                if st.history_down > 0 {
                    st.history_down -= 1;
                    return Err(());
                }
                if st.lagging > 0 {
                    st.lagging -= 1;
                    let orders: Vec<Value> = st
                        .orders
                        .iter()
                        .skip(1)
                        .map(|o| json!({"id": o, "formattedStatus": "PLACED"}))
                        .collect();
                    return Ok(json!({"orders": orders}));
                }
                let orders: Vec<Value> = st
                    .orders
                    .iter()
                    .map(|o| json!({"id": o, "formattedStatus": "PLACED", "grandTotalAmount": 1}))
                    .collect();
                Ok(json!({"orders": orders}))
            }
            _ => Err(()),
        }
    }
}

impl HttpClient for FakeZepto {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let mut st = self.state.lock().unwrap();
        if st.transport_error {
            return Err(HttpError::transport("ConnectionFailed", "offline"));
        }
        let parsed = Url::parse(&req.url).unwrap();
        let host = parsed.host_str().unwrap_or("");
        let path = parsed.path();
        let query = parsed.query().unwrap_or("");
        let body = req.body.as_deref().unwrap_or(&[]);

        if host == "auth.zepto.co.in" {
            return Ok(Self::handle_auth(&mut st, path, query, body));
        }
        if path == "/.well-known/oauth-protected-resource" {
            return Ok(Self::json_response(200, json!({"resource": RESOURCE})));
        }
        let expected_auth = format!("Bearer {}", st.access);
        if Self::header_val(&req.headers, "authorization") != Some(expected_auth.as_str())
            || st.expired
        {
            return Ok(HttpResponse {
                status: 401,
                headers: HashMap::new(),
                body: br#"{"error":"unauthorized"}"#.to_vec(),
            });
        }

        let sid = Self::header_val(&req.headers, "mcp-session-id").map(str::to_string);
        st.seen_sids.push(sid);

        let msg: Value = serde_json::from_slice(body).unwrap();
        let method = msg["method"].as_str().unwrap();
        if method != "tools/call" {
            let mut headers = HashMap::new();
            headers.insert("MCP-Session-Id".to_string(), "s1".to_string());
            return Ok(HttpResponse {
                status: 200,
                headers,
                body: serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": msg.get("id"),
                    "result": {}
                }))
                .unwrap(),
            });
        }

        let name = msg["params"]["name"].as_str().unwrap().to_string();
        let args = msg["params"]["arguments"].clone();
        st.calls.push((name.clone(), args.clone()));

        if let Some(refusal) = st.refusals.get(&name).cloned() {
            let result = json!({
                "content": [{"type": "text", "text": format!("Error: {refusal}")}],
                "isError": true
            });
            let payload = json!({"jsonrpc": "2.0", "id": msg["id"], "result": result});
            let event = format!("event: message\ndata: {payload}\n\n");
            let mut headers = HashMap::new();
            headers.insert("content-type".to_string(), "text/event-stream".to_string());
            return Ok(HttpResponse {
                status: 200,
                headers,
                body: event.into_bytes(),
            });
        }

        match Self::call_tool(&mut st, &name, &args) {
            Ok(structured) => {
                let result = json!({
                    "content": [{"type": "text", "text": "…"}],
                    "structuredContent": structured
                });
                let payload = json!({"jsonrpc": "2.0", "id": msg["id"], "result": result});
                let event = if st.multi_sse {
                    format!(
                        "event: ping\ndata: {{\"ignored\":true}}\n\nevent: message\ndata: {payload}\n\n"
                    )
                } else {
                    format!("event: message\ndata: {payload}\n\n")
                };
                let mut headers = HashMap::new();
                headers.insert("content-type".to_string(), "text/event-stream".to_string());
                Ok(HttpResponse {
                    status: 200,
                    headers,
                    body: event.into_bytes(),
                })
            }
            Err(()) => {
                let result = json!({
                    "content": [{"type": "text", "text": "Error: not possible"}],
                    "isError": true
                });
                Ok(Self::json_response(
                    200,
                    json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}),
                ))
            }
        }
    }
}

fn setup_login(dir: &Path, fake: &FakeZepto) -> PathBuf {
    let mut login = ZeptoLogin::new(Arc::new(fake.clone()));
    login.request_otp("9876543210").unwrap();
    let tokens = login.enter_otp("123456").unwrap();
    let path = dir.join("session.json");
    store::write(&path, &tokens).unwrap();
    path
}

fn open_session(login_file: &Path, fake: &FakeZepto) -> Result<ZeptoSession, shop::ShopError> {
    ZeptoSession::open_with_confirm_delay(login_file, Arc::new(fake.clone()), Duration::ZERO)
}

fn order(z: &mut ZeptoSession, items: &IndexMap<Product, i64>, budget: f64, address: &str) -> Cart {
    for p in items.keys() {
        z.stock(p).unwrap();
    }
    z.fill(items).unwrap();
    z.review(
        items,
        &Rules {
            address_id: address.to_string(),
            budget,
        },
    )
    .unwrap()
}

#[test]
fn sign_in_with_phone_and_code_gives_tokens() {
    let fake = FakeZepto::new();
    let mut login = ZeptoLogin::new(Arc::new(fake.clone()));
    login.request_otp("9876543210").unwrap();
    {
        let st = fake.state.lock().unwrap();
        assert_eq!(
            st.challenge.get("code_challenge_method"),
            Some(&vec!["S256".to_string()])
        );
        assert_eq!(
            st.challenge.get("resource"),
            Some(&vec![RESOURCE.to_string()])
        );
    }
    let tokens = login.enter_otp("123456").unwrap();
    assert_eq!(tokens["client_id"], "client-1");
    assert_eq!(tokens["refresh_token"], "refresh-2");
    assert!(tokens["expires_at"].as_f64().unwrap() > now_secs() + 6.0 * 86400.0);
}

#[test]
fn a_wrong_code_is_refused() {
    let fake = FakeZepto::new();
    let mut login = ZeptoLogin::new(Arc::new(fake));
    login.request_otp("9876543210").unwrap();
    let err = login.enter_otp("000000").unwrap_err();
    assert!(err.text.contains("did not accept that code"), "{err}");
}

#[test]
fn a_code_for_another_sign_in_is_refused() {
    let fake = FakeZepto::new();
    let mut login = ZeptoLogin::new(Arc::new(fake.clone()));
    login.request_otp("9876543210").unwrap();
    fake.state.lock().unwrap().override_state = Some("someone-elses".to_string());
    let err = login.enter_otp("123456").unwrap_err();
    assert!(err.text.contains("did not accept that code"), "{err}");
}

#[test]
fn a_changed_sign_in_page_says_so() {
    let fake = FakeZepto::new();
    fake.state.lock().unwrap().authorize_override = Some((200, b"<html>new</html>".to_vec()));
    let mut login = ZeptoLogin::new(Arc::new(fake));
    let err = login.request_otp("9876543210").unwrap_err();
    assert!(err.text.contains("needs an update"), "{err}");
}

#[test]
fn without_a_login_the_account_is_not_connected() {
    let fake = FakeZepto::new();
    for saved in [None, Some(json!({"cookies": [], "origins": []}))] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        if let Some(val) = saved {
            store::write(&path, &val).unwrap();
        }
        let err = open_session(&path, &fake).err().unwrap();
        assert!(err.text.contains("not connected"), "{err}");
    }
}

#[test]
fn a_login_near_its_end_is_renewed_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let mut saved = store::read_map(&login_file);
    saved.insert("expires_at".to_string(), json!(now_secs() + 3600.0));
    store::write(&login_file, &saved).unwrap();

    let mut z = open_session(&login_file, &fake).unwrap();
    z.deliver_to(HOME).unwrap();

    let after = store::read_map(&login_file);
    assert_eq!(after["refresh_token"], "refresh-3");
    assert_eq!(fake.state.lock().unwrap().refresh, "refresh-3");
}

#[test]
fn a_login_renewed_by_the_other_process_is_used_not_renewed_again() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let mut z = open_session(&login_file, &fake).unwrap();
    {
        let mut other = open_session(&login_file, &fake).unwrap();
        fake.state.lock().unwrap().expired = true;
        other.deliver_to(HOME).unwrap(); // renews
    }
    z.deliver_to(HOME).unwrap(); // its token is the old one now; adopts saved

    let after = store::read_map(&login_file);
    assert_eq!(after["refresh_token"], "refresh-3");
    assert_eq!(fake.state.lock().unwrap().refresh, "refresh-3");
}

#[test]
fn a_server_error_on_renewal_is_not_an_expired_login() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let mut saved = store::read_map(&login_file);
    saved.insert("expires_at".to_string(), json!(now_secs()));
    store::write(&login_file, &saved).unwrap();
    fake.state.lock().unwrap().token_status_override = Some(503);

    let err = open_session(&login_file, &fake).err().unwrap();
    assert!(err.text.contains("not answering"), "{err}");
    assert_eq!(store::read_map(&login_file)["refresh_token"], "refresh-2");
}

#[test]
fn a_refused_token_is_renewed_once_then_the_login_has_expired() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let mut z = open_session(&login_file, &fake).unwrap();
    fake.state.lock().unwrap().expired = true;
    z.deliver_to(HOME).unwrap(); // renewed and retried

    {
        let mut st = fake.state.lock().unwrap();
        st.expired = true;
        st.refresh = "revoked".to_string();
    }
    let err = z.deliver_to(HOME).unwrap_err();
    assert!(err.text.contains("login has expired"), "{err}");
}

#[test]
fn search_skips_ads_and_sold_out_items_and_reads_sizes_and_prices() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let mut z = open_session(&login_file, &fake).unwrap();
    let found = z.search("milk", 12).unwrap();
    assert_eq!(
        found,
        vec![
            Product {
                name: "Amul Taaza | Pouch".to_string(),
                size: "500 ml".to_string(),
                url: "https://www.zepto.com/pn/amul-taaza-pouch/pvid/pv-milk".to_string(),
                price: "₹30".to_string(),
                image: "https://cdn.example/tr:f-jpg/milk.jpeg".to_string(),
                mrp: String::new(),
                family: String::new(),
            },
            Product {
                name: "Kajal".to_string(),
                size: "0.35 g".to_string(),
                url: "https://www.zepto.com/pn/kajal/pvid/pv-kajal".to_string(),
                price: "₹132.50".to_string(),
                image: String::new(),
                mrp: "₹220".to_string(),
                family: String::new(),
            },
        ]
    );
    assert_eq!(found[0].variant(), "pv-milk");
}

#[test]
fn stock_is_what_one_order_may_have() {
    type Case = (Box<dyn Fn(&mut FakeProduct)>, Stock);
    let cases: Vec<Case> = vec![
        (Box::new(|_| {}), Stock::Available(2)),
        (
            Box::new(|p| {
                p.available = 30;
                p.max = 4;
            }),
            Stock::Available(4),
        ),
        (
            Box::new(|p| p.available = 0),
            Stock::Unavailable("out of stock".to_string()),
        ),
        (
            Box::new(|p| p.active = false),
            Stock::Unavailable("out of stock".to_string()),
        ),
        (
            Box::new(|p| p.in_stock = Some(false)),
            Stock::Unavailable("out of stock".to_string()),
        ),
    ];

    for (mutate, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeZepto::new();
        let login_file = setup_login(dir.path(), &fake);
        mutate(
            fake.state
                .lock()
                .unwrap()
                .products
                .get_mut("pv-eggs")
                .unwrap(),
        );
        let mut z = open_session(&login_file, &fake).unwrap();
        assert_eq!(z.stock(&eggs()).unwrap(), expected);
    }
}

#[test]
fn a_product_the_shop_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let mut z = open_session(&login_file, &fake).unwrap();
    let old = Product::new("Old", "", "https://shop.example/pn/old/pvid/pv-old");
    assert_eq!(
        z.stock(&old).unwrap(),
        Stock::Unavailable("the shop no longer sells this".to_string())
    );
}

#[test]
fn the_cart_becomes_exactly_the_basket() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);
    fake.state
        .lock()
        .unwrap()
        .cart
        .insert("pv-stranger".to_string(), 3);

    let mut items = IndexMap::new();
    items.insert(milk(), 2);
    items.insert(eggs(), 1);

    let mut z = open_session(&login_file, &fake).unwrap();
    z.deliver_to(HOME).unwrap();
    let cart = order(&mut z, &items, 1000.0, HOME);

    let mut expected_cart = IndexMap::new();
    expected_cart.insert("pv-milk".to_string(), 2);
    expected_cart.insert("pv-eggs".to_string(), 1);
    assert_eq!(fake.state.lock().unwrap().cart, expected_cart);
    assert!(cart.problems.is_empty());
    assert_eq!(cart.item_total, 120.0);
    assert_eq!(cart.total, Some(150.0));
    assert!(!cart.cod);
    assert_eq!(z.price(&milk()), "₹30");
    assert_eq!(cart.prices.get(&milk()).map(String::as_str), Some("₹30"));
}

#[test]
fn a_wallet_too_small_pays_on_delivery() {
    for wallet in [0, 5_000] {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeZepto::new();
        let login_file = setup_login(dir.path(), &fake);
        fake.state.lock().unwrap().wallet = wallet;

        let mut items = IndexMap::new();
        items.insert(milk(), 1);
        let mut z = open_session(&login_file, &fake).unwrap();
        let cart = order(&mut z, &items, 1000.0, HOME);
        assert!(cart.problems.is_empty());
        assert_eq!(cart.total, Some(60.0));
        assert!(cart.cod);
    }
}

#[test]
fn the_bill_is_checked_before_ordering() {
    // Wrong address
    {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeZepto::new();
        let login_file = setup_login(dir.path(), &fake);
        fake.state.lock().unwrap().bill_address = Some(OTHER.to_string());
        let mut items = IndexMap::new();
        items.insert(milk(), 1);
        let mut z = open_session(&login_file, &fake).unwrap();
        let cart = order(&mut z, &items, 1000.0, HOME);
        assert!(
            cart.problems[0].starts_with("the bill is not for your saved address (/settings)"),
            "{:?}",
            cart.problems
        );
    }
    // Over daily limit
    {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeZepto::new();
        let login_file = setup_login(dir.path(), &fake);
        fake.state
            .lock()
            .unwrap()
            .products
            .get_mut("pv-milk")
            .unwrap()
            .price = 199_000;
        let mut items = IndexMap::new();
        items.insert(milk(), 1);
        let mut z = open_session(&login_file, &fake).unwrap();
        let cart = order(&mut z, &items, 1000.0, HOME);
        assert!(
            cart.problems[0].starts_with("₹1990 is more than what is left of today's limit"),
            "{:?}",
            cart.problems
        );
    }
}

#[test]
fn the_wallet_bill_is_checked_too() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);
    fake.state
        .lock()
        .unwrap()
        .wallet_extra
        .insert("pv-stranger".to_string(), 1);

    let mut items = IndexMap::new();
    items.insert(milk(), 1);
    let mut z = open_session(&login_file, &fake).unwrap();
    let cart = order(&mut z, &items, 1000.0, HOME);
    assert_eq!(
        cart.problems,
        vec!["an item the bot did not add is in the cart"]
    );
}

#[test]
fn a_cart_unlike_the_basket_is_a_problem() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let mut items = IndexMap::new();
    items.insert(milk(), 2);
    items.insert(eggs(), 1);

    let mut z = open_session(&login_file, &fake).unwrap();
    z.stock(&milk()).unwrap();
    z.stock(&eggs()).unwrap();
    z.fill(&items).unwrap();
    {
        let mut st = fake.state.lock().unwrap();
        st.cart.clear();
        st.cart.insert("pv-milk".to_string(), 1);
        st.cart.insert("pv-stranger".to_string(), 1);
    }
    let problems = z
        .review(
            &items,
            &Rules {
                address_id: HOME.to_string(),
                budget: 1000.0,
            },
        )
        .unwrap()
        .problems;
    assert_eq!(
        problems,
        vec![
            "Amul Taaza Toned Fresh Milk | Pouch: 1 in the cart, expected 2",
            "Eggs did not make it into the cart",
            "an item the bot did not add is in the cart",
        ]
    );
}

#[test]
fn a_refusal_says_what_the_shop_said() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);
    fake.state.lock().unwrap().refusals.insert(
        "update_cart".to_string(),
        "Store not selected. Please use select_store first.".to_string(),
    );

    let mut items = IndexMap::new();
    items.insert(milk(), 1);
    let mut z = open_session(&login_file, &fake).unwrap();
    z.stock(&milk()).unwrap();
    let err = z.fill(&items).unwrap_err();
    assert_eq!(
        err.text,
        "the shop said: Store not selected. Please use select_store first."
    );
    assert_eq!(err.logged, "update_cart refused");
}

#[test]
fn placing_is_confirmed_by_its_id_in_the_history() {
    for cod in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeZepto::new();
        let login_file = setup_login(dir.path(), &fake);

        let mut items = IndexMap::new();
        items.insert(milk(), 1);
        let rules = Rules {
            address_id: HOME.to_string(),
            budget: 1000.0,
        };
        let mut z = open_session(&login_file, &fake).unwrap();
        let cart = order(&mut z, &items, 1000.0, HOME);
        let placed = z.place(&rules, cod).unwrap();
        let latest = fake.state.lock().unwrap().orders[0].clone();
        assert_eq!(placed.as_deref(), Some(latest.as_str()));
        assert_ne!(latest, "old-order");
        assert!(z.confirm(placed.as_deref()));

        let confirmed_tools: Vec<String> = fake
            .state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(_, a)| a.get("confirmOrder") == Some(&json!(true)))
            .map(|(n, _)| n.clone())
            .collect();
        assert_eq!(
            confirmed_tools,
            vec![if cod {
                "create_order"
            } else {
                "create_wallet_order"
            }]
        );
        assert!(!cart.cod);
    }
}

#[test]
fn a_failed_history_read_is_tried_again() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let mut items = IndexMap::new();
    items.insert(milk(), 1);
    let rules = Rules {
        address_id: HOME.to_string(),
        budget: 1000.0,
    };
    let mut z = open_session(&login_file, &fake).unwrap();
    order(&mut z, &items, 1000.0, HOME);
    let placed = z.place(&rules, false).unwrap();
    {
        let mut st = fake.state.lock().unwrap();
        st.history_down = 1;
        st.history_lag = 0;
        st.lagging = 0;
    }
    assert!(z.confirm(placed.as_deref()));
}

#[test]
fn only_the_placed_order_is_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);
    fake.state
        .lock()
        .unwrap()
        .orders
        .insert(0, "placed-in-the-app".to_string());

    let mut z = open_session(&login_file, &fake).unwrap();
    assert!(!z.confirm(None));
    assert!(!z.confirm(Some("ours")));
}

#[test]
fn reachable_needs_no_login() {
    let fake = FakeZepto::new();
    assert!(shop::reachable(&fake));
    fake.state.lock().unwrap().transport_error = true;
    assert!(!shop::reachable(&fake));
}

#[test]
fn past_orders_ranks_products_by_order_count_then_recency() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    {
        let mut st = fake.state.lock().unwrap();
        st.history_pages.insert(
            1,
            json!({
                "orders": [
                    {
                        "id": "o4",
                        "formattedStatus": "CANCELLED",
                        "productsNamesAndCounts": [{"name": "Cancelled Milk", "count": 1}]
                    },
                    {
                        "id": "o3",
                        "formattedStatus": "DELIVERED",
                        "productsNamesAndCounts": [
                            {"name": "Mother Dairy Milk", "count": 1},
                            {"name": "Amul Taaza Milk", "count": 2}
                        ]
                    }
                ]
            }),
        );
        st.history_pages.insert(
            2,
            json!({
                "orders": [
                    {
                        "id": "o2",
                        "formattedStatus": "DELIVERED",
                        "productsNamesAndCounts": [
                            {"name": "Amul Taaza Milk", "count": 1},
                            {"name": "Amul Taaza Milk", "count": 1},
                            {"name": "Old Milk", "count": 1}
                        ]
                    }
                ]
            }),
        );
    }

    let mut z = open_session(&login_file, &fake).unwrap();
    let past = z.past_orders(20, 3);
    assert_eq!(
        past,
        vec![
            ("Amul Taaza Milk".to_string(), 2),
            ("Mother Dairy Milk".to_string(), 1),
            ("Old Milk".to_string(), 1),
        ]
    );
}

#[test]
fn past_orders_fails_safe_on_transport_error() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let mut z = open_session(&login_file, &fake).unwrap();
    fake.state.lock().unwrap().transport_error = true;
    assert!(z.past_orders(20, 3).is_empty());
}

#[test]
fn addresses_and_session_header_and_multi_sse_work() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    fake.state.lock().unwrap().multi_sse = true;
    let login_file = setup_login(dir.path(), &fake);

    let factory = ZeptoFactory::with_confirm_delay(Arc::new(fake.clone()), Duration::ZERO);
    let mut session = factory.open(&login_file).unwrap();
    let addrs = session.addresses().unwrap();
    assert_eq!(
        addrs,
        vec![
            Address {
                id: HOME.to_string(),
                label: "Home".to_string(),
                line: "T6/503, MG Road".to_string(),
            },
            Address {
                id: OTHER.to_string(),
                label: "Work".to_string(),
                line: "Tower 3".to_string(),
            },
        ]
    );
    assert_eq!(addrs[0].to_string(), "Home: T6/503, MG Road");

    // First call (`initialize`) had no session id; subsequent calls carry captured `s1`.
    let sids = fake.state.lock().unwrap().seen_sids.clone();
    assert_eq!(sids[0], None);
    assert_eq!(sids[1].as_deref(), Some("s1"));
    assert_eq!(sids[2].as_deref(), Some("s1"));

    // Empty address_id fails with NOT_CONNECTED.
    let err = session.deliver_to("").unwrap_err();
    assert_eq!(err.text, shop::NOT_CONNECTED);
}

struct CapturedFields(HashMap<String, String>);

impl Visit for CapturedFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0
            .insert(field.name().to_string(), format!("{value:?}"));
    }
}

thread_local! {
    static CAPTURED_EVENTS: std::cell::RefCell<Option<Vec<HashMap<String, String>>>> =
        const { std::cell::RefCell::new(None) };
}

struct ThreadLocalCaptureLayer;

impl<S: Subscriber> Layer<S> for ThreadLocalCaptureLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        CAPTURED_EVENTS.with(|cell| {
            if let Some(events) = cell.borrow_mut().as_mut() {
                let mut fields = CapturedFields(HashMap::new());
                event.record(&mut fields);
                events.push(fields.0);
            }
        });
    }
}

fn capture_logs<R>(f: impl FnOnce() -> R) -> (R, Vec<HashMap<String, String>>) {
    static INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let subscriber = tracing_subscriber::registry().with(ThreadLocalCaptureLayer);
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
    CAPTURED_EVENTS.with(|cell| *cell.borrow_mut() = Some(Vec::new()));
    let res = f();
    let events = CAPTURED_EVENTS.with(|cell| cell.borrow_mut().take().unwrap_or_default());
    (res, events)
}

#[test]
fn addressed_tool_refusal_redacts_said_from_logs_and_truncates_first_line() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let secret_address = "Flat 503 Secret Street";
    let long_reason = format!("{}\nsecond line ignored", "x".repeat(250));
    {
        let mut st = fake.state.lock().unwrap();
        st.refusals.insert(
            "select_saved_address".to_string(),
            format!("Cannot deliver to {secret_address}"),
        );
        st.refusals.insert("update_cart".to_string(), long_reason);
    }

    let mut z = open_session(&login_file, &fake).unwrap();
    let (_, logged) = capture_logs(|| {
        let err = z.deliver_to(HOME).unwrap_err();
        assert_eq!(
            err.text,
            format!("the shop said: Cannot deliver to {secret_address}")
        );
        assert_eq!(err.logged, "select_saved_address refused");

        z.stock(&milk()).unwrap();
        let mut items = IndexMap::new();
        items.insert(milk(), 1);
        let err = z.fill(&items).unwrap_err();
        assert_eq!(err.text, format!("the shop said: {}", "x".repeat(200)));
        assert_eq!(err.logged, "update_cart refused");
    });

    let addr_log = logged
        .iter()
        .find(|m| m.get("tool").map(String::as_str) == Some("select_saved_address"))
        .expect("logged select_saved_address refusal");
    assert!(!addr_log.contains_key("said"));
    assert!(
        !addr_log.values().any(|v| v.contains(secret_address)),
        "address leaked into logs: {addr_log:?}"
    );

    let cart_log = logged
        .iter()
        .find(|m| m.get("tool").map(String::as_str) == Some("update_cart"))
        .expect("logged update_cart refusal");
    assert_eq!(
        cart_log.get("said").map(String::as_str),
        Some("x".repeat(200).as_str())
    );
}

type ScriptedHandler = Box<dyn Fn(&HttpRequest) -> Result<HttpResponse, HttpError> + Send + Sync>;

struct ScriptedHttp {
    handler: ScriptedHandler,
}

impl HttpClient for ScriptedHttp {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
        (self.handler)(req)
    }
}

#[test]
fn login_error_messages_and_default_token_ttl() {
    // Register failure
    let http = Arc::new(ScriptedHttp {
        handler: Box::new(|_| {
            Ok(HttpResponse {
                status: 500,
                headers: HashMap::new(),
                body: b"{}".to_vec(),
            })
        }),
    });
    let mut login = ZeptoLogin::new(http);
    assert_eq!(
        login.request_otp("9876543210").unwrap_err().text,
        "the shop's sign-in is not working right now; try again later"
    );

    // Send OTP failure
    let http = Arc::new(ScriptedHttp {
        handler: Box::new(|req| {
            let path = Url::parse(&req.url).unwrap().path().to_string();
            let (status, body) = match path.as_str() {
                "/register" => (201, r#"{"client_id":"c1"}"#.to_string()),
                "/authorize" => (200, r#"{"sessionId":"s1"}"#.to_string()),
                "/api/send-otp" => (400, r#"{"error":"bad"}"#.to_string()),
                _ => (404, String::new()),
            };
            Ok(HttpResponse {
                status,
                headers: HashMap::new(),
                body: body.into_bytes(),
            })
        }),
    });
    let mut login = ZeptoLogin::new(http);
    assert_eq!(
        login.request_otp("000").unwrap_err().text,
        "the shop did not send a code; is the number right?"
    );

    // Token response omitting expires_in defaults to 7 days; token failure returns exact message.
    let fail_token = Arc::new(Mutex::new(false));
    let fail_clone = fail_token.clone();
    let http = Arc::new(ScriptedHttp {
        handler: Box::new(move |req| {
            let path = Url::parse(&req.url).unwrap().path().to_string();
            let (status, body) = match path.as_str() {
                "/register" => (201, r#"{"client_id":"c1"}"#.to_string()),
                "/authorize" => (200, r#"{"sessionId":"s1"}"#.to_string()),
                "/api/send-otp" => (200, "{}".to_string()),
                "/api/login" => {
                    let sent: Value = serde_json::from_slice(req.body.as_deref().unwrap()).unwrap();
                    let st = sent["state"].as_str().unwrap();
                    (
                        200,
                        json!({"redirect": format!("{REDIRECT}?code=abc&state={st}")}).to_string(),
                    )
                }
                "/token" => {
                    if *fail_clone.lock().unwrap() {
                        (500, "{}".to_string())
                    } else {
                        (
                            200,
                            json!({"access_token": "a1", "refresh_token": "r1"}).to_string(),
                        )
                    }
                }
                _ => (404, String::new()),
            };
            Ok(HttpResponse {
                status,
                headers: HashMap::new(),
                body: body.into_bytes(),
            })
        }),
    });
    let mut login = ZeptoLogin::new(http.clone());
    login.request_otp("9876543210").unwrap();
    let tokens = login.enter_otp("123456").unwrap();
    let ttl = tokens["expires_at"].as_f64().unwrap() - now_secs();
    assert!(ttl > 6.9 * 86400.0 && ttl < 7.1 * 86400.0, "ttl={ttl}");

    *fail_token.lock().unwrap() = true;
    let mut login = ZeptoLogin::new(http);
    login.request_otp("9876543210").unwrap();
    assert_eq!(
        login.enter_otp("123456").unwrap_err().text,
        "the shop did not finish the sign-in; try again"
    );
}

#[test]
fn review_deliver_to_search_and_past_orders_edge_cases() {
    let dir = tempfile::tempdir().unwrap();
    let login_file = dir.path().join("session.json");
    store::write(
        &login_file,
        &json!({
            "client_id": "c1",
            "access_token": "a1",
            "refresh_token": "r1",
            "expires_at": now_secs() + 7.0 * 86400.0,
        }),
    )
    .unwrap();

    let mode = Arc::new(Mutex::new("preview_false".to_string()));
    let mode_clone = mode.clone();

    let http = Arc::new(ScriptedHttp {
        handler: Box::new(move |req| {
            let msg: Value = serde_json::from_slice(req.body.as_deref().unwrap()).unwrap();
            let method = msg["method"].as_str().unwrap();
            if method == "notifications/initialized" {
                // Whitespace-only reply parses as empty object.
                return Ok(HttpResponse {
                    status: 200,
                    headers: HashMap::new(),
                    body: b"   \n ".to_vec(),
                });
            }
            if method != "tools/call" {
                return Ok(HttpResponse {
                    status: 200,
                    headers: HashMap::new(),
                    body: json!({"jsonrpc": "2.0", "id": msg["id"], "result": {}})
                        .to_string()
                        .into_bytes(),
                });
            }
            let name = msg["params"]["name"].as_str().unwrap();
            let m = mode_clone.lock().unwrap().clone();
            let reply = match name {
                "select_saved_address" => json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {"structuredContent": {"success": false, "address": {"id": HOME}}}
                }),
                "search_products" => json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {
                        "structuredContent": {
                            "products": [
                                {
                                    "productVariantId": "pv-1",
                                    "storeProductId": "sp-1",
                                    "productId": "fam-1",
                                    "name": "!!!",
                                    "price": 1000,
                                    "packSize": "1 unit (1 kg)",
                                    "availableQuantity": 5
                                },
                                {
                                    "productVariantId": "pv-2",
                                    "storeProductId": "sp-2",
                                    "name": "Second",
                                    "price": 2000,
                                    "availableQuantity": 5
                                }
                            ]
                        }
                    }
                }),
                "create_order" if m == "preview_false" => json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {"structuredContent": {"isPreview": false}}
                }),
                "create_order" => json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {
                        "structuredContent": {
                            "isPreview": true,
                            "deliverable": false,
                            "deliveryAddress": {"id": HOME},
                            "items": [{"productVariantId": "pv-milk", "quantity": 1}]
                        }
                    }
                }),
                "create_wallet_order" => json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "error": {"code": -1, "message": "wallet disabled"}
                }),
                "list_order_history" => {
                    let page = msg["params"]["arguments"]["pageNumber"]
                        .as_u64()
                        .unwrap_or(1);
                    if page == 1 {
                        json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": {
                                "structuredContent": {
                                    "orders": [
                                        {"id": "o-fail", "status": "FAILED", "productsNamesAndCounts": [{"name": "Failed Item"}]},
                                        {"orderId": "o-1", "formattedStatus": "DELIVERED", "lineItems": [{"product_name": "Brown Bread"}]},
                                        {"orderId": "o-2", "formattedStatus": "DELIVERED", "items": [{"productName": "Brown Bread"}]}
                                    ]
                                }
                            }
                        })
                    } else {
                        // Duplicate order IDs on page 2 stop pagination without double-counting.
                        json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": {
                                "structuredContent": {
                                    "orders": [
                                        {"orderId": "o-1", "formattedStatus": "DELIVERED", "lineItems": [{"product_name": "Brown Bread"}]}
                                    ]
                                }
                            }
                        })
                    }
                }
                _ => {
                    json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"structuredContent": {}}})
                }
            };
            Ok(HttpResponse {
                status: 200,
                headers: HashMap::new(),
                body: reply.to_string().into_bytes(),
            })
        }),
    });

    let mut z = ZeptoSession::open_with_confirm_delay(&login_file, http, Duration::ZERO).unwrap();

    // select_saved_address with success=false
    let err = z.deliver_to(HOME).unwrap_err();
    assert_eq!(
        err.text,
        "the shop would not deliver to the saved address; its owner can /setup again"
    );

    // search limit=1, family, 1 unit (...), fallback "item" slug
    let found = z.search("x", 1).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].size, "1 kg");
    assert_eq!(found[0].family, "fam-1");
    assert_eq!(found[0].url, "https://www.zepto.com/pn/item/pvid/pv-1");

    // review with isPreview: false and missing toPayAmount
    let mut items = IndexMap::new();
    items.insert(milk(), 1);
    let rules = Rules {
        address_id: HOME.to_string(),
        budget: 500.0,
    };
    let cart = z.review(&items, &rules).unwrap();
    assert_eq!(
        cart.problems,
        vec![
            "the shop did not show the bill",
            "could not read the amount to pay",
        ]
    );
    assert!(cart.cod);

    // review with deliverable: false and missing toPayAmount
    *mode.lock().unwrap() = "undeliverable".to_string();
    let cart = z.review(&items, &rules).unwrap();
    assert_eq!(
        cart.problems,
        vec![
            "the shop can't deliver there right now",
            "could not read the amount to pay",
        ]
    );

    // past_orders skips FAILED, parses product_name/productName, and deduplicates across pages.
    let past = z.past_orders(20, 3);
    assert_eq!(past, vec![("Brown Bread".to_string(), 2)]);
}

#[test]
fn list_saved_addresses_and_search_products_redact_refusal_text_from_logs() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    let secret_address = "Villa 42 Private Lane";
    let secret_query = "sensitive prescription item";
    {
        let mut st = fake.state.lock().unwrap();
        st.refusals.insert(
            "list_saved_addresses".to_string(),
            format!("Blocked address {secret_address}"),
        );
        st.refusals.insert(
            "search_products".to_string(),
            format!("No results for {secret_query}"),
        );
    }

    let mut z = open_session(&login_file, &fake).unwrap();
    let (_, logged) = capture_logs(|| {
        let err = z.addresses().unwrap_err();
        assert_eq!(err.logged, "list_saved_addresses refused");
        let err = z.search(secret_query, 5).unwrap_err();
        assert_eq!(err.logged, "search_products refused");
    });

    for tool in ["list_saved_addresses", "search_products"] {
        let entry = logged
            .iter()
            .find(|m| m.get("tool").map(String::as_str) == Some(tool))
            .unwrap_or_else(|| panic!("expected log for {tool}"));
        assert!(
            !entry.contains_key("said"),
            "refusal text leaked for {tool}: {entry:?}"
        );
    }
    assert!(
        !logged
            .iter()
            .flat_map(|m| m.values())
            .any(|v| v.contains(secret_address) || v.contains(secret_query)),
        "PII leaked into logs: {logged:?}"
    );
}

struct DeleteOnTokenHttp {
    inner: FakeZepto,
    login_file: PathBuf,
    delete_on_token: bool,
    seen_limits: Mutex<Vec<usize>>,
}

impl HttpClient for DeleteOnTokenHttp {
    fn send(&self, _req: &HttpRequest) -> Result<HttpResponse, HttpError> {
        panic!("expected shop requests to use send_limited");
    }

    fn send_limited(&self, req: &HttpRequest, max_bytes: usize) -> Result<HttpResponse, HttpError> {
        self.seen_limits.lock().unwrap().push(max_bytes);
        let resp = self.inner.send(req);
        if self.delete_on_token && req.url.ends_with("/token") {
            let _ = std::fs::remove_file(&self.login_file);
        }
        resp
    }
}

#[test]
fn renew_skips_writing_when_login_file_deleted_mid_refresh_and_sets_0600_lock() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let fake = FakeZepto::new();
    let login_file = setup_login(dir.path(), &fake);

    // 1. Login deleted while /token refresh is in flight -> NOT_CONNECTED, file not recreated.
    let http = Arc::new(DeleteOnTokenHttp {
        inner: fake.clone(),
        login_file: login_file.clone(),
        delete_on_token: true,
        seen_limits: Mutex::new(Vec::new()),
    });
    let mut z =
        ZeptoSession::open_with_confirm_delay(&login_file, http.clone(), Duration::ZERO).unwrap();
    fake.state.lock().unwrap().expired = true;
    let err = z.deliver_to(HOME).unwrap_err();
    assert_eq!(err.text, NOT_CONNECTED);
    assert!(
        !login_file.exists(),
        "renew_now must not recreate deleted session.json"
    );

    let lock_mode = std::fs::metadata(login_file.with_extension("lock"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(lock_mode, 0o600);
    assert!(
        http.seen_limits
            .lock()
            .unwrap()
            .iter()
            .all(|&n| n == MAX_API_BODY_BYTES)
    );

    // 2. Login already deleted before renewal -> NOT_CONNECTED without calling /token.
    let dir2 = tempfile::tempdir().unwrap();
    let fake2 = FakeZepto::new();
    let login_file2 = setup_login(dir2.path(), &fake2);
    let mut z2 = open_session(&login_file2, &fake2).unwrap();
    let refresh_before = fake2.state.lock().unwrap().refresh.clone();
    std::fs::remove_file(&login_file2).unwrap();
    fake2.state.lock().unwrap().expired = true;
    let err2 = z2.deliver_to(HOME).unwrap_err();
    assert_eq!(err2.text, NOT_CONNECTED);
    assert!(!login_file2.exists());
    assert_eq!(fake2.state.lock().unwrap().refresh, refresh_before);
}

#[test]
fn oversized_shop_response_is_rejected_as_not_answering() {
    let http = Arc::new(ScriptedHttp {
        handler: Box::new(|_| {
            Ok(HttpResponse {
                status: 200,
                headers: HashMap::new(),
                body: vec![b' '; MAX_API_BODY_BYTES + 1],
            })
        }),
    });
    assert!(!shop::reachable(http.as_ref()));

    let mut login = ZeptoLogin::new(http);
    let err = login.request_otp("9999999999").unwrap_err();
    assert_eq!(err.text, NOT_ANSWERING);
}
