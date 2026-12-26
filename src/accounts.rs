//! Households: one shop account each, shared by the Telegram users in it.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use chrono::{Duration, Local};
use fs4::FileExt;
use serde_json::{Map, Value, json};

use crate::catalog::Catalog;
use crate::fmt::parse_naive_datetime;
use crate::ledger::Ledger;
use crate::store;

pub const INVITE_VALID_HOURS: i64 = 24;
pub const INVITE_LETTERS: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const INVITE_LEN: usize = 12;
pub const MAX_INVITES_PER_HOUSEHOLD: usize = 5;
pub const DEFAULT_DAILY_CAP: f64 = 1000.0;
pub const DEFAULT_MIN_ORDER: f64 = 100.0;
const DEFAULT_PLACE_ORDERS: bool = true;

struct FileLockGuard(File);

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

fn is_valid_hid(hid: &str) -> bool {
    !hid.is_empty() && hid.len() <= 32 && hid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Synchronizes with `ZeptoSession::renew` via `session.lock` before deleting `session.json`.
fn remove_session_locked(dir: &Path) {
    if !dir.exists() {
        return;
    }
    let lock_path = dir.join("session.lock");
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let _guard = opts.open(&lock_path).ok().and_then(|file| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        FileExt::lock(&file).ok().map(|()| FileLockGuard(file))
    });
    let _ = fs::remove_file(dir.join("session.json"));
}

/// Existing `households.json` entries without `"approved"` default to admin-approved.
fn user_is_approved(user: &Value) -> bool {
    user.get("approved")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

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

fn is_live(invite: &Value) -> bool {
    invite
        .get("expires")
        .and_then(Value::as_str)
        .and_then(parse_naive_datetime)
        .is_some_and(|exp| exp > Local::now().naive_local())
}

fn user_household<'a>(data: &'a Map<String, Value>, uid_key: &str) -> Option<&'a str> {
    data.get("users")?
        .as_object()?
        .get(uid_key)?
        .get("household")?
        .as_str()
}

fn user_mut<'a>(
    data: &'a mut Map<String, Value>,
    uid_key: &str,
) -> Option<&'a mut Map<String, Value>> {
    data.get_mut("users")?
        .as_object_mut()?
        .get_mut(uid_key)?
        .as_object_mut()
}

fn household_owner(data: &Map<String, Value>, hid: &str) -> Option<i64> {
    data.get("households")?
        .as_object()?
        .get(hid)?
        .get("owner")?
        .as_i64()
}

fn household_mut<'a>(
    data: &'a mut Map<String, Value>,
    hid: &str,
) -> Option<&'a mut Map<String, Value>> {
    data.get_mut("households")?
        .as_object_mut()?
        .get_mut(hid)?
        .as_object_mut()
}

enum LeaveCleanup {
    None,
    RemoveSession(PathBuf),
    RemoveDir(PathBuf),
}

