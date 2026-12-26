use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use pantry::accounts::{Accounts, Household, HouseholdUpdate};
use pantry::catalog::{Choice, Product, Qty};
use pantry::orders::{Outcome, check, line, order, priced, rules, unusual, usual_pack};
use pantry::shop::{Address, Cart, Rules, ShopError, ShopFactory, ShopSession, Stock};

const ADMIN: i64 = 1;
const USER: i64 = 42;

fn prod(name: &str, size: &str, url: &str, price: &str) -> Product {
    Product {
        name: name.to_string(),
        size: size.to_string(),
        url: url.to_string(),
        price: price.to_string(),
        image: String::new(),
        mrp: String::new(),
        family: String::new(),
    }
}

fn prod_family(name: &str, size: &str, url: &str, price: &str, family: &str) -> Product {
    Product {
        family: family.to_string(),
        ..prod(name, size, url, price)
    }
}

fn one(p: Product) -> Choice {
    Choice::new(p.name.clone(), vec![p])
}

fn setup_household(dir: &Path) -> (Accounts, Household) {
    let accounts = Accounts::new(dir, ADMIN);
    accounts.allow(USER);
    let session = dir.join("state.json");
    fs::write(&session, "{}").unwrap();
    let hh = accounts.connect(USER, "Asha", "addr-home", "Home: T6/503, MG Road", &session);
    for item in ["bread", "milk"] {
        let title = format!("{}{}", item[..1].to_uppercase(), &item[1..]);
        hh.catalog().learn(
            item,
            &one(prod(
                &title,
                "1 pc",
                &format!("https://shop.example/pn/{item}/pvid/{item}"),
                "₹60",
            )),
            None,
        );
    }
    (accounts, hh)
}

type PlaceHook = Box<dyn FnMut(&Rules, bool) -> Result<Option<String>, ShopError> + Send>;
type ConfirmHook = Box<dyn FnMut(Option<&str>) -> bool + Send>;
type ReviewHook = Box<dyn FnMut(&IndexMap<Product, i64>, &Rules) -> Result<Cart, ShopError> + Send>;

struct MockState {
    opened: usize,
    open_err: Option<ShopError>,
    deliver_err: Option<ShopError>,
    delivered_to: Vec<String>,
    unit: f64,
    cod: bool,
    gone: HashSet<String>,
    why: String,
    limits: HashMap<String, i64>,
    live_prices: HashMap<String, String>,
    search_results: Vec<Product>,
    search_err: Option<ShopError>,
    cart: IndexMap<Product, i64>,
    fill_calls: usize,
    fill_err: Option<ShopError>,
    orders: usize,
    placed_to: Vec<String>,
    placed_cod: Vec<bool>,
    review_hook: Option<ReviewHook>,
    place_hook: Option<PlaceHook>,
    confirm_hook: Option<ConfirmHook>,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            opened: 0,
            open_err: None,
            deliver_err: None,
            delivered_to: Vec::new(),
            unit: 60.0,
            cod: false,
            gone: HashSet::new(),
            why: "out of stock".to_string(),
            limits: HashMap::new(),
            live_prices: HashMap::new(),
            search_results: Vec::new(),
            search_err: None,
            cart: IndexMap::new(),
            fill_calls: 0,
            fill_err: None,
            orders: 0,
            placed_to: Vec::new(),
            placed_cod: Vec::new(),
            review_hook: None,
            place_hook: None,
            confirm_hook: None,
        }
    }
}

#[derive(Clone, Default)]
struct MockShopFactory {
    state: Arc<Mutex<MockState>>,
}

impl MockShopFactory {
    fn state(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.state.lock().unwrap()
    }
}

struct MockShopSession {
    state: Arc<Mutex<MockState>>,
}

impl ShopFactory for MockShopFactory {
    fn open(&self, _login_file: &Path) -> Result<Box<dyn ShopSession>, ShopError> {
        let mut s = self.state.lock().unwrap();
        s.opened += 1;
        if let Some(err) = s.open_err.clone() {
            return Err(err);
        }
        Ok(Box::new(MockShopSession {
            state: self.state.clone(),
        }))
    }
}

impl ShopSession for MockShopSession {
    fn addresses(&mut self) -> Result<Vec<Address>, ShopError> {
        Ok(vec![
            Address {
                id: "addr-home".into(),
                label: "Home".into(),
                line: "T6/503, MG Road".into(),
            },
            Address {
                id: "addr-work".into(),
                label: "Work".into(),
                line: "Tower 3".into(),
            },
        ])
    }

    fn deliver_to(&mut self, address_id: &str) -> Result<Address, ShopError> {
        let mut s = self.state.lock().unwrap();
        if let Some(err) = s.deliver_err.clone() {
            return Err(err);
        }
        s.delivered_to.push(address_id.to_string());
        Ok(Address {
            id: address_id.to_string(),
            label: "Home".into(),
            line: "T6/503, MG Road".into(),
        })
    }

