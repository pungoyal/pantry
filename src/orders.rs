//! Order sizing, pricing, safety checks, ledger recording, and placement.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use indexmap::IndexMap;

use crate::accounts::Household;
use crate::catalog::{
    Choice, PACK, Product, Qty, amount, combine, rupees, same_product, shown, size_of,
};
use crate::fill::{MAX_PACKS, Offer, cheapest};
use crate::fmt::{capitalize_first, fmt_g, median_f64};
use crate::shop::{Rules, ShopError, ShopFactory, ShopSession, Stock};

const SEARCH_LIMIT: usize = 12;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub placed: bool,
    pub total: Option<f64>,
    pub lines: Vec<String>,
    pub unavailable: IndexMap<String, String>,
    pub questions: IndexMap<String, String>,
    pub problems: Vec<String>,
    pub logged_problems: Vec<String>,
    pub item_total: f64,
    pub waiting: bool,
    pub held: bool,
    pub asking_first: bool,
    pub unconfirmed: bool,
    pub over_limit: bool,
    pub cod: bool,
    pub estimated: bool,
}

impl Outcome {
    pub fn result(&self) -> &'static str {
        if self.placed {
            "placed"
        } else if self.unconfirmed {
            "unconfirmed"
        } else if self.waiting {
            "waiting"
        } else if self.held {
            "held"
        } else if self.asking_first {
            "asking first"
        } else if !self.questions.is_empty() {
            "asking"
        } else {
            "blocked"
        }
    }
}

pub fn rules(hh: &Household) -> Rules {
    let ledger = hh.ledger();
    let address_id = ledger
        .address()
        .map(|(id, _)| id)
        .unwrap_or_else(|| hh.address_id.clone());
    Rules {
        address_id,
        budget: hh.daily_cap - ledger.spent_today(),
    }
}

/// Also renews the login before it lapses.
pub fn check(hh: &Household, shop: &dyn ShopFactory) -> Result<(), ShopError> {
    let mut z = shop.open(&hh.state_file())?;
    z.deliver_to(&hh.address_id)?;
    Ok(())
}

fn qty_raw(qty: &Qty) -> String {
    match qty {
        Qty::Packs(n) => n.to_string(),
        Qty::Amount(s) => s.clone(),
    }
}

/// `(how much, its unit, a note when the sizes don't say)`.
fn wants(qty: &Qty, choice: &Choice) -> (i64, String, String) {
    if let Some((want, unit)) = choice.wants(qty) {
        return (want, unit, String::new());
    }
    (
        1,
        PACK.to_string(),
        format!("its size doesn't say how much makes {}", qty_raw(qty)),
    )
}

fn got(take: &IndexMap<Product, i64>, offers: &[Offer]) -> i64 {
    let sizes: HashMap<&Product, i64> = offers.iter().map(|o| (&o.product, o.size)).collect();
    take.iter()
        .map(|(p, &n)| sizes.get(p).copied().unwrap_or(0) * n)
        .sum()
}

fn format_as(value: i64, unit: &str) -> String {
    if unit == PACK {
        format!("{value} pack{}", if value != 1 { "s" } else { "" })
    } else {
        amount(value as f64, unit)
    }
}

/// `"Amul Cow Milk 1 l ×1 + 500 ml ×2 + Mother Dairy Cow Milk 1 l ×1"`
fn parts(take: &IndexMap<Product, i64>) -> String {
    let mut out = Vec::with_capacity(take.len());
    let mut last: Option<String> = None;
    for (p, &n) in take {
        let name = p.base_name();
        let prefix = if last.as_deref() == Some(name.as_str()) {
            String::new()
        } else {
            format!("{name} ")
        };
        out.push(format!("{prefix}{} ×{n}", p.size).trim().to_string());
        last = Some(name);
    }
    out.join(" + ")
}

fn cost(take: &IndexMap<Product, i64>) -> Option<f64> {
    if take.is_empty() {
        return None;
    }
    let mut total = 0.0;
    for (p, &n) in take {
        let price = rupees(&p.price).filter(|&v| v != 0.0)?;
        total += price * n as f64;
    }
    Some(total)
}

/// By the piece, only the usual pack counts.
fn sizes(choice: &Choice, unit: &str) -> Vec<Product> {
    if unit == PACK {
        choice.sizes.iter().take(1).cloned().collect()
    } else {
        choice.sizes.clone()
    }
}

/// `0`: not sold that way.
fn size_in(p: &Product, unit: &str) -> i64 {
    if unit == PACK {
        return 1;
    }
    match size_of(p) {
        Some((sz, u)) if u == unit => sz,
        _ => 0,
    }
}

