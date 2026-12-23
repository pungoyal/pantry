//! Per-household order ledger, basket, hold, offer, one-order address, and secondary-product answers.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

use chrono::{Local, NaiveDate, NaiveDateTime};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::catalog::Qty;
use crate::fmt::median_f64;
use crate::store;

const MAX_ORDERS: usize = 1000;

fn empty_map() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("orders".to_string(), json!([]));
    m.insert("basket".to_string(), json!([]));
    m.insert("hold".to_string(), Value::Null);
    m.insert("offer".to_string(), Value::Null);
    m.insert("address".to_string(), Value::Null);
    m.insert("others".to_string(), json!({}));
    m.insert("asked".to_string(), json!({}));
    m
}

fn parse_naive_datetime(s: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()
}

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

    fn read(&self) -> Map<String, Value> {
        let mut merged = empty_map();
        for (k, v) in store::read_map(&self.path) {
            merged.insert(k, v);
        }
        merged
    }

    fn edit<R>(&self, f: impl FnOnce(&mut Map<String, Value>) -> R) -> R {
        store::edit_map(&self.path, empty_map(), f).expect("failed to write ledger")
    }

    pub fn orders(&self) -> Vec<OrderRecord> {
        let data = self.read();
        data.get("orders")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    pub fn basket(&self) -> Vec<(String, Qty)> {
        let data = self.read();
        data.get("basket")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    pub fn set_basket(&self, items: &[(String, Qty)]) {
        let keys: HashSet<&str> = items.iter().map(|(k, _)| k.as_str()).collect();
        self.edit(|data| {
            data.insert(
                "basket".to_string(),
                serde_json::to_value(items).expect("basket serialization"),
            );
            if items.is_empty() {
                data.insert("address".to_string(), Value::Null);
            }
            for field in ["others", "asked"] {
                if let Some(obj) = data.get_mut(field).and_then(Value::as_object_mut) {
                    obj.retain(|k, _| keys.contains(k.as_str()));
                }
            }
        });
    }

    pub fn others(&self) -> IndexMap<String, bool> {
        let data = self.read();
        data.get("others")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    pub fn set_others(&self, key: &str, allowed: bool) {
        self.edit(|data| {
            if let Some(obj) = data.get_mut("others").and_then(Value::as_object_mut) {
                obj.insert(key.to_string(), Value::Bool(allowed));
            }
            if let Some(obj) = data.get_mut("asked").and_then(Value::as_object_mut) {
                obj.remove(key);
            }
        });
    }

    pub fn asked(&self) -> IndexMap<String, (i64, Option<i64>, String)> {
        let data = self.read();
        data.get("asked")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    pub fn set_asked(&self, key: &str, chat_id: i64, message_id: Option<i64>, when: &str) {
        self.edit(|data| {
            if let Some(obj) = data.get_mut("asked").and_then(Value::as_object_mut) {
                obj.insert(key.to_string(), json!([chat_id, message_id, when]));
            }
        });
    }

    pub fn bought(&self, key: &str) -> Vec<Qty> {
        self.orders()
            .into_iter()
            .filter(|o| o.status == "placed")
            .flat_map(|o| o.items)
            .filter_map(|(k, q)| (k == key).then_some(q))
            .collect()
    }

    pub fn hold(&self) -> Option<(i64, NaiveDateTime)> {
        let data = self.read();
        let arr = data.get("hold")?.as_array()?;
        let chat_id = arr.first()?.as_i64()?;
        let until = parse_naive_datetime(arr.get(1)?.as_str()?)?;
        Some((chat_id, until))
    }

    pub fn set_hold(&self, hold: Option<(i64, NaiveDateTime)>) {
        let val = match hold {
            Some((chat_id, until)) => {
                json!([chat_id, until.format("%Y-%m-%dT%H:%M:%S").to_string()])
            }
            None => Value::Null,
        };
        self.edit(|data| {
            data.insert("hold".to_string(), val);
        });
    }

    pub fn offer(&self) -> Option<(i64, i64)> {
        let data = self.read();
        let arr = data.get("offer")?.as_array()?;
        Some((arr.first()?.as_i64()?, arr.get(1)?.as_i64()?))
    }

    pub fn set_offer(&self, offer: Option<(i64, i64)>) {
        let val = match offer {
            Some((chat_id, message_id)) => json!([chat_id, message_id]),
            None => Value::Null,
        };
        self.edit(|data| {
            data.insert("offer".to_string(), val);
        });
    }

    pub fn address(&self) -> Option<(String, String)> {
        let data = self.read();
        let arr = data.get("address")?.as_array()?;
        Some((
            arr.first()?.as_str()?.to_string(),
            arr.get(1)?.as_str()?.to_string(),
        ))
    }

    pub fn set_address(&self, address: Option<(&str, &str)>) {
        let val = match address {
            Some((id, label)) => json!([id, label]),
            None => Value::Null,
        };
        self.edit(|data| {
            data.insert("address".to_string(), val);
        });
    }

    pub fn spent_today(&self) -> f64 {
        let today = Local::now().date_naive().format("%Y-%m-%d").to_string();
        // Unconfirmed attempts count: better to under-spend.
        self.orders()
            .into_iter()
            .filter(|o| {
                o.day == today && matches!(o.status.as_str(), "placed" | "placing" | "unknown")
            })
            .map(|o| o.total.unwrap_or(0.0))
            .sum()
    }

    pub fn begin(&self, items: &[(String, Qty)], total: f64) -> String {
        let order_id = Uuid::new_v4().simple().to_string()[..8].to_string();
        let now = Local::now().naive_local();
        let order = OrderRecord {
            id: order_id.clone(),
            day: now.format("%Y-%m-%d").to_string(),
            at: now.format("%Y-%m-%dT%H:%M:%S").to_string(),
            status: "placing".to_string(),
            total: Some(total),
            items: items.to_vec(),
        };
        let order_val = serde_json::to_value(&order).expect("order serialization");
        self.edit(|data| {
            let orders = data
                .entry("orders".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = orders.as_array_mut() {
                arr.push(order_val);
                if arr.len() > MAX_ORDERS {
                    let drop = arr.len() - MAX_ORDERS;
                    arr.drain(0..drop);
                }
            }
        });
        order_id
    }

    pub fn finish(&self, order_id: &str, status: &str) {
        self.edit(|data| {
            if let Some(arr) = data.get_mut("orders").and_then(Value::as_array_mut) {
                for o in arr {
                    if o.get("id").and_then(Value::as_str) == Some(order_id)
                        && let Some(obj) = o.as_object_mut()
                    {
                        obj.insert("status".to_string(), Value::String(status.to_string()));
                    }
                }
            }
        });
    }

    pub fn placing(&self) -> bool {
        self.orders().iter().any(|o| o.status == "placing")
    }

    /// Attempts the bot stopped in the middle of; they stay `"placing"` until finished as `"unknown"`.
    pub fn interrupted(&self) -> Vec<OrderRecord> {
        self.orders()
            .into_iter()
            .filter(|o| o.status == "placing")
            .collect()
    }

    /// Items bought 3+ times whose usual gap has passed (but not lapsed: `> 3 * every`).
    pub fn due(&self, today: Option<NaiveDate>) -> Vec<(String, Qty)> {
        let today = today.unwrap_or_else(|| Local::now().date_naive());
        let mut history: IndexMap<String, Vec<(NaiveDate, Qty)>> = IndexMap::new();
        for o in self.orders() {
            if o.status != "placed" {
                continue;
            }
            let Ok(day) = NaiveDate::parse_from_str(&o.day, "%Y-%m-%d") else {
                continue;
            };
            for (key, qty) in o.items {
                history.entry(key).or_default().push((day, qty));
            }
        }

        let mut due: Vec<(f64, String, Qty)> = Vec::new();
        for (key, buys) in history {
            let days: Vec<NaiveDate> = buys
                .iter()
                .map(|(d, _)| *d)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let gaps: Vec<f64> = days
                .windows(2)
                .map(|w| (w[1] - w[0]).num_days() as f64)
                .collect();
            if gaps.len() < 2 {
                continue;
            }
            let every = median_f64(&gaps).unwrap();
            let since = (today - *days.last().unwrap()).num_days() as f64;
            if every <= since && since <= 3.0 * every {
                let usual = if buys.iter().all(|(_, q)| matches!(q, Qty::Packs(_))) {
                    let nums: Vec<f64> = buys
                        .iter()
                        .filter_map(|(_, q)| q.as_packs().map(|n| n as f64))
                        .collect();
                    Qty::Packs(median_f64(&nums).unwrap().round_ties_even() as i64)
                } else {
                    buys.last().unwrap().1.clone()
                };
                due.push((since / every, key, usual));
            }
        }
        due.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        due.into_iter().map(|(_, k, q)| (k, q)).collect()
    }
}
