use std::collections::HashMap;
use std::path::Path;

use pantry::catalog::{
    Catalog, Choice, PACK, Product, Qty, add_qty, amount, combine, grouped, is_size, measure,
    normalize, plan, rupees, shown, strip_quantity,
};
use pantry::store;
use serde_json::json;

fn eggs() -> Product {
    Product::new("Urban White Eggs", "1 pack (10 pcs)", "/pn/eggs/pvid/1")
}

fn bread() -> Product {
    Product::new("Multigrain Bread", "1 pack (400 g)", "/pn/bread/pvid/2")
}

fn one(product: Product) -> Choice {
    let name = product.name.clone();
    Choice::new(name, vec![product])
}

fn make_catalog(dir: &Path) -> Catalog {
    let path = dir.join("catalog.json");
    store::write(
        &path,
        &json!({
            "egg": {"aliases": ["anda"], "max_qty": 3, "options": [eggs()]},
            "bread": {"aliases": [], "options": [bread()]},
            "milk": {"aliases": ["doodh"], "options": []},
        }),
    )
    .unwrap();
    Catalog::new(path)
}

#[test]
fn lookup_by_name_or_alias() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = make_catalog(dir.path());
    assert_eq!(catalog.lookup("Anda").as_deref(), Some("egg"));
    assert_eq!(catalog.lookup("egg").as_deref(), Some("egg"));
    assert_eq!(catalog.lookup("pomegranate"), None);
    assert_eq!(catalog.words(), vec!["egg (anda)", "bread", "milk (doodh)"]);
    assert_eq!(
        catalog.vocabulary(),
        vec!["egg", "anda", "bread", "milk", "doodh"]
    );
}

#[test]
fn normalize_keeps_indic_scripts() {
    assert_eq!(normalize("Mummy's Home!"), "mummy s home");
    assert_eq!(normalize("2 दूध, आधा किलो पनीर!"), "2 दूध आधा किलो पनीर");
    assert_eq!(normalize("दो दूध। ब्रेड ऑफिस॥"), "दो दूध ब्रेड ऑफिस");
    // NFD decomposed café -> NFC composed café
    assert_eq!(normalize("Cafe\u{0301}"), "caf\u{00e9}");
    assert_eq!(normalize("Straße"), "strasse");
}

#[test]
fn plan_splits_ready_and_to_pick() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = make_catalog(dir.path());
    let p = plan(
        &[
            ("egg".into(), Qty::Packs(10)),
            ("Bread".into(), Qty::Packs(1)),
            ("doodh".into(), Qty::Packs(1)),
            ("anar".into(), Qty::Packs(1)),
        ],
        &catalog,
    );
    assert_eq!(
        p.ready,
        vec![
            ("egg".into(), Qty::Packs(10)),
            ("bread".into(), Qty::Packs(1))
        ]
    );
    assert_eq!(
        p.to_pick,
        vec![
            ("milk".into(), Qty::Packs(1)),
            ("anar".into(), Qty::Packs(1))
        ]
    );
}

#[test]
fn plan_merges_repeats() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = make_catalog(dir.path());
    assert_eq!(
        plan(
            &[
                ("anda".into(), Qty::Packs(1)),
                ("egg".into(), Qty::Packs(2))
            ],
            &catalog
        )
        .ready,
        vec![("egg".into(), Qty::Packs(3))]
    );
    assert_eq!(
        plan(
            &[
                ("bread".into(), Qty::Amount("500 g".into())),
                ("bread".into(), Qty::Amount("1 kg".into()))
            ],
            &catalog
        )
        .ready,
        vec![("bread".into(), Qty::Amount("1.5 kg".into()))]
    );
    assert_eq!(
        plan(
            &[
                ("bread".into(), Qty::Packs(2)),
                ("bread".into(), Qty::Amount("1 kg".into()))
            ],
            &catalog
        )
        .ready,
        vec![("bread".into(), Qty::Amount("1 kg".into()))]
    );
}