    fn search(&mut self, _query: &str, limit: usize) -> Result<Vec<Product>, ShopError> {
        let s = self.state.lock().unwrap();
        if let Some(err) = s.search_err.clone() {
            return Err(err);
        }
        Ok(s.search_results.iter().take(limit).cloned().collect())
    }

    fn stock(&mut self, product: &Product) -> Result<Stock, ShopError> {
        let s = self.state.lock().unwrap();
        if s.gone.contains(&product.name) || s.gone.contains(&product.label()) {
            return Ok(Stock::Unavailable(s.why.clone()));
        }
        let limit = s.limits.get(&product.label()).copied().unwrap_or(9);
        Ok(Stock::Available(limit))
    }

    fn price(&self, product: &Product) -> String {
        let s = self.state.lock().unwrap();
        s.live_prices
            .get(product.variant())
            .cloned()
            .unwrap_or_default()
    }

    fn fill(&mut self, items: &IndexMap<Product, i64>) -> Result<(), ShopError> {
        let mut s = self.state.lock().unwrap();
        s.fill_calls += 1;
        if let Some(err) = s.fill_err.clone() {
            return Err(err);
        }
        s.cart = items.clone();
        Ok(())
    }

    fn review(
        &mut self,
        expected: &IndexMap<Product, i64>,
        rules: &Rules,
    ) -> Result<Cart, ShopError> {
        let mut s = self.state.lock().unwrap();
        assert_eq!(&s.cart, expected);
        if let Some(mut hook) = s.review_hook.take() {
            drop(s);
            let res = hook(expected, rules);
            self.state.lock().unwrap().review_hook = Some(hook);
            return res;
        }
        let total = s.unit * expected.values().sum::<i64>() as f64;
        let price_str = format!("₹{}", pantry::fmt::fmt_g(s.unit));
        let prices: IndexMap<Product, String> = expected
            .keys()
            .map(|p| (p.clone(), price_str.clone()))
            .collect();
        let problems = rules.over(total).into_iter().collect();
        Ok(Cart {
            total: Some(total),
            item_total: total,
            problems,
            cod: s.cod,
            prices,
        })
    }

    fn place(&mut self, rules: &Rules, cod: bool) -> Result<Option<String>, ShopError> {
        let hook = self.state.lock().unwrap().place_hook.take();
        if let Some(mut hook) = hook {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(rules, cod)));
            self.state.lock().unwrap().place_hook = Some(hook);
            match res {
                Ok(out) => return out,
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        let mut s = self.state.lock().unwrap();
        s.orders += 1;
        s.placed_to.push(rules.address_id.clone());
        s.placed_cod.push(cod);
        Ok(Some(format!("ord-{}", s.orders)))
    }

    fn confirm(&mut self, placed: Option<&str>) -> bool {
        let hook = self.state.lock().unwrap().confirm_hook.take();
        if let Some(mut hook) = hook {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(placed)));
            self.state.lock().unwrap().confirm_hook = Some(hook);
            match res {
                Ok(out) => return out,
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        let s = self.state.lock().unwrap();
        placed == Some(format!("ord-{}", s.orders).as_str())
    }

    fn past_orders(&mut self, _limit: usize, _pages: usize) -> Vec<(String, i64)> {
        Vec::new()
    }
}

#[test]
fn outcome_result_precedence() {
    assert_eq!(Outcome::default().result(), "blocked");

    let mut o = Outcome::default();
    o.questions.insert("milk".into(), "q".into());
    assert_eq!(o.result(), "asking");

    o.asking_first = true;
    assert_eq!(o.result(), "asking first");

    o.held = true;
    assert_eq!(o.result(), "held");

    o.waiting = true;
    assert_eq!(o.result(), "waiting");

    o.unconfirmed = true;
    assert_eq!(o.result(), "unconfirmed");

    o.placed = true;
    assert_eq!(o.result(), "placed");
}

#[test]
fn rules_reflects_override_address_and_spent_today() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());

    assert_eq!(
        rules(&hh),
        Rules {
            address_id: "addr-home".into(),
            budget: 1000.0,
        }
    );

    let id1 = hh.ledger().begin(&[("bread".into(), Qty::Packs(2))], 120.0);
    hh.ledger().finish(&id1, "placed");
    let id2 = hh.ledger().begin(&[("milk".into(), Qty::Packs(1))], 80.0);
    hh.ledger().finish(&id2, "unknown");
    let id3 = hh.ledger().begin(&[("egg".into(), Qty::Packs(1))], 50.0);
    hh.ledger().finish(&id3, "failed");
    hh.ledger().set_address(Some(("addr-work", "Work")));

    assert_eq!(
        rules(&hh),
        Rules {
            address_id: "addr-work".into(),
            budget: 800.0,
        }
    );
}

#[test]
fn check_delivers_to_saved_address_and_propagates_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    let shop = MockShopFactory::default();

    check(&hh, &shop).unwrap();
    assert_eq!(shop.state().opened, 1);
    assert_eq!(shop.state().delivered_to, vec!["addr-home"]);

    shop.state().deliver_err = Some(ShopError::new("login expired"));
    let err = check(&hh, &shop).unwrap_err();
    assert_eq!(err.text, "login expired");
}