impl LeaveCleanup {
    fn run(self) {
        match self {
            LeaveCleanup::None => {}
            LeaveCleanup::RemoveSession(dir) => remove_session_locked(&dir),
            LeaveCleanup::RemoveDir(dir) => {
                remove_session_locked(&dir);
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }
}

/// An owner hands over to another member, without their shop login; the last one out deletes it all.
/// Returns deferred filesystem cleanup to run after `store::LOCK` is released (avoiding ABBA with `session.lock`).
fn leave_inner(root: &Path, data: &mut Map<String, Value>, uid: i64) -> LeaveCleanup {
    let uid_key = uid.to_string();
    let Some(hid) = user_household(data, &uid_key).map(str::to_string) else {
        return LeaveCleanup::None;
    };

    if let Some(user) = user_mut(data, &uid_key) {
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
        if is_valid_hid(&hid) {
            LeaveCleanup::RemoveDir(root.join(&hid))
        } else {
            LeaveCleanup::None
        }
    } else if household_owner(data, &hid) == Some(uid) {
        if let Some(hh) = household_mut(data, &hid) {
            hh.insert("owner".to_string(), json!(others[0]));
        }
        if is_valid_hid(&hid) {
            LeaveCleanup::RemoveSession(root.join(&hid))
        } else {
            LeaveCleanup::None
        }
    } else {
        LeaveCleanup::None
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
        store::read_map_or(&self.path, empty_map())
    }

    fn edit<R>(&self, f: impl FnOnce(&mut Map<String, Value>) -> R) -> R {
        store::edit_map(&self.path, empty_map(), f).expect("failed to write households")
    }

    fn household_from(&self, data: &Map<String, Value>, hid: Option<&str>) -> Option<Household> {
        let hid = hid?;
        if !is_valid_hid(hid) {
            return None;
        }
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

    pub fn is_approved(&self, uid: i64) -> bool {
        if uid == self.admin {
            return true;
        }
        self.read()
            .get("users")
            .and_then(Value::as_object)
            .and_then(|u| u.get(&uid.to_string()))
            .is_some_and(user_is_approved)
    }

    pub fn allowed(&self, uid: i64) -> bool {
        if uid == self.admin {
            return true;
        }
        let data = self.read();
        let Some(user) = data
            .get("users")
            .and_then(Value::as_object)
            .and_then(|u| u.get(&uid.to_string()))
        else {
            return false;
        };
        if user_is_approved(user) {
            return true;
        }
        user.get("household")
            .and_then(Value::as_str)
            .is_some_and(|hid| {
                is_valid_hid(hid)
                    && data
                        .get("households")
                        .and_then(Value::as_object)
                        .is_some_and(|hhs| hhs.contains_key(hid))
            })
    }

    /// Admin-approved users may create a standalone household; guests may only reconnect one they already own.
    pub fn can_setup(&self, uid: i64) -> bool {
        if self.is_approved(uid) {
            return true;
        }
        self.household_of(uid).is_some_and(|hh| hh.owner == uid)
    }

    pub fn get(&self, hid: &str) -> Option<Household> {
        self.household_from(&self.read(), Some(hid))
    }

    pub fn household_of(&self, uid: i64) -> Option<Household> {
        let data = self.read();
        let hid = user_household(&data, &uid.to_string());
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
            let households = data.get("households").and_then(Value::as_object);
            for (u, entry) in users {
                let active = user_is_approved(entry)
                    || entry
                        .get("household")
                        .and_then(Value::as_str)
                        .is_some_and(|hid| {
                            is_valid_hid(hid) && households.is_some_and(|hhs| hhs.contains_key(hid))
                        });
                if active && let Ok(id) = u.parse::<i64>() {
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
                let entry = users
                    .entry(uid.to_string())
                    .or_insert_with(|| json!({"name": "", "household": null, "approved": true}));
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert("approved".to_string(), Value::Bool(true));
                }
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
        let (hh, cleanup) = self.edit(|data| {
            let existing_hid = {
                let users = data
                    .get_mut("users")
                    .and_then(Value::as_object_mut)
                    .unwrap();
                let user = users
                    .entry(uid_key.clone())
                    .or_insert_with(|| json!({"name": name, "household": null, "approved": true}))
                    .as_object_mut()
                    .unwrap();
                if !name.is_empty() {
                    user.insert("name".to_string(), Value::String(name.to_string()));
                }
                user.get("household")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };

            let owns_existing = existing_hid
                .as_deref()
                .is_some_and(|hid| household_owner(data, hid) == Some(uid));

            let mut cleanup = LeaveCleanup::None;
            let hid = if owns_existing {
                existing_hid.unwrap()
            } else {
                cleanup = leave_inner(&self.root, data, uid);
                let new_hid = hex::encode(rand::random::<[u8; 4]>());
                if let Some(user) = user_mut(data, &uid_key) {
                    user.insert("household".to_string(), Value::String(new_hid.clone()));
                }
                if let Some(hhs) = data.get_mut("households").and_then(Value::as_object_mut) {
                    hhs.insert(new_hid.clone(), default_household_value(uid));
                }
                new_hid
            };

            if let Some(hh) = household_mut(data, &hid) {
                hh.insert(
                    "address_id".to_string(),
                    Value::String(address_id.to_string()),
                );
                hh.insert("address".to_string(), Value::String(address.to_string()));
            }

            create_private_dir(&self.root).expect("failed to create households root");
            let dir = self.root.join(&hid);
            create_private_dir(&dir).expect("failed to create household dir");
            fs::rename(session, dir.join("session.json")).expect("failed to install session");

            (
                self.household_from(data, Some(&hid))
                    .expect("connected household must exist"),
                cleanup,
            )
        });
        cleanup.run();
        hh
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
            if let Some(hh) = household_mut(data, hid) {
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
        let bytes = rand::random::<[u8; INVITE_LEN]>();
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
                let live_for_hh: Vec<String> = invs
                    .iter()
                    .filter(|(_, i)| i.get("household").and_then(Value::as_str) == Some(hid))
                    .map(|(k, _)| k.clone())
                    .collect();
                let drop_count = live_for_hh
                    .len()
                    .saturating_sub(MAX_INVITES_PER_HOUSEHOLD - 1);
                for old in live_for_hh.into_iter().take(drop_count) {
                    invs.shift_remove(&old);
                }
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
        // Pre-check before `edit_map` so invalid/expired codes never rewrite or fsync `households.json`.
        {
            let data = self.read();
            let invite = data.get("invites")?.as_object()?.get(&key)?;
            if !is_live(invite) {
                return None;
            }
            let hid = invite.get("household")?.as_str()?;
            if !is_valid_hid(hid)
                || !data
                    .get("households")
                    .and_then(Value::as_object)
                    .is_some_and(|hhs| hhs.contains_key(hid))
            {
                return None;
            }
        }
        let uid_key = uid.to_string();
        let joined = self.edit(|data| {
            let invite = data
                .get_mut("invites")
                .and_then(Value::as_object_mut)
                .and_then(|invs| invs.remove(&key))?;
            if !is_live(&invite) {
                return None;
            }
            let hid = invite.get("household")?.as_str()?.to_string();
            let exists = is_valid_hid(&hid)
                && data
                    .get("households")
                    .and_then(Value::as_object)
                    .is_some_and(|hhs| hhs.contains_key(&hid));
            if !exists {
                return None;
            }
            if user_household(data, &uid_key) == Some(hid.as_str()) {
                return self
                    .household_from(data, Some(&hid))
                    .map(|hh| (hh, LeaveCleanup::None));
            }
            let was_approved = uid == self.admin
                || data
                    .get("users")
                    .and_then(Value::as_object)
                    .and_then(|u| u.get(&uid_key))
                    .is_some_and(user_is_approved);
            let cleanup = leave_inner(&self.root, data, uid);
            if let Some(users) = data.get_mut("users").and_then(Value::as_object_mut) {
                users.insert(
                    uid_key,
                    json!({"name": name, "household": hid, "approved": was_approved}),
                );
            }
            self.household_from(data, Some(&hid))
                .map(|hh| (hh, cleanup))
        });
        if let Some((hh, cleanup)) = joined {
            cleanup.run();
            Some(hh)
        } else {
            None
        }
    }

    pub fn leave(&self, uid: i64, hid: &str) {
        let uid_key = uid.to_string();
        let cleanup = self.edit(|data| {
            if user_household(data, &uid_key) == Some(hid) {
                leave_inner(&self.root, data, uid)
            } else {
                LeaveCleanup::None
            }
        });
        cleanup.run();
    }
}
