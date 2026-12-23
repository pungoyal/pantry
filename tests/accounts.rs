use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Duration, Local};
use pantry::accounts::{Accounts, HouseholdUpdate, INVITE_LETTERS};
use pantry::catalog::Qty;
use pantry::store;
use serde_json::{Map, Value, json};

const ADMIN: i64 = 1;
const ASHA: i64 = 2;
const RAVI: i64 = 3;
const MEERA: i64 = 4;

fn login(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, "{}").unwrap();
    path
}

#[test]
fn only_admin_is_allowed_at_first() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Accounts::new(dir.path(), ADMIN);
    assert!(accounts.all().is_empty());
    assert!(accounts.allowed(ADMIN));
    assert!(!accounts.allowed(ASHA));
}

#[test]
fn setup_creates_own_household_then_logs_it_in_again() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Accounts::new(dir.path(), ADMIN);
    accounts.allow(ASHA);
    assert!(accounts.allowed(ASHA));
    assert_eq!(accounts.household_of(ASHA), None);
    assert_eq!(accounts.name(ASHA), ASHA.to_string());

    let hh = accounts.connect(
        ASHA,
        "Asha",
        "addr-home",
        "Home: 12B",
        &login(dir.path(), "s1.json"),
    );
    assert_eq!(hh.id.len(), 8);
    assert!(hh.id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(hh.owner, ASHA);
    assert_eq!(hh.members, vec![ASHA]);
    assert!(hh.state_file().exists());
    assert_eq!(accounts.name(ASHA), "Asha");

    hh.ledger().set_basket(&[("bread".into(), Qty::Packs(1))]);

    let again = accounts.connect(
        ASHA,
        "Asha",
        "addr-work",
        "Work: Tower 3",
        &login(dir.path(), "s2.json"),
    );
    assert_eq!(again.id, hh.id);
    assert_eq!(again.address_id, "addr-work");
    assert_eq!(again.address, "Work: Tower 3");
    assert_eq!(
        again.ledger().basket(),
        vec![("bread".into(), Qty::Packs(1))]
    );
}

#[test]
fn invite_is_single_use_and_expires() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Accounts::new(dir.path(), ADMIN);
    let hh = accounts.connect(
        ASHA,
        "Asha",
        "addr-home",
        "Home: 12B",
        &login(dir.path(), "s.json"),
    );
    let code = accounts.invite(&hh.id);
    assert_eq!(code.len(), 6);
    assert!(code.chars().all(|c| INVITE_LETTERS.contains(c)));
    assert!(!accounts.allowed(RAVI));

    let joined = accounts.join(RAVI, "Ravi", &code.to_lowercase()).unwrap();
    assert_eq!(joined.members, vec![ASHA, RAVI]);
    assert!(accounts.allowed(RAVI));
    assert_eq!(accounts.join(MEERA, "Meera", &code), None);

    let old = accounts.invite(&hh.id);
    let mut data = store::read_map(&accounts.path);
    let expired = (Local::now().naive_local() - Duration::minutes(1))
        .format("%Y-%m-%dT%H:%M:%S%.6f")
        .to_string();
    data["invites"][&old]["expires"] = Value::String(expired);
    store::write(&accounts.path, &Value::Object(data)).unwrap();
    assert_eq!(accounts.join(MEERA, "Meera", &old), None);

    // Expired invites are pruned when generating a new invite.
    let stale = accounts.invite(&hh.id);
    let mut data = store::read_map(&accounts.path);
    data["invites"][&stale]["expires"] = json!("2000-01-01T00:00:00");
    store::write(&accounts.path, &Value::Object(data)).unwrap();
    let fresh = accounts.invite(&hh.id);
    let data = store::read_map(&accounts.path);
    assert!(data["invites"].get(&stale).is_none());
    assert!(data["invites"].get(&fresh).is_some());
}

#[test]
fn owner_leaving_hands_over_and_last_one_out_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Accounts::new(dir.path(), ADMIN);
    let hh = accounts.connect(
        ASHA,
        "Asha",
        "addr-home",
        "Home: 12B",
        &login(dir.path(), "s.json"),
    );
    let code = accounts.invite(&hh.id);
    accounts.join(RAVI, "Ravi", &code).unwrap();
    let extra_invite = accounts.invite(&hh.id);

    accounts.leave(ASHA, &hh.id);
    assert_eq!(accounts.get(&hh.id).unwrap().owner, RAVI);
    assert!(!hh.state_file().exists());
    assert_eq!(accounts.household_of(ASHA), None);
    assert!(accounts.allowed(ASHA));

    accounts.leave(RAVI, &hh.id);
    assert_eq!(accounts.get(&hh.id), None);
    assert!(!hh.dir.exists());
    assert_eq!(accounts.invited(&extra_invite), None);
}