#[test]
fn line_formats_multiple_sizes_cost_and_note() {
    let amul_1l = prod("Amul Cow Milk 1 l", "1 l", "/pn/a/pvid/1", "₹70");
    let amul_500 = prod("Amul Cow Milk", "500 ml", "/pn/a/pvid/2", "₹36");
    let dairy_1l = prod("Mother Dairy Cow Milk", "1 l", "/pn/d/pvid/3", "₹68");

    let mut take = IndexMap::new();
    take.insert(amul_1l.clone(), 1);
    take.insert(amul_500.clone(), 2);
    take.insert(dairy_1l, 1);

    assert_eq!(
        line("cow milk", &Qty::Amount("3 l".into()), &take, ""),
        "Cow milk 3 l: Amul Cow Milk 1 l ×1 + 500 ml ×2 + Mother Dairy Cow Milk 1 l ×1 · ₹210"
    );

    let mut single = IndexMap::new();
    single.insert(amul_1l, 1);
    assert_eq!(
        line(
            "cow milk",
            &Qty::Amount("2 l".into()),
            &single,
            "1 l of 2 l: all the shop allows"
        ),
        "Cow milk 2 l: Amul Cow Milk 1 l ×1 · ₹70  (1 l of 2 l: all the shop allows)"
    );

    let unpriced = prod("Milk", "1 pc", "/pn/m/pvid/1", "");
    let mut take_unpriced = IndexMap::new();
    take_unpriced.insert(unpriced, 2);
    assert_eq!(
        line("milk", &Qty::Packs(2), &take_unpriced, ""),
        "Milk ×2: Milk 1 pc ×2"
    );
}

#[test]
fn priced_returns_rows_total_and_unpriced_count() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    hh.catalog().learn(
        "bread",
        &one(prod(
            "Harvest Gold",
            "400 g",
            "https://shop.example/bread",
            "₹45",
        )),
        None,
    );
    hh.catalog().learn(
        "milk",
        &one(prod("Milk", "1 pc", "https://shop.example/milk/2", "")),
        None,
    );
    hh.ledger().set_basket(&[
        ("bread".into(), Qty::Packs(2)),
        ("milk".into(), Qty::Packs(1)),
        ("jam".into(), Qty::Packs(1)),
    ]);

    let (rows, total, unpriced) = priced(&hh);
    assert_eq!(
        rows,
        vec![
            (
                "Bread ×2: Harvest Gold 400 g ×2 · ₹90".to_string(),
                Some(90.0)
            ),
            ("Milk ×1: Milk 1 pc ×1".to_string(), None),
            ("jam ×1".to_string(), None),
        ]
    );
    assert_eq!(total, 90.0);
    assert_eq!(unpriced, 2);

    // Unmeasured size note when an amount is asked for a pack-only item.
    hh.ledger()
        .set_basket(&[("milk".into(), Qty::Amount("2 l".into()))]);
    let (rows, _, _) = priced(&hh);
    assert_eq!(
        rows[0].0,
        "Milk 2 l: Milk 1 pc ×1  (its size doesn't say how much makes 2 l)"
    );
}

#[test]
fn usual_pack_picks_most_used_size_and_none_for_counts() {
    let half = prod_family("Amul Cow Milk", "500 ml", "/pvid/500", "₹36", "amul");
    let litre = prod_family("Amul Cow Milk", "1 l", "/pvid/1000", "₹70", "amul");
    let choice = Choice::new("Amul Cow Milk", vec![half.clone(), litre.clone()]);

    assert_eq!(usual_pack(&choice, &Qty::Packs(2)), None);
    assert_eq!(usual_pack(&choice, &Qty::Amount("1 kg".into())), None);
    assert_eq!(
        usual_pack(&choice, &Qty::Amount("2 l".into())),
        Some(litre.clone())
    );
    // 1.5 l = 500 ml x1 + 1 l x1 (tie): matches Python max() by keeping first entry (500 ml).
    assert_eq!(
        usual_pack(&choice, &Qty::Amount("1.5 l".into())),
        Some(half)
    );
}

#[test]
fn unusual_checks_first_order_and_history_thresholds() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    let litre = prod_family("Amul Cow Milk", "1 l", "/pvid/1000", "₹70", "amul");
    hh.catalog()
        .learn("cow milk", &Choice::new("Amul Cow Milk", vec![litre]), None);

    // Never bought: threshold is 3 * 3 * pack = 9 packs / 9 l.
    assert_eq!(unusual(&hh, "unknown", &Qty::Packs(50)), None);
    assert_eq!(unusual(&hh, "bread", &Qty::Packs(9)), None);
    assert_eq!(unusual(&hh, "bread", &Qty::Packs(10)), Some(Qty::Packs(1)));
    assert_eq!(unusual(&hh, "cow milk", &Qty::Amount("9 l".into())), None);
    assert_eq!(
        unusual(&hh, "cow milk", &Qty::Amount("10 l".into())),
        Some(Qty::Amount("1 l".into()))
    );

    // Bought 2 l before: threshold is 3 * 2 l = 6 l.
    let id = hh
        .ledger()
        .begin(&[("cow milk".into(), Qty::Amount("2 l".into()))], 140.0);
    hh.ledger().finish(&id, "placed");
    assert_eq!(unusual(&hh, "cow milk", &Qty::Amount("6 l".into())), None);
    assert_eq!(
        unusual(&hh, "cow milk", &Qty::Amount("7 l".into())),
        Some(Qty::Amount("2 l".into()))
    );

    // Even-count median with round-half-to-even (median of [2 l, 3 l] = 2.5 l -> 2 packs).
    let id2 = hh
        .ledger()
        .begin(&[("cow milk".into(), Qty::Amount("3 l".into()))], 210.0);
    hh.ledger().finish(&id2, "placed");
    assert_eq!(
        unusual(&hh, "cow milk", &Qty::Packs(10)),
        Some(Qty::Packs(2))
    );
}