/// Its sizes at the prices last seen, without the shop's limits.
fn seen(choice: &Choice, unit: &str) -> Vec<Offer> {
    sizes(choice, unit)
        .into_iter()
        .filter_map(|p| {
            let sz = size_in(&p, unit);
            (sz > 0).then(|| {
                let price = rupees(&p.price);
                Offer {
                    product: p,
                    size: sz,
                    most: MAX_PACKS,
                    price,
                }
            })
        })
        .collect()
}

/// `"Cow milk 2 l: Amul Cow Milk 1 l ×1 + 500 ml ×2 · ₹142"`
pub fn line(key: &str, qty: &Qty, take: &IndexMap<Product, i64>, note: &str) -> String {
    let mut text = format!("{} {}: {}", capitalize_first(key), shown(qty), parts(take));
    if let Some(c) = cost(take)
        && c != 0.0
    {
        text.push_str(&format!(" · ₹{}", fmt_g(c)));
    }
    if !note.is_empty() {
        text.push_str(&format!("  ({note})"));
    }
    text
}

/// The basket from the first choices at the prices last seen: `(line, amount)` rows, total, unpriced.
pub fn priced(hh: &Household) -> (Vec<(String, Option<f64>)>, f64, usize) {
    let catalog = hh.catalog();
    let mut rows = Vec::new();
    for (key, qty) in hh.ledger().basket() {
        let choices = catalog.choices(&key);
        if choices.is_empty() {
            rows.push((format!("{key} {}", shown(&qty)), None));
            continue;
        }
        let (want, unit, note) = wants(&qty, &choices[0]);
        let take = cheapest(want, &seen(&choices[0], &unit));
        let amount = cost(&take);
        rows.push((line(&key, &qty, &take, &note), amount));
    }
    let total = rows.iter().map(|(_, a)| a.unwrap_or(0.0)).sum();
    let unpriced = rows.iter().filter(|(_, a)| a.is_none()).count();
    (rows, total, unpriced)
}

/// For an amount, the size its cheapest mix uses most; `None` for a count.
pub fn usual_pack(choice: &Choice, qty: &Qty) -> Option<Product> {
    if matches!(qty, Qty::Packs(_)) {
        return None;
    }
    let (want, unit) = choice.wants(qty)?;
    let take = cheapest(want, &seen(choice, &unit));
    // Match Python's `max(take, key=take.get)`: keep the first entry attaining the maximum.
    let mut best: Option<(&Product, i64)> = None;
    for (p, &n) in &take {
        if best.is_none_or(|(_, best_n)| n > best_n) {
            best = Some((p, n));
        }
    }
    best.map(|(p, _)| p.clone())
}

/// What the household usually gets of `key`, when `qty` is more than three times that; before any
/// order, more than three times three usual packs. Else `None`.
pub fn unusual(hh: &Household, key: &str, qty: &Qty) -> Option<Qty> {
    let choices = hh.catalog().choices(key);
    let first = choices.first()?;
    let (want_val, want_unit) = first.wants(qty)?;
    let pack = first.wants(&Qty::Packs(1))?.0 as f64;
    let before: Vec<f64> = hh
        .ledger()
        .bought(key)
        .iter()
        .filter_map(|q| {
            let (v, u) = first.wants(q)?;
            (u == want_unit).then_some(v as f64)
        })
        .collect();
    let usual = median_f64(&before).unwrap_or(pack);
    let factor = if before.is_empty() { 3.0 } else { 1.0 };
    if (want_val as f64) <= 3.0 * usual * factor {
        return None;
    }
    match qty {
        Qty::Packs(_) => Some(Qty::Packs(((usual / pack).round_ties_even() as i64).max(1))),
        Qty::Amount(_) => Some(Qty::Amount(amount(usual.round_ties_even(), &want_unit))),
    }
}

