//! Households: one shop account each, shared by the Telegram users in it.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Duration, Local, NaiveDateTime};
use serde_json::{Map, Value, json};

use crate::catalog::Catalog;
use crate::ledger::Ledger;
use crate::store;

pub const INVITE_VALID_HOURS: i64 = 24;
pub const INVITE_LETTERS: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const DEFAULT_DAILY_CAP: f64 = 1000.0;
pub const DEFAULT_MIN_ORDER: f64 = 100.0;
pub const DEFAULT_PLACE_ORDERS: bool = true;

const SETTING_KEYS: &[&str] = &[
    "address_id",
    "address",
    "daily_cap",
    "min_order",
    "place_orders",
];

fn empty_map() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("households".to_string(), json!({}));
    m.insert("users".to_string(), json!({}));
    m.insert("invites".to_string(), json!({}));
    m
}

fn default_household_value(owner: i64) -> Value {
    json!({
        "address_id": "",
        "address": "",
        "daily_cap": DEFAULT_DAILY_CAP,
        "min_order": DEFAULT_MIN_ORDER,
        "place_orders": DEFAULT_PLACE_ORDERS,
        "owner": owner,
    })
}

fn parse_naive_datetime(s: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()
}

fn is_live(invite: &Value) -> bool {
    invite
        .get("expires")
        .and_then(Value::as_str)
        .and_then(parse_naive_datetime)
        .is_some_and(|exp| exp > Local::now().naive_local())
}