#[test]
fn order_hold_and_ordering_off_estimate_without_opening_shop() {
    let dir = tempfile::tempdir().unwrap();
    let (accounts, hh) = setup_household(dir.path());
    let shop = MockShopFactory::default();

    // Below min_order -> waiting, estimated, shop never opened.
    let out = order(&hh, &[("bread".into(), Qty::Packs(1))], "hold", &shop).unwrap();
    assert_eq!(out.result(), "waiting");
    assert!(out.waiting && out.estimated && !out.held);
    assert_eq!(out.item_total, 60.0);
    assert_eq!(shop.state().opened, 0);
    assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(1))]);

    // Reaching min_order -> held, estimated, shop still never opened.
    let out = order(&hh, &[("milk".into(), Qty::Packs(1))], "hold", &shop).unwrap();
    assert_eq!(out.result(), "held");
    assert!(out.held && out.estimated && !out.waiting);
    assert_eq!(out.item_total, 120.0);
    assert_eq!(shop.state().opened, 0);

    // Unpriced item prevents `waiting` even if known total < min_order.
    hh.ledger().set_basket(&[]);
    hh.catalog().learn(
        "jam",
        &one(prod("Jam", "1 pc", "https://shop.example/jam", "")),
        None,
    );
    let out = order(&hh, &[("jam".into(), Qty::Packs(1))], "hold", &shop).unwrap();
    assert_eq!(out.result(), "held");
    assert!(out.held && !out.waiting);

    // place_orders = false: "hold" and "due" return asking_first without opening shop.
    hh.ledger().set_basket(&[]);
    accounts.update(
        &hh.id,
        HouseholdUpdate {
            place_orders: Some(false),
            ..Default::default()
        },
    );
    let hh = accounts.get(&hh.id).unwrap();
    let out = order(&hh, &[("bread".into(), Qty::Packs(2))], "hold", &shop).unwrap();
    assert_eq!(out.result(), "asking first");
    assert!(out.asking_first && out.estimated);
    assert_eq!(shop.state().opened, 0);

    let out = order(&hh, &[], "due", &shop).unwrap();
    assert_eq!(out.result(), "asking first");
    assert_eq!(shop.state().opened, 0);

    // "now" still places even with place_orders = false.
    let out = order(&hh, &[], "now", &shop).unwrap();
    assert_eq!(out.result(), "placed");
    assert!(out.placed);
    assert_eq!(shop.state().opened, 1);
    assert_eq!(shop.state().orders, 1);
}

#[test]
fn order_daily_cap_used_up_and_over_limit_on_hold() {
    let dir = tempfile::tempdir().unwrap();
    let (accounts, hh) = setup_household(dir.path());
    let shop = MockShopFactory::default();

    // Daily cap of ₹100 with ₹120 estimate on hold -> over_limit blocked without opening shop.
    accounts.update(
        &hh.id,
        HouseholdUpdate {
            daily_cap: Some(100.0),
            ..Default::default()
        },
    );
    let hh = accounts.get(&hh.id).unwrap();
    let out = order(&hh, &[("bread".into(), Qty::Packs(2))], "hold", &shop).unwrap();
    assert_eq!(out.result(), "blocked");
    assert!(out.over_limit && out.estimated);
    assert_eq!(
        out.problems,
        vec!["₹120 is more than what is left of today's limit (₹100)"]
    );
    assert_eq!(shop.state().opened, 0);
    assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(2))]);

    // Budget completely used up -> blocked before even pricing.
    let id = hh.ledger().begin(&[("milk".into(), Qty::Packs(2))], 100.0);
    hh.ledger().finish(&id, "placed");
    let out = order(&hh, &[], "now", &shop).unwrap();
    assert_eq!(out.result(), "blocked");
    assert!(out.over_limit);
    assert_eq!(out.problems, vec!["today's limit of ₹100 is used up"]);
    assert_eq!(shop.state().opened, 0);
}