/// Its sizes on sale now, also ones not seen before; and why none, if so.
fn offers(
    z: &mut dyn ShopSession,
    choice: &Choice,
    unit: &str,
) -> Result<(Vec<Offer>, Option<String>), ShopError> {
    let mut size_list = sizes(choice, unit);
    if unit != PACK {
        let found = z.search(&choice.name, SEARCH_LIMIT).unwrap_or_default();
        if let Some(first_size) = choice.sizes.first() {
            for p in found {
                if same_product(&p, first_size)
                    && size_list.iter().all(|s| p.variant() != s.variant())
                {
                    size_list.push(p);
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut why: Option<String> = None;
    for p in size_list {
        let sz = size_in(&p, unit);
        if sz == 0 {
            continue;
        }
        match z.stock(&p)? {
            Stock::Available(most) => {
                let live_price = z.price(&p);
                let price = rupees(if live_price.is_empty() {
                    p.price.as_str()
                } else {
                    live_price.as_str()
                });
                out.push(Offer {
                    product: p,
                    size: sz,
                    most,
                    price,
                });
            }
            Stock::Unavailable(reason) => {
                if why.as_deref().unwrap_or("").is_empty() && !reason.is_empty() {
                    why = Some(reason);
                }
            }
        }
    }
    Ok((out, why))
}

#[derive(Default)]
struct Fill {
    take: IndexMap<Product, i64>,
    note: String,
    why: String,
    ask: String,
}

/// Packs for `qty` from the household's first product; from its next ones only for what the first
/// can't make up, and when `others` is `Some(true)` (`None`: ask).
fn fill(
    z: &mut dyn ShopSession,
    qty: &Qty,
    choices: &[Choice],
    others: Option<bool>,
) -> Result<Fill, ShopError> {
    let (want, unit, mut note) = wants(qty, &choices[0]);
    let (mut first, why) = offers(z, &choices[0], &unit)?;
    let mut take = cheapest(want, &first);
    let mut got_amt = got(&take, &first);
    if got_amt < want && choices.len() > 1 && others != Some(false) {
        let mut extra: IndexMap<Product, i64> = IndexMap::new();
        let mut all_offers = first.clone();
        for choice in &choices[1..] {
            if let Some((_, c_unit)) = choice.wants(&Qty::Packs(1))
                && c_unit == unit
                && got_amt + got(&extra, &all_offers) < want
            {
                let (found, _) = offers(z, choice, &unit)?;
                all_offers.extend(found.iter().cloned());
                let need = want - got_amt - got(&extra, &all_offers);
                for (p, n) in cheapest(need, &found) {
                    extra.insert(p, n);
                }
            }
        }
        if !extra.is_empty() {
            if others != Some(true) {
                let has = if !take.is_empty() {
                    format!("has only {}", format_as(got_amt, &unit))
                } else {
                    "is out of stock".to_string()
                };
                return Ok(Fill {
                    ask: format!("{} {has} today. Add {}?", choices[0].name, parts(&extra)),
                    ..Default::default()
                });
            }
            for (p, n) in &extra {
                take.insert(p.clone(), *n);
            }
            first = all_offers;
            got_amt += got(&extra, &first);
        }
    }
    let packs: i64 = take.values().sum();
    tracing::info!(
        sizes = first.len(),
        packs = packs,
        short = got_amt < want,
        "item filled"
    );
    if !take.is_empty() && got_amt < want {
        note = format!(
            "{} of {}: all the shop allows",
            format_as(got_amt, &unit),
            format_as(want, &unit)
        );
    }
    let fill_why = if !take.is_empty() {
        String::new()
    } else {
        why.filter(|s| !s.is_empty())
            .unwrap_or_else(|| "no size on sale comes near it".to_string())
    };
    Ok(Fill {
        take,
        note,
        why: fill_why,
        ask: String::new(),
    })
}

/// `when`: `"hold"` prices the basket from the catalog and leaves it there; the shop is used only
/// to place an order. `"due"` places it if it reaches the minimum, `"now"` places it anyway; with
/// ordering off, only `"now"` does. New items join the basket first, so a failure loses nothing.
///
/// The attempt is written to the ledger before the order call, so a crash can never lead
/// to a silent second order: an unfinished attempt is reported, not retried.
pub fn order(
    hh: &Household,
    items: &[(String, Qty)],
    when: &str,
    shop: &dyn ShopFactory,
) -> Result<Outcome, ShopError> {
    let catalog = hh.catalog();
    let ledger = hh.ledger();
    let mut out = Outcome::default();
    let limits = rules(hh);
    let items = combine(&ledger.basket(), items);
    let others = ledger.others();
    ledger.set_basket(&items);

    if limits.budget <= 0.0 {
        out.over_limit = true;
        let msg = format!("today's limit of ₹{} is used up", fmt_g(hh.daily_cap));
        out.problems.push(msg.clone());
        out.logged_problems.push(msg);
        return Ok(out);
    }
    if when == "hold" || (when == "due" && !hh.place_orders) {
        out.estimated = true;
        let (_, item_total, unpriced) = priced(hh);
        out.item_total = item_total;
        if let Some(over) = limits.over(out.item_total) {
            out.over_limit = true;
            out.problems.push(over.clone());
            out.logged_problems.push(over);
        } else if !hh.place_orders {
            out.asking_first = true;
        } else {
            out.waiting = unpriced == 0 && out.item_total < hh.min_order;
            out.held = !out.waiting;
        }
        return Ok(out);
    }

    let mut z = shop.open(&hh.state_file())?;
    z.deliver_to(&limits.address_id)?;

    let mut expected: IndexMap<Product, i64> = IndexMap::new();
    let mut filled: Vec<(String, Qty, IndexMap<Product, i64>, String)> = Vec::new();
    for (key, qty) in &items {
        let choices = catalog.choices(key);
        if choices.is_empty() {
            out.unavailable
                .insert(key.clone(), "no choice saved".to_string());
            continue;
        }
        let f = fill(z.as_mut(), qty, &choices, others.get(key).copied())?;
        if !f.ask.is_empty() {
            out.questions.insert(key.clone(), f.ask);
        } else if !f.why.is_empty() {
            out.unavailable.insert(key.clone(), f.why);
        } else {
            filled.push((key.clone(), qty.clone(), f.take.clone(), f.note));
        }
        // Two items can come to one product variant.
        for (p, n) in f.take {
            if let Some((_, count)) = expected
                .iter_mut()
                .find(|(e, _)| e.variant() == p.variant())
            {
                *count += n;
            } else {
                expected.insert(p, n);
            }
        }
    }
    if !out.questions.is_empty() {
        return Ok(out);
    }

    let kept: Vec<(String, Qty)> = items
        .iter()
        .filter(|(k, _)| out.unavailable.contains_key(k))
        .cloned()
        .collect();
    if expected.is_empty() {
        let msg = "none of the items can be added right now".to_string();
        out.problems.push(msg.clone());
        out.logged_problems.push(msg);
        return Ok(out);
    }

    z.fill(&expected)?;
    let cart = z.review(&expected, &limits)?;
    let url_prices: HashMap<String, String> = cart
        .prices
        .iter()
        .map(|(p, price)| (p.url.clone(), price.clone()))
        .collect();
    if let Err(e) = catalog.reprice(&url_prices) {
        tracing::warn!(error = %e, "failed to reprice catalog");
    }

    let priced_now: HashMap<&str, &str> = cart
        .prices
        .iter()
        .map(|(p, price)| (p.variant(), price.as_str()))
        .collect();
    for (key, qty, take, note) in &filled {
        let repriced: IndexMap<Product, i64> = take
            .iter()
            .map(|(p, &n)| {
                let mut p = p.clone();
                if let Some(&price) = priced_now.get(p.variant()) {
                    p.price = price.to_string();
                }
                (p, n)
            })
            .collect();
        out.lines.push(line(key, qty, &repriced, note));
    }

    out.total = cart.total;
    out.logged_problems = cart.problems.clone();
    out.problems = cart.problems;
    out.item_total = cart.item_total;
    out.cod = cart.cod;
    out.over_limit = cart.total.is_some_and(|t| t > limits.budget);
    if !out.problems.is_empty() {
        return Ok(out);
    }
    if cart.item_total < hh.min_order && when != "now" {
        out.waiting = true;
        ledger.set_basket(&items);
        return Ok(out);
    }

    let filled_items: Vec<(String, Qty)> = filled
        .iter()
        .map(|(k, q, _, _)| (k.clone(), q.clone()))
        .collect();
    let attempt = ledger.begin(&filled_items, cart.total.unwrap_or(0.0));
    ledger.set_basket(&kept); // never ordered twice, even if the outcome is unclear
    tracing::info!(total = cart.total, cod = cart.cod, "attempt recorded");

    let mut stopped: Option<(String, String)> = None;
    let mut placed: Option<String> = None;
    match catch_unwind(AssertUnwindSafe(|| z.place(&limits, cart.cod))) {
        Ok(Ok(id)) => placed = id,
        Ok(Err(e)) => {
            tracing::warn!(error = %e.logged, "placing interrupted");
            stopped = Some((e.text, e.logged));
        }
        Err(_) => {
            tracing::warn!("placing interrupted");
            let msg = "the shop stopped answering while placing it".to_string();
            stopped = Some((msg.clone(), msg));
        }
    }

    match catch_unwind(AssertUnwindSafe(|| z.confirm(placed.as_deref()))) {
        Ok(confirmed) => out.placed = confirmed,
        Err(_) => {
            tracing::warn!("order history not read");
            out.placed = false;
        }
    }

    out.unconfirmed = !out.placed;
    if let Some((reason, logged_reason)) = stopped
        && out.unconfirmed
    {
        out.problems.push(reason);
        out.logged_problems.push(logged_reason);
    }
    ledger.finish(&attempt, if out.placed { "placed" } else { "unknown" });
    Ok(out)
}