#[test]
fn member_running_setup_gets_their_own_account() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Accounts::new(dir.path(), ADMIN);
    let family = accounts.connect(
        ASHA,
        "Asha",
        "addr-home",
        "Home: 12B",
        &login(dir.path(), "s1.json"),
    );
    let code = accounts.invite(&family.id);
    accounts.join(RAVI, "Ravi", &code).unwrap();

    let own = accounts.connect(
        RAVI,
        "Ravi",
        "addr-flat",
        "Flat: 4A",
        &login(dir.path(), "s2.json"),
    );
    assert_ne!(own.id, family.id);
    assert_eq!(own.owner, RAVI);
    assert_eq!(accounts.get(&family.id).unwrap().members, vec![ASHA]);
}

#[test]
fn settings_are_per_household_with_safe_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Accounts::new(dir.path(), ADMIN);
    let asha = accounts.connect(
        ASHA,
        "Asha",
        "addr-home",
        "Home: 12B",
        &login(dir.path(), "s1.json"),
    );
    let ravi = accounts.connect(
        RAVI,
        "Ravi",
        "addr-flat",
        "Flat: 4A",
        &login(dir.path(), "s2.json"),
    );
    assert_eq!(
        (asha.daily_cap, asha.min_order, asha.place_orders),
        (1000.0, 100.0, true)
    );

    accounts.update(
        &asha.id,
        HouseholdUpdate {
            daily_cap: Some(1500.0),
            min_order: Some(99.0),
            place_orders: Some(false),
            ..Default::default()
        },
    );
    let asha = accounts.get(&asha.id).unwrap();
    let ravi = accounts.get(&ravi.id).unwrap();
    assert_eq!(
        (asha.daily_cap, asha.min_order, asha.place_orders),
        (1500.0, 99.0, false)
    );
    assert_eq!(
        (ravi.daily_cap, ravi.min_order, ravi.place_orders),
        (1000.0, 100.0, true)
    );

    let mut bad = Map::new();
    bad.insert("owner".to_string(), json!(RAVI));
    assert!(accounts.update_settings(&asha.id, &bad).is_err());
    assert_eq!(accounts.get(&asha.id).unwrap().owner, ASHA);
}

#[test]
fn leave_is_scoped_and_own_invite_is_harmless() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Accounts::new(dir.path(), ADMIN);
    let hh = accounts.connect(
        ASHA,
        "Asha",
        "addr-home",
        "Home: 12B",
        &login(dir.path(), "s.json"),
    );
    let code1 = accounts.invite(&hh.id);
    accounts.join(RAVI, "Ravi", &code1).unwrap();
    let code2 = accounts.invite(&hh.id);
    assert_eq!(accounts.join(ASHA, "Asha", &code2).unwrap().owner, ASHA);
    accounts.leave(RAVI, "elsewhere");
    assert_eq!(accounts.get(&hh.id).unwrap().members, vec![ASHA, RAVI]);
}

#[test]
fn people_are_admin_and_everyone_let_in() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Accounts::new(dir.path(), ADMIN);
    accounts.allow(7);
    accounts.allow(ADMIN);
    assert_eq!(accounts.people(), vec![ADMIN, 7, ADMIN]);
}

#[test]
fn invite_can_be_looked_at_without_using_it() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Accounts::new(dir.path(), ADMIN);
    let code = accounts.invite("h1");
    assert_eq!(
        accounts.invited(&code.to_lowercase()).as_deref(),
        Some("h1")
    );
    assert_eq!(accounts.invited(&code).as_deref(), Some("h1"));
    assert_eq!(accounts.invited("NOSUCH"), None);

    let mut data = store::read_map(&accounts.path);
    data["invites"][&code]["expires"] = json!("2000-01-01T00:00:00");
    store::write(&accounts.path, &Value::Object(data)).unwrap();
    assert_eq!(accounts.invited(&code), None);
}

#[test]
fn legacy_household_missing_fields_merges_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Accounts::new(dir.path(), ADMIN);
    store::write(
        &accounts.path,
        &json!({
            "households": {"deadbeef": {"owner": ASHA}},
            "users": {"2": {"name": "Asha", "household": "deadbeef"}},
        }),
    )
    .unwrap();
    let hh = accounts.get("deadbeef").unwrap();
    assert_eq!(hh.address_id, "");
    assert_eq!(hh.address, "");
    assert_eq!(hh.daily_cap, 1000.0);
    assert_eq!(hh.min_order, 100.0);
    assert!(hh.place_orders);
    assert_eq!(hh.members, vec![ASHA]);
}
