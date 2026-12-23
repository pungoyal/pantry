//! Households: one shop account each, shared by the Telegram users in it.

use std::path::{Path, PathBuf};

use crate::catalog::Catalog;
use crate::ledger::Ledger;

pub const INVITE_VALID_HOURS: i64 = 24;
pub const INVITE_LETTERS: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const DEFAULT_DAILY_CAP: f64 = 1000.0;
pub const DEFAULT_MIN_ORDER: f64 = 100.0;
pub const DEFAULT_PLACE_ORDERS: bool = true;

#[derive(Debug, Clone, PartialEq)]
pub struct Household {
    pub id: String,
    pub dir: PathBuf,
    pub owner: i64,
    pub members: Vec<i64>,
    pub address_id: String,
    pub address: String,
    pub daily_cap: f64,
    pub min_order: f64,
    pub place_orders: bool,
}

impl Household {
    pub fn state_file(&self) -> PathBuf {
        self.dir.join("session.json")
    }

    pub fn catalog(&self) -> Catalog {
        Catalog::new(self.dir.join("catalog.json"))
    }

    pub fn ledger(&self) -> Ledger {
        Ledger::new(self.dir.join("ledger.json"))
    }
}

#[derive(Debug, Clone, Default)]
pub struct HouseholdUpdate {
    pub address_id: Option<String>,
    pub address: Option<String>,
    pub daily_cap: Option<f64>,
    pub min_order: Option<f64>,
    pub place_orders: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct Accounts {
    pub root: PathBuf,
    pub admin: i64,
    pub path: PathBuf,
}

impl Accounts {
    pub fn new(data_dir: impl Into<PathBuf>, admin: i64) -> Self {
        let dir = data_dir.into();
        Self {
            root: dir.join("households"),
            admin,
            path: dir.join("households.json"),
        }
    }

    pub fn allowed(&self, _uid: i64) -> bool {
        todo!("implemented by core-data worker")
    }

    pub fn get(&self, _hid: &str) -> Option<Household> {
        todo!("implemented by core-data worker")
    }

    pub fn household_of(&self, _uid: i64) -> Option<Household> {
        todo!("implemented by core-data worker")
    }

    pub fn all(&self) -> Vec<Household> {
        todo!("implemented by core-data worker")
    }

    pub fn people(&self) -> Vec<i64> {
        todo!("implemented by core-data worker")
    }

    pub fn name(&self, _uid: i64) -> String {
        todo!("implemented by core-data worker")
    }

    pub fn allow(&self, _uid: i64) {
        todo!("implemented by core-data worker")
    }

    pub fn connect(
        &self,
        _uid: i64,
        _name: &str,
        _address_id: &str,
        _address: &str,
        _session: &Path,
    ) -> Household {
        todo!("implemented by core-data worker")
    }

    pub fn update(&self, _hid: &str, _settings: HouseholdUpdate) {
        todo!("implemented by core-data worker")
    }

    pub fn invite(&self, _hid: &str) -> String {
        todo!("implemented by core-data worker")
    }

    pub fn invited(&self, _code: &str) -> Option<String> {
        todo!("implemented by core-data worker")
    }

    pub fn join(&self, _uid: i64, _name: &str, _code: &str) -> Option<Household> {
        todo!("implemented by core-data worker")
    }

    pub fn leave(&self, _uid: i64, _hid: &str) {
        todo!("implemented by core-data worker")
    }
}