#[test]
fn measure_cases() {
    let cases = [
        ("1 L", Some((1000, "ml"))),
        ("1 pack (2 x 500 g)", Some((1000, "g"))),
        ("500 ml x 2", Some((1000, "ml"))),
        ("1.5 kg", Some((1500, "g"))),
        ("6 pcs", None),
        ("0 ml", None),
        ("", None),
        ("1 kilogram", Some((1000, "g"))),
        ("1000 mg", Some((1, "g"))),
        ("100 gold", None),
        ("500 mlx2", None),
        ("a2 x 500 g", Some((500, "g"))),
        ("1.2.3 kg", None),
        ("pack of 6", None),
    ];
    for (size, expected) in cases {
        assert_eq!(
            measure(size),
            expected.map(|(v, u)| (v, u.to_string())),
            "measure({size:?})"
        );
    }
}

#[test]
fn choice_wants_amount_or_counts_usual_pack() {
    let milk = Choice::new(
        "Amul Cow Milk",
        vec![
            Product::new("Amul Cow Milk", "500 ml", "/a/pvid/1"),
            Product::new("Amul Cow Milk", "1 l", "/a/pvid/2"),
        ],
    );
    assert_eq!(
        milk.wants(&Qty::Amount("2 l".into())),
        Some((2000, "ml".into()))
    );
    assert_eq!(milk.wants(&Qty::Packs(3)), Some((1500, "ml".into())));
    assert_eq!(milk.wants(&Qty::Amount("1 kg".into())), None);
    assert_eq!(
        Choice::new("Eggs", vec![eggs()]).wants(&Qty::Packs(2)),
        Some((2, PACK.into()))
    );
}

#[test]
fn search_results_group_into_products_in_all_their_sizes() {
    let mut litre = Product::new("Amul Cow Milk", "1 l", "/a/pvid/1 l");
    litre.family = "a".into();
    let mut half = Product::new("Amul Cow Milk", "500 ml", "/a/pvid/500 ml");
    half.family = "a".into();
    let toned = Product::new("Amul Taaza Toned Milk", "1 l", "/t/pvid/1");
    let named = Product::new("Mother Dairy Cow Milk 500 ml", "500 ml", "/m/pvid/1");
    let named_litre = Product::new("Mother Dairy Cow Milk 1 L", "1 l", "/m/pvid/2");

    let found = grouped(
        &[
            litre.clone(),
            toned.clone(),
            half.clone(),
            named.clone(),
            named_litre,
        ],
        4,
    );
    let summary: Vec<(String, Vec<String>)> = found
        .into_iter()
        .map(|c| (c.name, c.sizes.into_iter().map(|p| p.size).collect()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("Amul Cow Milk".into(), vec!["500 ml".into(), "1 l".into()]),
            ("Amul Taaza Toned Milk".into(), vec!["1 l".into()]),
            (
                "Mother Dairy Cow Milk".into(),
                vec!["500 ml".into(), "1 l".into()]
            ),
        ]
    );

    assert_eq!(grouped(&[litre.clone(), toned, named], 2).len(), 2);

    let mut loose = Product::new("Amul Cow Milk", "1 pouch", "/a/pvid/3");
    loose.family = "a".into();
    let sizes: Vec<String> = grouped(&[loose, litre, half], 1)[0]
        .sizes
        .iter()
        .map(|p| p.size.clone())
        .collect();
    assert_eq!(sizes, vec!["500 ml", "1 l", "1 pouch"]);
}

#[test]
fn learn_puts_pick_first_with_its_usual_pack() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = make_catalog(dir.path());
    let half = Product::new("Brown Eggs", "6 pcs", "/b/pvid/3");
    let litre = Product::new("Brown Eggs", "12 pcs", "/b/pvid/4");

    assert_eq!(
        catalog.learn(
            "anda",
            &Choice::new("Brown Eggs", vec![half.clone(), litre.clone()]),
            Some(&litre)
        ),
        "egg"
    );
    let cs = catalog.choices("egg");
    assert_eq!(cs.len(), 2);
    assert_eq!(
        cs[0]
            .sizes
            .iter()
            .map(|p| p.url.as_str())
            .collect::<Vec<_>>(),
        vec![litre.url.as_str(), half.url.as_str()]
    );
    assert_eq!(cs[1].sizes, vec![eggs()]);

    // Unknown fields like max_qty are preserved on disk, while legacy options is popped.
    let raw = store::read_map(&catalog.path);
    assert_eq!(raw["egg"]["max_qty"], 3);
    assert!(raw["egg"].get("options").is_none());

    catalog.learn("egg", &Choice::new("Brown Eggs", vec![half]), None);
    let names: Vec<String> = catalog.choices("egg").into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["Brown Eggs", "Urban White Eggs"]);

    assert_eq!(
        catalog.learn(
            "anar",
            &one(Product::new("Pomegranate", "4 pcs", "/pn/anar/pvid/4")),
            None
        ),
        "anar"
    );

    // Caps at MAX_CHOICES = 3
    catalog.learn(
        "egg",
        &one(Product::new("Third Eggs", "6 pcs", "/c/pvid/5")),
        None,
    );
    catalog.learn(
        "egg",
        &one(Product::new("Fourth Eggs", "6 pcs", "/d/pvid/6")),
        None,
    );
    let names: Vec<String> = catalog.choices("egg").into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["Fourth Eggs", "Third Eggs", "Brown Eggs"]);
}