#[test]
fn order_happy_path_wallet_cod_address_override_and_reprice() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    let shop = MockShopFactory::default();
    shop.state().unit = 65.0;
    shop.state().cod = false;
    hh.ledger().set_address(Some(("addr-work", "Work")));

    let out = order(
        &hh,
        &[
            ("bread".into(), Qty::Packs(2)),
            ("milk".into(), Qty::Packs(1)),
        ],
        "due",
        &shop,
    )
    .unwrap();
    assert_eq!(out.result(), "placed");
    assert!(out.placed && !out.unconfirmed && !out.cod);
    assert_eq!(out.total, Some(195.0));
    assert_eq!(out.item_total, 195.0);
    assert_eq!(
        out.lines,
        vec![
            "Bread ×2: Bread 1 pc ×2 · ₹130",
            "Milk ×1: Milk 1 pc ×1 · ₹65",
        ]
    );
    assert_eq!(shop.state().opened, 1);
    assert_eq!(shop.state().delivered_to, vec!["addr-work"]);
    assert_eq!(shop.state().placed_to, vec!["addr-work"]);
    assert_eq!(shop.state().placed_cod, vec![false]);
    assert!(hh.ledger().basket().is_empty());
    assert_eq!(hh.ledger().address(), None);
    assert_eq!(hh.catalog().choices("bread")[0].sizes[0].price, "₹65");
    assert_eq!(hh.ledger().orders().len(), 1);
    assert_eq!(hh.ledger().orders()[0].status, "placed");
    assert_eq!(
        hh.ledger().orders()[0].items,
        vec![
            ("bread".into(), Qty::Packs(2)),
            ("milk".into(), Qty::Packs(1))
        ]
    );

    // COD placement uses default address once override cleared.
    shop.state().cod = true;
    let out = order(&hh, &[("bread".into(), Qty::Packs(2))], "now", &shop).unwrap();
    assert!(out.placed && out.cod);
    assert_eq!(shop.state().placed_to, vec!["addr-work", "addr-home"]);
    assert_eq!(shop.state().placed_cod, vec![false, true]);
}

#[test]
fn order_zero_double_order_invariant_on_place_error_and_panic() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());

    // 1. place() returns ShopError, confirm() returns false -> unconfirmed, ledger="unknown", never Err.
    //    Also assert inside place() that ledger already has status="placing" and ordered items removed.
    {
        let shop = MockShopFactory::default();
        shop.state().gone.insert("Milk".into());
        let hh_in_hook = hh.clone();
        shop.state().place_hook = Some(Box::new(move |_rules, _cod| {
            assert!(hh_in_hook.ledger().placing());
            assert_eq!(
                hh_in_hook.ledger().basket(),
                vec![("milk".to_string(), Qty::Packs(1))]
            );
            Err(ShopError::new("the shop is not answering"))
        }));

        let out = order(
            &hh,
            &[
                ("bread".into(), Qty::Packs(2)),
                ("milk".into(), Qty::Packs(1)),
            ],
            "now",
            &shop,
        )
        .unwrap();
        assert_eq!(out.result(), "unconfirmed");
        assert!(!out.placed && out.unconfirmed);
        assert_eq!(out.problems, vec!["the shop is not answering"]);
        assert_eq!(
            out.unavailable.get("milk").map(String::as_str),
            Some("out of stock")
        );
        assert!(!hh.ledger().placing());
        assert_eq!(hh.ledger().orders().last().unwrap().status, "unknown");
        assert_eq!(hh.ledger().basket(), vec![("milk".into(), Qty::Packs(1))]);
    }

    // 2. place() panics (unexpected runtime error), confirm() still runs and returns false -> unknown.
    {
        hh.ledger().set_basket(&[]);
        let shop = MockShopFactory::default();
        let confirm_called = Arc::new(Mutex::new(false));
        let confirm_flag = confirm_called.clone();
        shop.state().place_hook = Some(Box::new(|_, _| panic!("boom")));
        shop.state().confirm_hook = Some(Box::new(move |placed| {
            *confirm_flag.lock().unwrap() = true;
            assert_eq!(placed, None);
            false
        }));

        let out = order(&hh, &[("bread".into(), Qty::Packs(2))], "now", &shop).unwrap();
        assert!(*confirm_called.lock().unwrap());
        assert_eq!(out.result(), "unconfirmed");
        assert!(!out.placed && out.unconfirmed);
        assert_eq!(
            out.problems,
            vec!["the shop stopped answering while placing it"]
        );
        assert_eq!(hh.ledger().orders().last().unwrap().status, "unknown");
        assert!(hh.ledger().basket().is_empty());
    }

    // 3. place() errors, but confirm() sees the order went through -> placed, problems empty.
    {
        let shop = MockShopFactory::default();
        shop.state().place_hook = Some(Box::new(|_, _| Err(ShopError::new("timeout"))));
        shop.state().confirm_hook = Some(Box::new(|_| true));

        let out = order(&hh, &[("bread".into(), Qty::Packs(2))], "now", &shop).unwrap();
        assert_eq!(out.result(), "placed");
        assert!(out.placed && !out.unconfirmed);
        assert!(out.problems.is_empty());
        assert_eq!(hh.ledger().orders().last().unwrap().status, "placed");
    }

    // 4. place() succeeds, confirm() panics -> caught, unconfirmed, ledger="unknown".
    {
        let shop = MockShopFactory::default();
        shop.state().confirm_hook = Some(Box::new(|_| panic!("history read failed")));

        let out = order(&hh, &[("bread".into(), Qty::Packs(2))], "now", &shop).unwrap();
        assert_eq!(out.result(), "unconfirmed");
        assert!(!out.placed && out.unconfirmed);
        assert!(out.problems.is_empty());
        assert_eq!(hh.ledger().orders().last().unwrap().status, "unknown");
    }

    // 5. Failure BEFORE begin() (e.g. fill error) propagates Err and keeps items in basket.
    {
        let shop = MockShopFactory::default();
        shop.state().fill_err = Some(ShopError::new("shop unreachable"));
        let err = order(&hh, &[("bread".into(), Qty::Packs(2))], "now", &shop).unwrap_err();
        assert_eq!(err.text, "shop unreachable");
        assert!(!hh.ledger().placing());
        assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(2))]);
    }
}

