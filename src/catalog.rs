//! Words people say -> the products a household buys for them, best first, each in the sizes seen.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_normalization::UnicodeNormalization;

use crate::fmt::fmt_g;
use crate::store;

pub const MAX_CHOICES: usize = 3;
pub const PACK: &str = "pack";

// Matches QUANTITY in catalog.py. Lookarounds `(?<![\w.])` and `(?![a-z])` on the first
// branch are enforced in `find_quantities` because Rust's `regex` crate omits lookaround.
// `kilograms?` precedes `kilos?` so longest-first matching matches Python's backtracking.
static QUANTITY_RAW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(\d+)\s*x\s*)?(\d+(?:\.\d+)?)\s*(kgs?|kilograms?|kilos?|grams?|gms?|g|mg|ml|ltrs?|litres?|liters?|l|pcs?|pieces?|units?|packs?|dozen|n)(?:\s*x\s*(\d+)\b)?|pack of (\d+)",
    )
    .expect("valid QUANTITY regex")
});

static FILLER_IN_SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\([^)]*\)|[^\w\s]|\d|\b(?:x|approx|each)\b")
        .expect("valid FILLER_IN_SIZE regex")
});

struct QtyMatch<'a> {
    start: usize,
    end: usize,
    prefix_times: Option<&'a str>,
    value: Option<&'a str>,
    unit: Option<&'a str>,
    suffix_times: Option<&'a str>,
}

fn find_quantities(text: &str) -> Vec<QtyMatch<'_>> {
    let mut matches = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let Some(caps) = QUANTITY_RAW.captures(&text[pos..]) else {
            break;
        };
        let whole = caps.get(0).unwrap();
        let start = pos + whole.start();
        let end = pos + whole.end();

        if caps.get(5).is_some() {
            // `pack of (\d+)` branch has no lookarounds.
            matches.push(QtyMatch {
                start,
                end,
                prefix_times: None,
                value: None,
                unit: None,
                suffix_times: None,
            });
            pos = end;
            continue;
        }

        let prev_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '.');
        let unit = caps.get(3).unwrap();
        let unit_end = pos + unit.end();
        let next_ok = text[unit_end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphabetic());

        if prev_ok && next_ok {
            matches.push(QtyMatch {
                start,
                end,
                prefix_times: caps.get(1).map(|m| m.as_str()),
                value: caps.get(2).map(|m| m.as_str()),
                unit: Some(unit.as_str()),
                suffix_times: caps.get(4).map(|m| m.as_str()),
            });
            pos = end;
        } else {
            let step = text[start..].chars().next().map_or(1, char::len_utf8);
            pos = start + step;
        }
    }
    matches
}

fn unit_base(unit: &str) -> Option<(&'static str, f64)> {
    if unit.starts_with("mg") {
        return Some(("g", 0.001));
    }
    match unit.as_bytes().first().copied() {
        Some(b'k') => Some(("g", 1000.0)),
        Some(b'g') => Some(("g", 1.0)),
        Some(b'm') => Some(("ml", 1.0)),
        Some(b'l') => Some(("ml", 1000.0)),
        _ => None,
    }
}

/// Pack count (`int`) or amount like `"2 l"` (`str`), untagged in JSON.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Qty {
    Packs(i64),
    Amount(String),
}

impl Qty {
    pub fn as_packs(&self) -> Option<i64> {
        match self {
            Qty::Packs(n) => Some(*n),
            Qty::Amount(_) => None,
        }
    }

    pub fn is_zero(&self) -> bool {
        matches!(self, Qty::Packs(0))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Product {
    pub name: String,
    pub size: String,
    pub url: String,
    #[serde(default)]
    pub price: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub mrp: String,
    #[serde(default)]
    pub family: String,
}

impl Product {
    pub fn new(name: impl Into<String>, size: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            size: size.into(),
            url: url.into(),
            price: String::new(),
            image: String::new(),
            mrp: String::new(),
            family: String::new(),
        }
    }

    pub fn label(&self) -> String {
        if self.size.is_empty() {
            self.name.clone()
        } else {
            format!("{} ({})", self.name, self.size)
        }
    }

    /// The shop's `productVariant.id`: the URL ends `/pvid/<id>`.
    pub fn variant(&self) -> &str {
        let trimmed = self.url.trim_end_matches('/');
        trimmed.rsplit('/').next().unwrap_or(trimmed)
    }

    /// Product name with embedded pack quantities stripped, falling back to the full name.
    pub fn base_name(&self) -> String {
        let stripped = strip_quantity(&self.name);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            self.name.clone()
        } else {
            trimmed.to_string()
        }
    }
}

