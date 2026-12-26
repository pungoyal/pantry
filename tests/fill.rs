use indexmap::IndexMap;
use pantry::catalog::Product;
use pantry::fill::{Offer, cheapest};

fn milk(size: &str) -> Product {
    Product::new("Milk", size, format!("/m/pvid/{size}"))
}

type Row = (Product, i64, i64, Option<f64>);
type Case = (i64, Vec<Row>, Vec<(Product, i64)>);

fn make_offers(rows: Vec<Row>) -> Vec<Offer> {
    rows.into_iter()
        .map(|(product, size, most, price)| Offer {
            product,
            size,
            most,
            price,
        })
        .collect()
}

fn packs(entries: Vec<(Product, i64)>) -> IndexMap<Product, i64> {
    entries.into_iter().collect()
}

#[test]
fn cheapest_cases() {
    let litre = milk("1 l");
    let half = milk("500 ml");
    let five = milk("5 l");
    let three_quarters = milk("750 ml");

    let cases: Vec<Case> = vec![
        (
            2000,
            vec![
                (litre.clone(), 1000, 3, Some(70.0)),
                (half.clone(), 500, 9, Some(36.0)),
            ],
            vec![(litre.clone(), 2)],
        ),
        // cheaper in pouches
        (
            2000,
            vec![
                (litre.clone(), 1000, 3, Some(74.0)),
                (half.clone(), 500, 9, Some(36.0)),
            ],
            vec![(half.clone(), 4)],
        ),
        // the shop's limit
        (
            2000,
            vec![
                (litre.clone(), 1000, 1, Some(70.0)),
                (half.clone(), 500, 9, Some(36.0)),
            ],
            vec![(litre.clone(), 1), (half.clone(), 2)],
        ),
        // the smallest pack that covers it
        (
            300,
            vec![
                (litre.clone(), 1000, 3, Some(70.0)),
                (half.clone(), 500, 9, Some(36.0)),
            ],
            vec![(half.clone(), 1)],
        ),
        // exactly, cheaper
        (
            1500,
            vec![
                (litre.clone(), 1000, 5, Some(70.0)),
                (three_quarters.clone(), 750, 5, Some(50.0)),
            ],
            vec![(three_quarters, 2)],
        ),
        // never far over: short instead
        (
            2000,
            vec![
                (litre.clone(), 1000, 1, Some(70.0)),
                (five.clone(), 5000, 2, Some(300.0)),
            ],
            vec![(litre.clone(), 1)],
        ),
        // as near as the limits allow
        (
            3000,
            vec![
                (litre.clone(), 1000, 1, Some(70.0)),
                (half.clone(), 500, 1, Some(36.0)),
            ],
            vec![(litre.clone(), 1), (half.clone(), 1)],
        ),
        // far too big
        (300, vec![(five, 5000, 1, Some(300.0))], vec![]),
        // twice what was asked, the only size there is
        (
            500,
            vec![(litre.clone(), 1000, 3, Some(70.0))],
            vec![(litre.clone(), 1)],
        ),
        // a known price first
        (
            2,
            vec![
                (litre.clone(), 1, 9, None),
                (half.clone(), 1, 9, Some(36.0)),
            ],
            vec![(half.clone(), 2)],
        ),
    ];

    for (idx, (want, rows, expected)) in cases.into_iter().enumerate() {
        assert_eq!(
            cheapest(want, &make_offers(rows)),
            packs(expected),
            "case #{idx} (want={want})"
        );
    }
}

#[test]
fn cheapest_empty_and_fewer_packs_tiebreak_and_max_packs() {
    assert!(cheapest(1000, &[]).is_empty());

    // Same total cost (70): prefer 1x 1L over 2x 500ml
    let litre = milk("1 l");
    let half = milk("500 ml");
    assert_eq!(
        cheapest(
            1000,
            &make_offers(vec![
                (half.clone(), 500, 10, Some(35.0)),
                (litre.clone(), 1000, 10, Some(70.0)),
            ])
        ),
        packs(vec![(litre.clone(), 1)])
    );

    // MAX_PACKS = 12 caps single-size count
    assert_eq!(
        cheapest(20, &make_offers(vec![(half.clone(), 1, 50, Some(10.0))])),
        packs(vec![(half, 12)])
    );
}

#[test]
fn cheapest_handles_extreme_and_non_positive_inputs_without_overflow() {
    let litre = milk("1 l");
    let huge = milk("huge");

    // want = i64::MAX must not overflow want + min_size - 1 or 2 * want.
    assert_eq!(
        cheapest(
            i64::MAX,
            &make_offers(vec![(litre.clone(), 1000, 50, Some(70.0))])
        ),
        packs(vec![(litre.clone(), 12)])
    );

    // n * o.size overflow breaks cleanly and picks the largest representable fit.
    assert_eq!(
        cheapest(
            i64::MAX,
            &make_offers(vec![(huge.clone(), i64::MAX / 2 + 1, 12, Some(70.0))])
        ),
        packs(vec![(huge, 1)])
    );

    // Non-positive want, non-positive sizes, and negative stock limits never panic or drop valid offers.
    assert!(cheapest(0, &make_offers(vec![(litre.clone(), 1000, 5, Some(70.0))])).is_empty());
    assert!(
        cheapest(
            i64::MIN,
            &make_offers(vec![(litre.clone(), 1000, 5, Some(70.0))])
        )
        .is_empty()
    );
    assert!(cheapest(1000, &make_offers(vec![(litre.clone(), 0, 5, Some(70.0))])).is_empty());
    assert_eq!(
        cheapest(
            1000,
            &make_offers(vec![
                (milk("bad"), 1000, -1, Some(10.0)),
                (litre.clone(), 1000, 3, Some(70.0)),
            ])
        ),
        packs(vec![(litre, 1)])
    );
}
