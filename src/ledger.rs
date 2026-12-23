//! Per-household order ledger, basket, hold, offer, one-order address, and secondary-product answers.

use std::path::PathBuf;

use chrono::{NaiveDate, NaiveDateTime};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::catalog::Qty;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderRecord {
    pub id: String,
    pub day: String,
    pub at: String,
    pub status: String,
    pub total: Option<f64>,
    pub items: Vec<(String, Qty)>,
}

#[derive(Debug, Clone)]
pub struct Ledger {
    pub path: PathBuf,
}

impl Ledger {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn orders(&self) -> Vec<OrderRecord> {
        todo!("implemented by core-data worker")
    }

    pub fn basket(&self) -> Vec<(String, Qty)> {
        todo!("implemented by core-data worker")
    }

    pub fn set_basket(&self, _items: &[(String, Qty)]) {
        todo!("implemented by core-data worker")
    }

    pub fn others(&self) -> IndexMap<String, bool> {
        todo!("implemented by core-data worker")
    }

    pub fn set_others(&self, _key: &str, _allowed: bool) {
        todo!("implemented by core-data worker")
    }

    pub fn asked(&self) -> IndexMap<String, (i64, Option<i64>, String)> {
        todo!("implemented by core-data worker")
    }

    pub fn set_asked(&self, _key: &str, _chat_id: i64, _message_id: Option<i64>, _when: &str) {
        todo!("implemented by core-data worker")
    }

    pub fn bought(&self, _key: &str) -> Vec<Qty> {
        todo!("implemented by core-data worker")
    }

    pub fn hold(&self) -> Option<(i64, NaiveDateTime)> {
        todo!("implemented by core-data worker")
    }

    pub fn set_hold(&self, _hold: Option<(i64, NaiveDateTime)>) {
        todo!("implemented by core-data worker")
    }

    pub fn offer(&self) -> Option<(i64, i64)> {
        todo!("implemented by core-data worker")
    }

    pub fn set_offer(&self, _offer: Option<(i64, i64)>) {
        todo!("implemented by core-data worker")
    }

    pub fn address(&self) -> Option<(String, String)> {
        todo!("implemented by core-data worker")
    }

    pub fn set_address(&self, _address: Option<(&str, &str)>) {
        todo!("implemented by core-data worker")
    }

    pub fn spent_today(&self) -> f64 {
        todo!("implemented by core-data worker")
    }

    pub fn begin(&self, _items: &[(String, Qty)], _total: f64) -> String {
        todo!("implemented by core-data worker")
    }

    pub fn finish(&self, _order_id: &str, _status: &str) {
        todo!("implemented by core-data worker")
    }

    pub fn placing(&self) -> bool {
        todo!("implemented by core-data worker")
    }

    pub fn interrupted(&self) -> Vec<OrderRecord> {
        todo!("implemented by core-data worker")
    }

    pub fn due(&self, _today: Option<NaiveDate>) -> Vec<(String, Qty)> {
        todo!("implemented by core-data worker")
    }
}