#[test]
fn one_product_saved_before_28_oct_in_two_sizes_is_one_choice_latest_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.json");
    let sizes = vec![
        Product::new("Milk", "1 l", "/m/pvid/1 l"),
        Product::new("Milk", "500 ml", "/m/pvid/500 ml"),
    ];
    store::write(&path, &json!({"milk": {"options": sizes}})).unwrap();
    let got: Vec<Vec<String>> = Catalog::new(path)
        .choices("milk")
        .into_iter()
        .map(|c| c.sizes.into_iter().map(|p| p.size).collect())
        .collect();
    assert_eq!(got, vec![vec!["1 l".to_string(), "500 ml".to_string()]]);
}

#[test]
fn single_product_entry_in_choices_and_empty_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.json");
    let single = json!({
        "name": "Amul",
        "size": "Amul Gold Milk 500 ml",
        "url": "/pn/amul/pvid/99",
        "price": "₹33"
    });
    let empty = json!({"name": "Empty", "sizes": []});
    store::write(&path, &json!({"milk": {"choices": [empty, single]}})).unwrap();
    let cs = Catalog::new(path).choices("milk");
    assert_eq!(cs.len(), 1);
    assert_eq!(cs[0].sizes[0].name, "Amul Gold Milk 500 ml");
    assert_eq!(cs[0].sizes[0].size, "");
}

#[test]
fn reprice_keeps_old_picks() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = make_catalog(dir.path());
    let prices = HashMap::from([(eggs().url, "₹89".to_string())]);
    catalog.reprice(&prices).unwrap();
    assert_eq!(catalog.choices("egg")[0].sizes[0].price, "₹89");
    let raw = store::read_map(&catalog.path);
    assert_eq!(raw["egg"]["max_qty"], 3);
    assert!(raw["egg"].get("options").is_none());
}

#[test]
fn combine_adds_new_list_to_basket() {
    assert_eq!(
        combine(
            &[
                ("egg".into(), Qty::Packs(2)),
                ("milk".into(), Qty::Amount("1 l".into()))
            ],
            &[
                ("egg".into(), Qty::Packs(2)),
                ("milk".into(), Qty::Amount("500 ml".into())),
                ("bread".into(), Qty::Packs(1))
            ],
        ),
        vec![
            ("egg".into(), Qty::Packs(4)),
            ("milk".into(), Qty::Amount("1.5 l".into())),
            ("bread".into(), Qty::Packs(1)),
        ]
    );
}

#[test]
fn pick_saved_with_brand_as_name_reads_as_full_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.json");
    let url = "/pn/elle-18-eyedrama-kajal-bold-black/pvid/0006f6cd-ed90-49ea-9e8d-bcddaebe00c4";
    let kajal = json!({
        "name": "Elle 18",
        "size": "Elle 18 Eyedrama Kajal Bold Black",
        "url": url,
        "price": "₹119",
    });
    store::write(&path, &json!({"kajal": {"options": [kajal]}})).unwrap();
    let catalog = Catalog::new(path);
    let mut lemon = Product::new("Lemon", "1 pc", "/pn/lemon/pvid/0cc2ba2e");
    lemon.price = "₹51".into();
    catalog.learn("lemon", &one(lemon), None);

    let kajal_sizes: Vec<Vec<Product>> = catalog
        .choices("kajal")
        .into_iter()
        .map(|c| c.sizes)
        .collect();
    assert_eq!(kajal_sizes.len(), 1);
    assert_eq!(kajal_sizes[0].len(), 1);
    let k = &kajal_sizes[0][0];
    assert_eq!(k.name, "Elle 18 Eyedrama Kajal Bold Black");
    assert_eq!(k.size, "");
    assert_eq!(k.label(), k.name);
    assert_eq!(k.variant(), "0006f6cd-ed90-49ea-9e8d-bcddaebe00c4");
    assert_eq!(catalog.choices("lemon")[0].sizes[0].label(), "Lemon (1 pc)");
}