#[test]
fn order_lower_shop_total_reprices_and_waits_when_due_but_places_when_now() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    let shop = MockShopFactory::default();
    shop.state().unit = 45.0;

    // Catalog says ₹60 each (₹120), shop says ₹45 each (₹90 < ₹100 min_order).
    let out = order(
        &hh,
        &[
            ("bread".into(), Qty::Packs(1)),
            ("milk".into(), Qty::Packs(1)),
        ],
        "due",
        &shop,
    )
    .unwrap();
    assert_eq!(out.result(), "waiting");
    assert!(out.waiting && !out.estimated && !out.placed);
    assert_eq!(out.item_total, 90.0);
    assert_eq!(shop.state().orders, 0);
    assert_eq!(
        hh.ledger().basket(),
        vec![
            ("bread".into(), Qty::Packs(1)),
            ("milk".into(), Qty::Packs(1))
        ]
    );
    // Catalog was repriced so priced() now sees ₹90.
    let (_, est_total, unpriced) = priced(&hh);
    assert_eq!((est_total, unpriced), (90.0, 0));

    // "now" bypasses min_order.
    let out = order(&hh, &[], "now", &shop).unwrap();
    assert_eq!(out.result(), "placed");
    assert!(out.placed);
    assert_eq!(out.total, Some(90.0));
}

#[test]
fn order_partial_oos_no_choice_saved_and_all_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    let shop = MockShopFactory::default();
    shop.state().gone.insert("Milk".into());
    shop.state().why = "the shop no longer sells this".into();

    let out = order(
        &hh,
        &[
            ("bread".into(), Qty::Packs(2)),
            ("milk".into(), Qty::Packs(1)),
            ("unsaved".into(), Qty::Packs(1)),
        ],
        "now",
        &shop,
    )
    .unwrap();
    assert!(out.placed);
    assert_eq!(
        out.unavailable.get("milk").map(String::as_str),
        Some("the shop no longer sells this")
    );
    assert_eq!(
        out.unavailable.get("unsaved").map(String::as_str),
        Some("no choice saved")
    );
    assert_eq!(
        hh.ledger().basket(),
        vec![
            ("milk".into(), Qty::Packs(1)),
            ("unsaved".into(), Qty::Packs(1)),
        ]
    );
    assert_eq!(
        hh.ledger().orders()[0].items,
        vec![("bread".into(), Qty::Packs(2))]
    );

    // Ordering only unavailable items blocks before calling fill/review/place.
    let out = order(&hh, &[], "now", &shop).unwrap();
    assert_eq!(out.result(), "blocked");
    assert_eq!(
        out.problems,
        vec!["none of the items can be added right now"]
    );
    assert_eq!(shop.state().fill_calls, 1);
}

#[test]
fn order_per_order_limit_note_and_unseen_size_discovery_and_huge_size() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    let shop = MockShopFactory::default();

    // 1. Per-order limit note.
    shop.state().limits.insert("Bread (1 pc)".into(), 2);
    let out = order(
        &hh,
        &[
            ("bread".into(), Qty::Packs(3)),
            ("milk".into(), Qty::Packs(1)),
        ],
        "now",
        &shop,
    )
    .unwrap();
    assert!(out.placed);
    assert_eq!(
        out.lines[0],
        "Bread ×3: Bread 1 pc ×2 · ₹120  (2 packs of 3 packs: all the shop allows)"
    );

    // 2. Discover unseen 500 ml size via search() when 1 l is limited to 1.
    let amul_500 = prod_family("Amul Cow Milk", "500 ml", "/pvid/amul-500", "₹36", "amul");
    let amul_1l = prod_family("Amul Cow Milk", "1 l", "/pvid/amul-1000", "₹70", "amul");
    let dairy = prod_family("Mother Dairy", "1 l", "/pvid/md-1000", "₹68", "md");
    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", vec![amul_1l.clone()]),
        None,
    );
    shop.state().limits.insert(amul_1l.label(), 1);
    shop.state().search_results = vec![amul_500.clone(), amul_1l.clone(), dairy];
    shop.state()
        .live_prices
        .insert(amul_500.variant().to_string(), "₹36".into());
    shop.state()
        .live_prices
        .insert(amul_1l.variant().to_string(), "₹70".into());

    let out = order(
        &hh,
        &[("cow milk".into(), Qty::Amount("2 l".into()))],
        "now",
        &shop,
    )
    .unwrap();
    assert!(out.placed);
    assert_eq!(
        out.lines,
        vec!["Cow milk 2 l: Amul Cow Milk 1 l ×1 + 500 ml ×2 · ₹180"]
    );
    assert_eq!(shop.state().cart.get(&amul_1l), Some(&1));
    assert_eq!(shop.state().cart.get(&amul_500), Some(&2));

    // 3. Search error falls back gracefully to saved sizes; huge pack yields "no size on sale comes near it".
    let five_l = prod("Oil", "5 l", "/pvid/oil-5l", "₹600");
    hh.catalog().learn("oil", &one(five_l), None);
    shop.state().search_err = Some(ShopError::new("search failed"));
    let out = order(
        &hh,
        &[("oil".into(), Qty::Amount("300 ml".into()))],
        "now",
        &shop,
    )
    .unwrap();
    assert_eq!(out.result(), "blocked");
    assert_eq!(
        out.unavailable.get("oil").map(String::as_str),
        Some("no size on sale comes near it")
    );
}