/// Before 24 Oct, cards with a brand line were saved as `name=brand, size=full name`.
fn repaired(p: Product) -> Product {
    if !p.size.is_empty() && !is_size(&p.size) && squash(&p.size).starts_with(&squash(&p.name)) {
        Product {
            name: p.size,
            size: String::new(),
            ..p
        }
    } else {
        p
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub name: String,
    #[serde(default)]
    pub sizes: Vec<Product>,
}

impl Choice {
    pub fn new(name: impl Into<String>, sizes: Vec<Product>) -> Self {
        Self {
            name: name.into(),
            sizes,
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("Choice serialization cannot fail")
    }

    /// Parses a `Choice` JSON object, also handling single-product entries (pre-28 Oct deploy).
    pub fn from_value(d: &Value) -> Option<Self> {
        let obj = d.as_object()?;
        let name = obj.get("name")?.as_str()?.to_string();
        let sizes = match obj.get("sizes") {
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|p| {
                    serde_json::from_value::<Product>(p.clone())
                        .ok()
                        .map(repaired)
                })
                .collect::<Option<Vec<_>>>()?,
            Some(_) => return None,
            None => vec![repaired(serde_json::from_value::<Product>(d.clone()).ok()?)],
        };
        Some(Self { name, sizes })
    }

    /// `qty` in the unit its sizes compare in: a count is of usual packs; `None` if they don't compare.
    pub fn wants(&self, qty: &Qty) -> Option<(i64, String)> {
        let usual = self.sizes.first().and_then(size_of);
        match qty {
            Qty::Packs(n) => {
                if *n < 0 {
                    return None;
                }
                match usual {
                    Some((sz, unit)) => Some((n.saturating_mul(sz), unit)),
                    None => Some((*n, PACK.to_string())),
                }
            }
            Qty::Amount(text) => {
                let want = measure(text)?;
                let (_, usual_unit) = usual?;
                if want.1 == usual_unit {
                    Some(want)
                } else {
                    None
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub ready: Vec<(String, Qty)>,
    pub to_pick: Vec<(String, Qty)>,
}

fn entry_aliases(entry: &Value) -> Vec<&str> {
    entry
        .get("aliases")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Before 28 Oct, each pick was saved as one product in one size (`"options"`).
fn entry_choices(entry: &Value) -> Vec<Choice> {
    let Some(obj) = entry.as_object() else {
        return Vec::new();
    };
    if let Some(choices) = obj.get("choices").and_then(Value::as_array) {
        return choices
            .iter()
            .filter_map(Choice::from_value)
            .filter(|c| !c.sizes.is_empty())
            .collect();
    }
    let old: Vec<Product> = obj
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|o| {
            let map = o.as_object()?;
            let name = map.get("name")?.as_str()?.to_string();
            let size = map.get("size")?.as_str()?.to_string();
            let url = map.get("url")?.as_str()?.to_string();
            let price = map
                .get("price")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(repaired(Product {
                name,
                size,
                url,
                price,
                image: String::new(),
                mrp: String::new(),
                family: String::new(),
            }))
        })
        .filter(|p| !p.url.is_empty())
        .collect();

    grouped(&old, MAX_CHOICES)
        .into_iter()
        .map(|mut c| {
            c.sizes
                .sort_by_key(|p| old.iter().position(|x| x == p).unwrap_or(usize::MAX));
            c
        })
        .collect()
}

fn build_index(items: &Map<String, Value>) -> HashMap<String, String> {
    let mut index = HashMap::new();
    for (key, entry) in items {
        index.entry(normalize(key)).or_insert_with(|| key.clone());
        for alias in entry_aliases(entry) {
            index.entry(normalize(alias)).or_insert_with(|| key.clone());
        }
    }
    index
}

#[derive(Debug, Clone)]
pub struct Catalog {
    pub path: PathBuf,
}

impl Catalog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn load(&self) -> Map<String, Value> {
        store::read_map(&self.path)
    }

    pub fn lookup(&self, name: &str) -> Option<String> {
        let items = self.load();
        build_index(&items).get(&normalize(name)).cloned()
    }

    pub fn choices(&self, key: &str) -> Vec<Choice> {
        let items = self.load();
        items.get(key).map(entry_choices).unwrap_or_default()
    }

    pub fn reprice(&self, prices: &HashMap<String, String>) -> io::Result<()> {
        store::edit_map(&self.path, Map::new(), |items| {
            for entry in items.values_mut() {
                let mut choices = entry_choices(entry);
                for c in &mut choices {
                    for p in &mut c.sizes {
                        if let Some(price) = prices.get(&p.url) {
                            p.price = price.clone();
                        }
                    }
                }
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert(
                        "choices".to_string(),
                        Value::Array(choices.iter().map(Choice::to_value).collect()),
                    );
                    obj.remove("options");
                }
            }
        })
    }

    pub fn vocabulary(&self) -> Vec<String> {
        let items = self.load();
        let mut out = Vec::new();
        for (key, entry) in &items {
            out.push(key.clone());
            for alias in entry_aliases(entry) {
                out.push(alias.to_string());
            }
        }
        out
    }

    /// Canonical keys paired with aliases, e.g. `["egg (anda)", "bread"]`, for intent extraction.
    pub fn words(&self) -> Vec<String> {
        let items = self.load();
        items
            .iter()
            .map(|(key, entry)| {
                let aliases = entry_aliases(entry);
                if aliases.is_empty() {
                    key.clone()
                } else {
                    format!("{key} ({})", aliases.join(", "))
                }
            })
            .collect()
    }

    /// Items with a remembered product: `(key, first choice)`, sorted by key.
    pub fn saved(&self) -> Vec<(String, Choice)> {
        let items = self.load();
        let mut out: Vec<(String, Choice)> = items
            .iter()
            .filter_map(|(k, entry)| {
                let mut cs = entry_choices(entry);
                if cs.is_empty() {
                    None
                } else {
                    Some((k.clone(), cs.swap_remove(0)))
                }
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Clears the saved product for `name` (or its alias), preserving aliases.
    pub fn reset(&self, name: &str) -> Option<String> {
        store::edit_map(&self.path, Map::new(), |items| {
            let key = build_index(items).get(&normalize(name)).cloned()?;
            if entry_choices(items.get(&key)?).is_empty() {
                return None;
            }
            if let Some(obj) = items.get_mut(&key).and_then(Value::as_object_mut) {
                obj.insert("choices".to_string(), Value::Array(Vec::new()));
                obj.remove("options");
                obj.remove("reset");
            }
            Some(key)
        })
        .expect("failed to write catalog")
    }

    /// Clears all saved products, preserving aliases.
    pub fn reset_all(&self) -> Vec<String> {
        let mut reset_keys = store::edit_map(&self.path, Map::new(), |items| {
            let mut keys = Vec::new();
            for (key, entry) in items.iter_mut() {
                if !entry_choices(entry).is_empty() {
                    if let Some(obj) = entry.as_object_mut() {
                        obj.insert("choices".to_string(), Value::Array(Vec::new()));
                        obj.remove("options");
                        obj.remove("reset");
                    }
                    keys.push(key.clone());
                }
            }
            keys
        })
        .expect("failed to write catalog");
        reset_keys.sort();
        reset_keys
    }

    pub fn learn(&self, spoken: &str, choice: &Choice, usual: Option<&Product>) -> String {
        let usual = usual.unwrap_or(&choice.sizes[0]);
        let mut picked_sizes = Vec::with_capacity(choice.sizes.len());
        picked_sizes.push(usual.clone());
        for p in &choice.sizes {
            if p.url != usual.url {
                picked_sizes.push(p.clone());
            }
        }
        let picked = Choice::new(choice.name.clone(), picked_sizes);

        store::edit_map(&self.path, Map::new(), |items| {
            let norm = normalize(spoken);
            let key = build_index(items).get(&norm).cloned().unwrap_or(norm);
            let entry = items
                .entry(key.clone())
                .or_insert_with(|| json!({"aliases": []}));
            let rest: Vec<Choice> = entry_choices(entry)
                .into_iter()
                .filter(|c| !same_product(&c.sizes[0], usual))
                .collect();
            let mut combined = Vec::with_capacity(1 + rest.len());
            combined.push(picked);
            combined.extend(rest);
            combined.truncate(MAX_CHOICES);

            if let Some(obj) = entry.as_object_mut() {
                obj.insert(
                    "choices".to_string(),
                    Value::Array(combined.iter().map(Choice::to_value).collect()),
                );
                obj.remove("options");
                obj.remove("reset");
            }
            key
        })
        .expect("failed to write catalog")
    }
}

/// `"2 l"` -> `Some((2000, "ml"))`, `"1 pack (2 x 500 g)"` -> `Some((1000, "g"))`; `None` for counts.
pub fn measure(text: &str) -> Option<(i64, String)> {
    for m in find_quantities(text) {
        let Some(unit_raw) = m.unit else { continue };
        let unit = unit_raw.to_ascii_lowercase();
        let Some((base, factor)) = unit_base(&unit) else {
            continue;
        };
        let prefix = match m.prefix_times {
            Some(s) => match s.parse::<i64>() {
                Ok(n) => n,
                Err(_) => continue,
            },
            None => 1,
        };
        let suffix = match m.suffix_times {
            Some(s) => match s.parse::<i64>() {
                Ok(n) => n,
                Err(_) => continue,
            },
            None => 1,
        };
        let Some(times) = prefix.checked_mul(suffix) else {
            continue;
        };
        let Some(val) = m.value.and_then(|s| s.parse::<f64>().ok()) else {
            continue;
        };
        let total = (times as f64 * val * factor).round_ties_even();
        if !total.is_finite() || total <= 0.0 || total >= i64::MAX as f64 {
            continue;
        }
        return Some((total as i64, base.to_string()));
    }
    None
}

/// `(2000.0, "ml")` -> `"2 l"`.
pub fn amount(value: f64, unit: &str) -> String {
    let big = match unit {
        "ml" => "l",
        "g" => "kg",
        _ => panic!("unknown unit: {unit}"),
    };
    if value >= 1000.0 {
        format!("{} {big}", fmt_g(value / 1000.0))
    } else {
        format!("{} {unit}", fmt_g(value))
    }
}

pub fn shown(qty: &Qty) -> String {
    match qty {
        Qty::Packs(n) => format!("×{n}"),
        Qty::Amount(s) => s.clone(),
    }
}

pub fn squash(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// `"1 kg (Medium)"` and `"500 ml Bottle"` are sizes; `"3 Pcs Sponge Wipe"` and `"Onion 1 kg"` are names.
pub fn is_size(line: &str) -> bool {
    let trimmed = line.trim();
    let starts_with_qty = find_quantities(trimmed)
        .first()
        .is_some_and(|m| m.start == 0);
    if !starts_with_qty {
        return false;
    }
    let without_qty = strip_quantity(line);
    let cleaned = FILLER_IN_SIZE.replace_all(&without_qty, " ");
    cleaned.split_whitespace().count() <= 1
}

/// `"₹1,104"` -> `Some(1104.0)`; `None` for anything else.
pub fn rupees(text: &str) -> Option<f64> {
    if text.is_empty() {
        return None;
    }
    let cleaned = text.trim_start_matches('₹').replace(',', "");
    cleaned.trim().parse::<f64>().ok()
}

fn is_lnm(ch: char) -> bool {
    matches!(
        get_general_category(ch),
        GeneralCategory::UppercaseLetter
            | GeneralCategory::LowercaseLetter
            | GeneralCategory::TitlecaseLetter
            | GeneralCategory::ModifierLetter
            | GeneralCategory::OtherLetter
            | GeneralCategory::DecimalNumber
            | GeneralCategory::LetterNumber
            | GeneralCategory::OtherNumber
            | GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

fn casefold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'ß' | 'ẞ' => out.push_str("ss"),
            'µ' => out.push('μ'),
            'ſ' => out.push('s'),
            'ς' => out.push('σ'),
            _ => {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

/// `"Mummy's Home!"` -> `"mummy s home"`; keeps letters, digits, and Indic combining marks.
pub fn normalize(text: &str) -> String {
    let nfc: String = text.nfc().collect();
    let clean = casefold(&nfc);
    let mapped: String = clean
        .chars()
        .map(|ch| if is_lnm(ch) { ch } else { ' ' })
        .collect();
    mapped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Before 24 Oct, some picks were saved with their size in the name only.
pub fn size_of(p: &Product) -> Option<(i64, String)> {
    measure(&p.size).or_else(|| {
        if p.size.is_empty() {
            measure(&p.name)
        } else {
            None
        }
    })
}

/// Two sizes of one product: by the shop's id, else by the name without its size.
pub fn same_product(a: &Product, b: &Product) -> bool {
    if !a.family.is_empty() && !b.family.is_empty() {
        return a.family == b.family;
    }
    normalize(&strip_quantity(&a.name)) == normalize(&strip_quantity(&b.name))
}

/// Replaces quantity expressions in `text` with `" "` (matches `QUANTITY.sub(" ", text)`).
pub fn strip_quantity(text: &str) -> String {
    let matches = find_quantities(text);
    if matches.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for m in matches {
        out.push_str(&text[last..m.start]);
        out.push(' ');
        last = m.end;
    }
    out.push_str(&text[last..]);
    out
}

pub fn grouped(found: &[Product], limit: usize) -> Vec<Choice> {
    let mut choices: Vec<Choice> = Vec::new();
    for p in found {
        if let Some(same) = choices.iter_mut().find(|c| same_product(&c.sizes[0], p)) {
            same.sizes.push(p.clone());
        } else if choices.len() < limit {
            choices.push(Choice::new(p.base_name(), vec![p.clone()]));
        }
    }
    for c in &mut choices {
        c.sizes
            .sort_by_key(|p| size_of(p).map_or((true, 0), |(v, _)| (false, v)));
    }
    choices
}

/// Counts add up, and amounts of one kind; otherwise the later one stands.
pub fn add_qty(a: Option<&Qty>, b: &Qty) -> Qty {
    match (a, b) {
        (Some(Qty::Packs(x)), Qty::Packs(y)) => Qty::Packs(x.saturating_add(*y)),
        (Some(Qty::Amount(x)), Qty::Amount(y)) => {
            if let (Some((xv, xu)), Some((yv, yu))) = (measure(x), measure(y))
                && xu == yu
            {
                return Qty::Amount(amount(xv.saturating_add(yv) as f64, &xu));
            }
            b.clone()
        }
        _ => b.clone(),
    }
}

pub fn plan(items: &[(String, Qty)], catalog: &Catalog) -> Plan {
    let mut merged: IndexMap<String, Qty> = IndexMap::new();
    let mut to_pick = Vec::new();
    for (name, qty) in items {
        let key = catalog.lookup(name);
        if let Some(ref k) = key
            && !catalog.choices(k).is_empty()
        {
            let next = add_qty(merged.get(k), qty);
            merged.insert(k.clone(), next);
        } else {
            to_pick.push((key.unwrap_or_else(|| name.clone()), qty.clone()));
        }
    }
    Plan {
        ready: merged.into_iter().collect(),
        to_pick,
    }
}

pub fn combine(basket: &[(String, Qty)], items: &[(String, Qty)]) -> Vec<(String, Qty)> {
    let mut merged: IndexMap<String, Qty> = IndexMap::new();
    for (key, qty) in basket.iter().chain(items.iter()) {
        let next = add_qty(merged.get(key), qty);
        merged.insert(key.clone(), next);
    }
    merged.into_iter().collect()
}
