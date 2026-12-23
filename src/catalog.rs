//! Words people say -> the products a household buys for them, best first, each in the sizes seen.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_CHOICES: usize = 3;
pub const PACK: &str = "pack";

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
    pub fn from_value(_d: &Value) -> Option<Self> {
        todo!("implemented by core-data worker")
    }

    /// `qty` in the unit its sizes compare in: a count is of usual packs; `None` if they don't compare.
    pub fn wants(&self, _qty: &Qty) -> Option<(i64, String)> {
        todo!("implemented by core-data worker")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub ready: Vec<(String, Qty)>,
    pub to_pick: Vec<(String, Qty)>,
}

#[derive(Debug, Clone)]
pub struct Catalog {
    pub path: PathBuf,
}

impl Catalog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn lookup(&self, _name: &str) -> Option<String> {
        todo!("implemented by core-data worker")
    }

    pub fn choices(&self, _key: &str) -> Vec<Choice> {
        todo!("implemented by core-data worker")
    }

    pub fn reprice(&self, _prices: &HashMap<String, String>) -> io::Result<()> {
        todo!("implemented by core-data worker")
    }

    pub fn vocabulary(&self) -> Vec<String> {
        todo!("implemented by core-data worker")
    }

    pub fn words(&self) -> Vec<String> {
        todo!("implemented by core-data worker")
    }

    pub fn is_reset(&self, _name: &str) -> bool {
        todo!("implemented by core-data worker")
    }

    pub fn saved(&self) -> Vec<(String, Choice)> {
        todo!("implemented by core-data worker")
    }

    pub fn reset(&self, _name: &str) -> Option<String> {
        todo!("implemented by core-data worker")
    }

    pub fn reset_all(&self) -> Vec<String> {
        todo!("implemented by core-data worker")
    }

    pub fn learn(&self, _spoken: &str, _choice: &Choice, _usual: Option<&Product>) -> String {
        todo!("implemented by core-data worker")
    }
}

pub fn measure(_text: &str) -> Option<(i64, String)> {
    todo!("implemented by core-data worker")
}

pub fn amount(_value: f64, _unit: &str) -> String {
    todo!("implemented by core-data worker")
}

pub fn shown(_qty: &Qty) -> String {
    todo!("implemented by core-data worker")
}

pub fn squash(_text: &str) -> String {
    todo!("implemented by core-data worker")
}

pub fn is_size(_line: &str) -> bool {
    todo!("implemented by core-data worker")
}

pub fn rupees(_text: &str) -> Option<f64> {
    todo!("implemented by core-data worker")
}

pub fn normalize(_text: &str) -> String {
    todo!("implemented by core-data worker")
}

pub fn size_of(_p: &Product) -> Option<(i64, String)> {
    todo!("implemented by core-data worker")
}

pub fn same_product(_a: &Product, _b: &Product) -> bool {
    todo!("implemented by core-data worker")
}

/// Replaces quantity expressions in `text` with `" "` (matches `QUANTITY.sub(" ", text)`).
pub fn strip_quantity(_text: &str) -> String {
    todo!("implemented by core-data worker")
}

pub fn grouped(_found: &[Product], _limit: usize) -> Vec<Choice> {
    todo!("implemented by core-data worker")
}

pub fn add_qty(_a: Option<&Qty>, _b: &Qty) -> Qty {
    todo!("implemented by core-data worker")
}

pub fn plan(_items: &[(String, Qty)], _catalog: &Catalog) -> Plan {
    todo!("implemented by core-data worker")
}

pub fn combine(_basket: &[(String, Qty)], _items: &[(String, Qty)]) -> Vec<(String, Qty)> {
    todo!("implemented by core-data worker")
}
