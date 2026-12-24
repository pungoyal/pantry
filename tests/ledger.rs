use chrono::{NaiveDate, NaiveDateTime};
use pantry::catalog::Qty;
use pantry::ledger::Ledger;
use pantry::store;
use serde_json::json;

#[test]
fn spend_counts_placed_and_unconfirmed() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(dir.path().join("ledger.json"));
    let id1 = ledger.begin(&[("egg".into(), Qty::Packs(1))], 87.0);
    ledger.finish(&id1, "placed");
    let id2 = ledger.begin(&[("milk".into(), Qty::Packs(1))], 60.0);
    ledger.finish(&id2, "unknown");
    let id3 = ledger.begin(&[("bread".into(), Qty::Packs(1))], 75.0);
    ledger.finish(&id3, "failed");
    assert_eq!(ledger.spent_today(), 147.0);

    // In-flight "placing" also counts toward spent_today.
    let _id4 = ledger.begin(&[("curd".into(), Qty::Packs(1))], 40.0);
    assert_eq!(ledger.spent_today(), 187.0);
}

#[test]
fn interrupted_attempts_are_reported_until_finished() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(dir.path().join("ledger.json"));
    let attempt = ledger.begin(&[("egg".into(), Qty::Packs(1))], 87.0);
    assert!(ledger.placing());
    let interrupted = ledger.interrupted();
    assert_eq!(
        interrupted.iter().map(|o| o.total).collect::<Vec<_>>(),
        vec![Some(87.0)]
    );
    assert_eq!(
        interrupted
            .iter()
            .map(|o| o.id.as_str())
            .collect::<Vec<_>>(),
        vec![attempt.as_str()]
    );
    ledger.finish(&attempt, "unknown");
    assert!(!ledger.placing());
    assert!(ledger.interrupted().is_empty());
    assert_eq!(ledger.spent_today(), 87.0);
}

#[test]
fn due_uses_usual_gap_and_skips_lapsed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.json");
    let mut orders = Vec::new();
    for (i, d) in ["2026-10-01", "2026-10-05", "2026-10-09"]
        .iter()
        .enumerate()
    {
        orders.push(json!({
            "id": i.to_string(),
            "day": d,
            "at": d,
            "status": "placed",
            "total": 1,
            "items": [["egg", 1]],
        }));
    }
    for (i, d) in ["2026-08-01", "2026-08-03", "2026-08-05"]
        .iter()
        .enumerate()
    {
        orders.push(json!({
            "id": format!("s{i}"),
            "day": d,
            "at": d,
            "status": "placed",
            "total": 1,
            "items": [["skyr", 2]],
        }));
    }
    store::write(&path, &json!({"orders": orders})).unwrap();
    let ledger = Ledger::new(path);
    assert_eq!(
        ledger.due(Some(NaiveDate::from_ymd_opt(2026, 10, 12).unwrap())),
        vec![]
    );
    assert_eq!(
        ledger.due(Some(NaiveDate::from_ymd_opt(2026, 10, 14).unwrap())),
        vec![("egg".to_string(), Qty::Packs(1))]
    );
}

#[test]
fn basket_is_kept_alongside_orders() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(dir.path().join("ledger.json"));
    ledger.set_basket(&[("bread".into(), Qty::Packs(1))]);
    let id = ledger.begin(&[("egg".into(), Qty::Packs(1))], 87.0);
    ledger.finish(&id, "placed");
    assert_eq!(ledger.basket(), vec![("bread".into(), Qty::Packs(1))]);
    assert_eq!(ledger.spent_today(), 87.0);
    ledger.set_basket(&[]);
    assert!(ledger.basket().is_empty());
}

#[test]
fn basket_pruning_others_asked_hold_offer_address_and_order_cap() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(dir.path().join("ledger.json"));

    ledger.set_basket(&[
        ("milk".into(), Qty::Amount("1 l".into())),
        ("egg".into(), Qty::Packs(2)),
    ]);
    ledger.set_address(Some(("addr-1", "Office")));
    ledger.set_asked("milk", 10, Some(99), "now");
    ledger.set_asked("egg", 10, None, "hold");
    ledger.set_others("egg", true);
    assert!(ledger.asked().get("egg").is_none());
    assert_eq!(ledger.others().get("egg"), Some(&true));
    assert_eq!(
        ledger.asked().get("milk"),
        Some(&(10, Some(99), "now".to_string()))
    );

    // Dropping milk prunes its asked entry, keeps egg & address.
    ledger.set_basket(&[("egg".into(), Qty::Packs(2))]);
    assert!(ledger.asked().is_empty());
    assert_eq!(ledger.others().get("egg"), Some(&true));
    assert_eq!(
        ledger.address(),
        Some(("addr-1".to_string(), "Office".to_string()))
    );

    // Emptying basket clears address and remaining others.
    ledger.set_basket(&[]);
    assert_eq!(ledger.address(), None);
    assert!(ledger.others().is_empty());

    // Hold and offer roundtrip.
    let until = NaiveDateTime::parse_from_str("2026-10-05T09:15:30", "%Y-%m-%dT%H:%M:%S").unwrap();
    ledger.set_hold(Some((42, until)));
    assert_eq!(ledger.hold(), Some((42, until)));
    ledger.set_hold(None);
    assert_eq!(ledger.hold(), None);

    ledger.set_offer(Some((42, 777)));
    assert_eq!(ledger.offer(), Some((42, 777)));
    ledger.set_offer(None);
    assert_eq!(ledger.offer(), None);

    // bought() only returns placed items for key.
    let o1 = ledger.begin(&[("egg".into(), Qty::Packs(2))], 50.0);
    ledger.finish(&o1, "placed");
    let o2 = ledger.begin(&[("egg".into(), Qty::Packs(5))], 100.0);
    ledger.finish(&o2, "failed");
    assert_eq!(ledger.bought("egg"), vec![Qty::Packs(2)]);

    // Order history capped at last 1000.
    let existing: Vec<_> = (0..1005)
        .map(|i| {
            json!({
                "id": format!("{i:08x}"),
                "day": "2026-01-01",
                "at": "2026-01-01T00:00:00",
                "status": "placed",
                "total": 1.0,
                "items": [],
            })
        })
        .collect();
    store::write(&ledger.path, &json!({"orders": existing})).unwrap();
    let last_id = ledger.begin(&[], 10.0);
    let orders = ledger.orders();
    assert_eq!(orders.len(), 1000);
    assert_eq!(orders.last().unwrap().id, last_id);
}