#[test]
fn pick_with_size_only_in_name_measures() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.json");
    let old = json!({
        "name": "Amul",
        "size": "Amul Taaza Toned Milk 500 ml",
        "url": "/pn/taaza/pvid/1",
        "price": "₹28",
    });
    store::write(&path, &json!({"milk": {"options": [old]}})).unwrap();
    let choices = Catalog::new(path).choices("milk");
    assert_eq!(choices.len(), 1);
    let milk = &choices[0];
    assert_eq!(
        milk.wants(&Qty::Amount("2 l".into())),
        Some((2000, "ml".into()))
    );
    assert_eq!(milk.wants(&Qty::Packs(2)), Some((1000, "ml".into())));
}

#[test]
fn reset_clears_choices_and_preserves_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = make_catalog(dir.path());
    let saved_keys: Vec<String> = catalog.saved().into_iter().map(|(k, _)| k).collect();
    assert_eq!(saved_keys, vec!["bread", "egg"]);
    assert_eq!(catalog.reset("Anda").as_deref(), Some("egg"));
    assert!(catalog.choices("egg").is_empty());
    assert_eq!(catalog.lookup("anda").as_deref(), Some("egg"));
    assert_eq!(catalog.reset("egg"), None);
    assert_eq!(catalog.reset("unknown"), None);

    catalog.learn("egg", &one(eggs()), None);
    assert_eq!(catalog.choices("egg")[0].sizes, vec![eggs()]);

    assert_eq!(catalog.reset_all(), vec!["bread", "egg"]);
    assert!(catalog.saved().is_empty());
    assert!(catalog.reset_all().is_empty());
}

#[test]
fn helpers_formatting_and_parsing() {
    assert_eq!(amount(2000.0, "ml"), "2 l");
    assert_eq!(amount(1500.0, "g"), "1.5 kg");
    assert_eq!(amount(500.0, "g"), "500 g");
    assert_eq!(shown(&Qty::Packs(3)), "×3");
    assert_eq!(shown(&Qty::Amount("2 l".into())), "2 l");
    assert_eq!(rupees("₹1,104"), Some(1104.0));
    assert_eq!(rupees("₹50.50"), Some(50.5));
    assert_eq!(rupees(""), None);
    assert_eq!(rupees("free"), None);
    assert!(is_size("1 kg (Medium)"));
    assert!(is_size("500 ml Bottle"));
    assert!(is_size("pack of 6"));
    assert!(!is_size("3 Pcs Sponge Wipe"));
    assert!(!is_size("Onion 1 kg"));
    assert_eq!(strip_quantity("Milk 500 ml Pack"), "Milk   Pack");
}

#[test]
fn quantity_math_saturates_or_rejects_overflow_without_wrapping() {
    let milk = Choice::new(
        "Amul Cow Milk",
        vec![Product::new("Amul Cow Milk", "500 ml", "/a/pvid/1")],
    );

    // Choice::wants saturates positive overflow and rejects negative packs.
    assert_eq!(
        milk.wants(&Qty::Packs(i64::MAX)),
        Some((i64::MAX, "ml".into()))
    );
    assert_eq!(milk.wants(&Qty::Packs(-1)), None);

    // measure rejects overflowing multipliers, unparseable huge counts, and out-of-range values.
    assert_eq!(measure("100000000000 x 500 g x 100000000000"), None);
    assert_eq!(measure("99999999999999999999999 x 500 g"), None);
    assert_eq!(measure("999999999999999999999 kg"), None);

    // add_qty saturates pack and amount sums instead of wrapping negative or panicking.
    assert_eq!(
        add_qty(Some(&Qty::Packs(i64::MAX)), &Qty::Packs(5)),
        Qty::Packs(i64::MAX)
    );
    let huge_amt = Qty::Amount("5000000000000000 kg".into());
    match add_qty(Some(&huge_amt), &huge_amt) {
        Qty::Amount(s) => assert!(!s.starts_with('-') && s.ends_with(" kg"), "got {s}"),
        other => panic!("expected Qty::Amount, got {other:?}"),
    }
}