#[test]
fn order_two_items_same_variant_summed_in_cart() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    let amul_500 = prod_family("Amul Cow Milk", "500 ml", "/pvid/amul-500", "₹36", "amul");
    let amul_1l = prod_family("Amul Cow Milk", "1 l", "/pvid/amul-1000", "₹70", "amul");
    let mut amul_500_old_price = amul_500.clone();
    amul_500_old_price.price = "₹35".into();

    hh.catalog().learn(
        "cow milk",
        &Choice::new("Amul Cow Milk", vec![amul_500.clone(), amul_1l]),
        None,
    );
    hh.catalog().learn(
        "dahi milk",
        &Choice::new("Amul Cow Milk", vec![amul_500_old_price]),
        None,
    );

    let shop = MockShopFactory::default();
    let out = order(
        &hh,
        &[
            ("cow milk".into(), Qty::Amount("500 ml".into())),
            ("dahi milk".into(), Qty::Packs(1)),
        ],
        "now",
        &shop,
    )
    .unwrap();
    assert!(out.placed);
    let state = shop.state();
    assert_eq!(state.cart.len(), 1);
    let (cart_prod, &cart_qty) = state.cart.iter().next().unwrap();
    assert_eq!(cart_prod.variant(), amul_500.variant());
    assert_eq!(cart_qty, 2);
}

#[test]
fn order_secondary_choice_ask_accept_reject_and_oos_wording() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    let amul_1l = prod_family("Amul Cow Milk", "1 l", "/pvid/amul-1000", "₹70", "amul");
    let dairy_1l = prod_family(
        "Mother Dairy Cow Milk",
        "1 l",
        "/pvid/md-1000",
        "₹68",
        "dairy",
    );

    // Learn secondary first, then primary so primary is choices[0].
    hh.catalog().learn("cow milk", &one(dairy_1l.clone()), None);
    hh.catalog().learn("cow milk", &one(amul_1l.clone()), None);

    // 1. Primary partially stocked -> asks "has only 1 l today. Add ..."
    let shop = MockShopFactory::default();
    shop.state().limits.insert(amul_1l.label(), 1);
    let out = order(
        &hh,
        &[("cow milk".into(), Qty::Amount("2 l".into()))],
        "now",
        &shop,
    )
    .unwrap();
    assert_eq!(out.result(), "asking");
    assert_eq!(
        out.questions.get("cow milk").map(String::as_str),
        Some("Amul Cow Milk has only 1 l today. Add Mother Dairy Cow Milk 1 l ×1?")
    );
    assert_eq!(shop.state().fill_calls, 0);

    // 2. Primary completely OOS -> asks "is out of stock today. Add ..."
    shop.state().gone.insert(amul_1l.name.clone());
    let out = order(&hh, &[], "now", &shop).unwrap();
    assert_eq!(out.result(), "asking");
    assert_eq!(
        out.questions.get("cow milk").map(String::as_str),
        Some("Amul Cow Milk is out of stock today. Add Mother Dairy Cow Milk 1 l ×2?")
    );
    shop.state().gone.clear();

    // 3. User answers No (others[key] = false) -> orders only what first allows with note.
    hh.ledger().set_others("cow milk", false);
    let out = order(&hh, &[], "now", &shop).unwrap();
    assert_eq!(out.result(), "placed");
    assert_eq!(
        out.lines,
        vec!["Cow milk 2 l: Amul Cow Milk 1 l ×1 · ₹60  (1 l of 2 l: all the shop allows)"]
    );
    assert!(hh.ledger().others().is_empty());

    // 4. User answers Yes (others[key] = true) -> combines both choices into cart.
    hh.ledger()
        .set_basket(&[("cow milk".into(), Qty::Amount("2 l".into()))]);
    hh.ledger().set_others("cow milk", true);
    let out = order(&hh, &[], "now", &shop).unwrap();
    assert_eq!(out.result(), "placed");
    assert_eq!(
        out.lines,
        vec!["Cow milk 2 l: Amul Cow Milk 1 l ×1 + Mother Dairy Cow Milk 1 l ×1 · ₹120"]
    );
    let variants: HashMap<String, i64> = shop
        .state()
        .cart
        .iter()
        .map(|(p, &n)| (p.variant().to_string(), n))
        .collect();
    assert_eq!(variants.get(amul_1l.variant()), Some(&1));
    assert_eq!(variants.get(dairy_1l.variant()), Some(&1));
    assert!(hh.ledger().basket().is_empty());
    assert!(hh.ledger().others().is_empty());

    // 5. Three choices cascade across secondary and tertiary choices until want is met.
    let third_1l = prod_family("Nandini Cow Milk", "1 l", "/pvid/nan-1000", "₹65", "nan");
    hh.catalog().learn("cow milk", &one(third_1l.clone()), None);
    hh.catalog().learn("cow milk", &one(dairy_1l.clone()), None);
    hh.catalog().learn("cow milk", &one(amul_1l.clone()), None);
    shop.state().limits.insert(amul_1l.label(), 1);
    shop.state().limits.insert(dairy_1l.label(), 1);
    shop.state().limits.insert(third_1l.label(), 1);

    let out = order(
        &hh,
        &[("cow milk".into(), Qty::Amount("3 l".into()))],
        "now",
        &shop,
    )
    .unwrap();
    assert_eq!(out.result(), "asking");
    assert_eq!(
        out.questions.get("cow milk").map(String::as_str),
        Some(
            "Amul Cow Milk has only 1 l today. Add Mother Dairy Cow Milk 1 l ×1 + Nandini Cow Milk 1 l ×1?"
        )
    );
    hh.ledger().set_others("cow milk", true);
    let out = order(&hh, &[], "now", &shop).unwrap();
    assert_eq!(out.result(), "placed");
    assert_eq!(
        out.lines,
        vec![
            "Cow milk 3 l: Amul Cow Milk 1 l ×1 + Mother Dairy Cow Milk 1 l ×1 + Nandini Cow Milk 1 l ×1 · ₹180"
        ]
    );
}

