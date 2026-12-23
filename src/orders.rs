//! Order sizing, pricing, safety checks, ledger recording, and placement.

use indexmap::IndexMap;

use crate::accounts::Household;
use crate::catalog::{Choice, Product, Qty};
use crate::shop::{Rules, ShopError, ShopFactory};

#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub placed: bool,
    pub total: Option<f64>,
    pub lines: Vec<String>,
    pub unavailable: IndexMap<String, String>,
    pub questions: IndexMap<String, String>,
    pub problems: Vec<String>,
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

pub fn rules(_hh: &Household) -> Rules {
    todo!("implemented by shop-orders worker")
}

pub fn check(_hh: &Household, _shop: &dyn ShopFactory) -> Result<(), ShopError> {
    todo!("implemented by shop-orders worker")
}

pub fn line(_key: &str, _qty: &Qty, _take: &IndexMap<Product, i64>, _note: &str) -> String {
    todo!("implemented by shop-orders worker")
}

pub fn priced(_hh: &Household) -> (Vec<(String, Option<f64>)>, f64, usize) {
    todo!("implemented by shop-orders worker")
}

pub fn usual_pack(_choice: &Choice, _qty: &Qty) -> Option<Product> {
    todo!("implemented by shop-orders worker")
}

pub fn unusual(_hh: &Household, _key: &str, _qty: &Qty) -> Option<Qty> {
    todo!("implemented by shop-orders worker")
}

pub fn order(
    _hh: &Household,
    _items: &[(String, Qty)],
    _when: &str,
    _shop: &dyn ShopFactory,
) -> Result<Outcome, ShopError> {
    todo!("implemented by shop-orders worker")
}