/// An owner hands over to another member, without their shop login; the last one out deletes it all.
fn leave_inner(root: &Path, data: &mut Map<String, Value>, uid: i64) {
    let uid_key = uid.to_string();
    let hid = data
        .get("users")
        .and_then(Value::as_object)
        .and_then(|u| u.get(&uid_key))
        .and_then(|u| u.get("household"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let Some(hid) = hid else { return };

    if let Some(user) = data
        .get_mut("users")
        .and_then(Value::as_object_mut)
        .and_then(|u| u.get_mut(&uid_key))
        .and_then(Value::as_object_mut)
    {
        user.insert("household".to_string(), Value::Null);
    }

    let others: Vec<i64> = data
        .get("users")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, o)| o.get("household").and_then(Value::as_str) == Some(hid.as_str()))
        .filter_map(|(u, _)| u.parse::<i64>().ok())
        .collect();

    if others.is_empty() {
        if let Some(hhs) = data.get_mut("households").and_then(Value::as_object_mut) {
            hhs.remove(&hid);
        }
        if let Some(invs) = data.get_mut("invites").and_then(Value::as_object_mut) {
            invs.retain(|_, i| i.get("household").and_then(Value::as_str) != Some(hid.as_str()));
        }
        let _ = fs::remove_dir_all(root.join(&hid));
    } else if data
        .get("households")
        .and_then(Value::as_object)
        .and_then(|hhs| hhs.get(&hid))
        .and_then(|h| h.get("owner"))
        .and_then(Value::as_i64)
        == Some(uid)
    {
        if let Some(hh) = data
            .get_mut("households")
            .and_then(Value::as_object_mut)
            .and_then(|hhs| hhs.get_mut(&hid))
            .and_then(Value::as_object_mut)
        {
            hh.insert("owner".to_string(), json!(others[0]));
        }
        let _ = fs::remove_file(root.join(&hid).join("session.json"));
    }
}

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

    fn read(&self) -> Map<String, Value> {
        let mut merged = empty_map();
        for (k, v) in store::read_map(&self.path) {
            merged.insert(k, v);
        }
        merged
    }

    fn edit<R>(&self, f: impl FnOnce(&mut Map<String, Value>) -> R) -> R {
        store::edit_map(&self.path, empty_map(), f).expect("failed to write households")
    }

    fn household_from(&self, data: &Map<String, Value>, hid: Option<&str>) -> Option<Household> {
        let hid = hid?;
        let h = data.get("households")?.as_object()?.get(hid)?.as_object()?;
        let owner = h.get("owner")?.as_i64()?;
        let members: Vec<i64> = data
            .get("users")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, user)| user.get("household").and_then(Value::as_str) == Some(hid))
            .filter_map(|(u, _)| u.parse::<i64>().ok())
            .collect();
        Some(Household {
            id: hid.to_string(),
            dir: self.root.join(hid),
            owner,
            members,
            address_id: h
                .get("address_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            address: h
                .get("address")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            daily_cap: h
                .get("daily_cap")
                .and_then(Value::as_f64)
                .unwrap_or(DEFAULT_DAILY_CAP),
            min_order: h
                .get("min_order")
                .and_then(Value::as_f64)
                .unwrap_or(DEFAULT_MIN_ORDER),
            place_orders: h
                .get("place_orders")
                .and_then(Value::as_bool)
                .unwrap_or(DEFAULT_PLACE_ORDERS),
        })
    }

    pub fn allowed(&self, uid: i64) -> bool {
        if uid == self.admin {
            return true;
        }
        self.read()
            .get("users")
            .and_then(Value::as_object)
            .is_some_and(|u| u.contains_key(&uid.to_string()))
    }

    pub fn get(&self, hid: &str) -> Option<Household> {
        self.household_from(&self.read(), Some(hid))
    }

    pub fn household_of(&self, uid: i64) -> Option<Household> {
        let data = self.read();
        let hid = data
            .get("users")
            .and_then(Value::as_object)
            .and_then(|u| u.get(&uid.to_string()))
            .and_then(|u| u.get("household"))
            .and_then(Value::as_str);
        self.household_from(&data, hid)
    }

    pub fn all(&self) -> Vec<Household> {
        let data = self.read();
        data.get("households")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(hid, _)| self.household_from(&data, Some(hid)))
            .collect()
    }

    pub fn people(&self) -> Vec<i64> {
        let data = self.read();
        let mut out = vec![self.admin];
        if let Some(users) = data.get("users").and_then(Value::as_object) {
            for u in users.keys() {
                if let Ok(id) = u.parse::<i64>() {
                    out.push(id);
                }
            }
        }
        out
    }

    pub fn name(&self, uid: i64) -> String {
        self.read()
            .get("users")
            .and_then(Value::as_object)
            .and_then(|u| u.get(&uid.to_string()))
            .and_then(|u| u.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| uid.to_string())
    }

    pub fn allow(&self, uid: i64) {
        self.edit(|data| {
            if let Some(users) = data.get_mut("users").and_then(Value::as_object_mut) {
                users
                    .entry(uid.to_string())
                    .or_insert_with(|| json!({"name": "", "household": null}));
            }
        });
    }

    /// Install a shop login: into the household `uid` owns (keeping its picks and history), else a new one.
    pub fn connect(
        &self,
        uid: i64,
        name: &str,
        address_id: &str,
        address: &str,
        session: &Path,
    ) -> Household {
        let uid_key = uid.to_string();
        self.edit(|data| {
            let existing_hid = {
                let users = data
                    .get_mut("users")
                    .and_then(Value::as_object_mut)
                    .unwrap();
                let user = users
                    .entry(uid_key.clone())
                    .or_insert_with(|| json!({"name": name, "household": null}))
                    .as_object_mut()
                    .unwrap();
                if !name.is_empty() {
                    user.insert("name".to_string(), Value::String(name.to_string()));
                }
                user.get("household")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };

            let owns_existing = existing_hid.as_deref().is_some_and(|hid| {
                data.get("households")
                    .and_then(Value::as_object)
                    .and_then(|hhs| hhs.get(hid))
                    .and_then(|h| h.get("owner"))
                    .and_then(Value::as_i64)
                    == Some(uid)
            });

            let hid = if owns_existing {
                existing_hid.unwrap()
            } else {
                leave_inner(&self.root, data, uid);
                let new_hid = hex::encode(rand::random::<[u8; 4]>());
                if let Some(user) = data
                    .get_mut("users")
                    .and_then(Value::as_object_mut)
                    .and_then(|u| u.get_mut(&uid_key))
                    .and_then(Value::as_object_mut)
                {
                    user.insert("household".to_string(), Value::String(new_hid.clone()));
                }
                if let Some(hhs) = data.get_mut("households").and_then(Value::as_object_mut) {
                    hhs.insert(new_hid.clone(), default_household_value(uid));
                }
                new_hid
            };

            if let Some(hh) = data
                .get_mut("households")
                .and_then(Value::as_object_mut)
                .and_then(|hhs| hhs.get_mut(&hid))
                .and_then(Value::as_object_mut)
            {
                hh.insert(
                    "address_id".to_string(),
                    Value::String(address_id.to_string()),
                );
                hh.insert("address".to_string(), Value::String(address.to_string()));
            }

            let dir = self.root.join(&hid);
            fs::create_dir_all(&dir).expect("failed to create household dir");
            fs::rename(session, dir.join("session.json")).expect("failed to install session");

            self.household_from(data, Some(&hid))
                .expect("connected household must exist")
        })
    }

    pub fn update(&self, hid: &str, settings: HouseholdUpdate) {
        let mut map = Map::new();
        if let Some(v) = settings.address_id {
            map.insert("address_id".to_string(), Value::String(v));
        }
        if let Some(v) = settings.address {
            map.insert("address".to_string(), Value::String(v));
        }
        if let Some(v) = settings.daily_cap {
            map.insert("daily_cap".to_string(), json!(v));
        }
        if let Some(v) = settings.min_order {
            map.insert("min_order".to_string(), json!(v));
        }
        if let Some(v) = settings.place_orders {
            map.insert("place_orders".to_string(), Value::Bool(v));
        }
        self.update_settings(hid, &map)
            .expect("HouseholdUpdate only contains valid setting keys");
    }

    /// Updates household settings from a raw key/value map, rejecting any non-setting keys.
    pub fn update_settings(&self, hid: &str, settings: &Map<String, Value>) -> Result<(), String> {
        let bad: Vec<&str> = settings
            .keys()
            .map(String::as_str)
            .filter(|k| !SETTING_KEYS.contains(k))
            .collect();
        if !bad.is_empty() {
            return Err(format!("not settings: {bad:?}"));
        }
        self.edit(|data| {
            if let Some(hh) = data
                .get_mut("households")
                .and_then(Value::as_object_mut)
                .and_then(|hhs| hhs.get_mut(hid))
                .and_then(Value::as_object_mut)
            {
                for (k, v) in settings {
                    hh.insert(k.clone(), v.clone());
                }
            }
        });
        Ok(())
    }

    pub fn invite(&self, hid: &str) -> String {
        let letters = INVITE_LETTERS.as_bytes();
        // INVITE_LETTERS has 32 bytes, so masking a uniform byte with 31 is exact.
        let bytes = rand::random::<[u8; 6]>();
        let code: String = bytes
            .iter()
            .map(|b| letters[(b & 31) as usize] as char)
            .collect();
        let expires = (Local::now().naive_local() + Duration::hours(INVITE_VALID_HOURS))
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        self.edit(|data| {
            if let Some(invs) = data.get_mut("invites").and_then(Value::as_object_mut) {
                invs.retain(|_, i| is_live(i));
                invs.insert(code.clone(), json!({"household": hid, "expires": expires}));
            }
        });
        code
    }

    /// The household a live invite is for, leaving the invite unused.
    pub fn invited(&self, code: &str) -> Option<String> {
        let key = code.trim().to_uppercase();
        let data = self.read();
        let invite = data.get("invites")?.as_object()?.get(&key)?;
        if !is_live(invite) {
            return None;
        }
        invite
            .get("household")
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    /// `None` if the code is unknown, used or expired.
    pub fn join(&self, uid: i64, name: &str, code: &str) -> Option<Household> {
        let key = code.trim().to_uppercase();
        let uid_key = uid.to_string();
        self.edit(|data| {
            let invite = data
                .get_mut("invites")
                .and_then(Value::as_object_mut)
                .and_then(|invs| invs.remove(&key))?;
            if !is_live(&invite) {
                return None;
            }
            let hid = invite.get("household")?.as_str()?.to_string();
            let exists = data
                .get("households")
                .and_then(Value::as_object)
                .is_some_and(|hhs| hhs.contains_key(&hid));
            if !exists {
                return None;
            }
            let already = data
                .get("users")
                .and_then(Value::as_object)
                .and_then(|u| u.get(&uid_key))
                .and_then(|u| u.get("household"))
                .and_then(Value::as_str)
                == Some(hid.as_str());
            if already {
                return self.household_from(data, Some(&hid));
            }
            leave_inner(&self.root, data, uid);
            if let Some(users) = data.get_mut("users").and_then(Value::as_object_mut) {
                users.insert(uid_key, json!({"name": name, "household": hid}));
            }
            self.household_from(data, Some(&hid))
        })
    }

    pub fn leave(&self, uid: i64, hid: &str) {
        let uid_key = uid.to_string();
        self.edit(|data| {
            let matches = data
                .get("users")
                .and_then(Value::as_object)
                .and_then(|u| u.get(&uid_key))
                .and_then(|u| u.get("household"))
                .and_then(Value::as_str)
                == Some(hid);
            if matches {
                leave_inner(&self.root, data, uid);
            }
        });
    }
}