#[test]
fn order_cart_problems_block_keep_basket_and_still_reprice() {
    let dir = tempfile::tempdir().unwrap();
    let (accounts, hh) = setup_household(dir.path());
    accounts.update(
        &hh.id,
        HouseholdUpdate {
            daily_cap: Some(150.0),
            ..Default::default()
        },
    );
    let hh = accounts.get(&hh.id).unwrap();

    let shop = MockShopFactory::default();
    shop.state().review_hook = Some(Box::new(|expected, rules| {
        let prices: IndexMap<Product, String> =
            expected.keys().map(|p| (p.clone(), "₹80".into())).collect();
        let total = 160.0;
        Ok(Cart {
            total: Some(total),
            item_total: total,
            problems: rules.over(total).into_iter().collect(),
            cod: true,
            prices,
        })
    }));

    let out = order(&hh, &[("bread".into(), Qty::Packs(2))], "now", &shop).unwrap();
    assert_eq!(out.result(), "blocked");
    assert!(!out.placed && !out.unconfirmed && out.over_limit);
    assert_eq!(
        out.problems,
        vec!["₹160 is more than what is left of today's limit (₹150)"]
    );
    assert_eq!(out.lines, vec!["Bread ×2: Bread 1 pc ×2 · ₹160"]);
    assert_eq!(hh.catalog().choices("bread")[0].sizes[0].price, "₹80");
    assert_eq!(hh.ledger().basket(), vec![("bread".into(), Qty::Packs(2))]);
    assert_eq!(shop.state().orders, 0);
}

#[test]
fn order_keeps_unredacted_problem_for_user_and_redacted_for_logs() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    let shop = MockShopFactory::default();
    shop.state().place_hook = Some(Box::new(|_, _| {
        Err(ShopError::with_logged(
            "the shop said: Flat 42B Secret Street is not serviceable",
            "the shop refused the request",
        ))
    }));
    shop.state().confirm_hook = Some(Box::new(|_| false));

    let out = order(&hh, &[("bread".into(), Qty::Packs(2))], "now", &shop).unwrap();
    assert_eq!(out.result(), "unconfirmed");
    assert_eq!(
        out.problems,
        vec!["the shop said: Flat 42B Secret Street is not serviceable"]
    );
    assert_eq!(out.logged_problems, vec!["the shop refused the request"]);
}

#[test]
fn order_fails_closed_for_non_placement_when_values() {
    let dir = tempfile::tempdir().unwrap();
    let (_, hh) = setup_household(dir.path());
    let shop = MockShopFactory::default();
    for when in ["change", "save", "unexpected"] {
        let out = order(&hh, &[("bread".into(), Qty::Packs(2))], when, &shop).unwrap();
        assert!(!out.placed);
        assert!(out.estimated);
        assert_eq!(shop.state().opened, 0);
        assert_eq!(shop.state().orders, 0);
        hh.ledger().set_basket(&[]);
    }
}
