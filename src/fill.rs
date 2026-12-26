//! How much of an item -> packs to buy: the cheapest mix of the sizes on sale, within each one's limit.

use std::cmp::Ordering;

use indexmap::IndexMap;

use crate::catalog::Product;

pub const MAX_PACKS: i64 = 12;
pub const UNPRICED: f64 = 1_000_000.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    pub product: Product,
    pub size: i64,
    pub most: i64,
    pub price: Option<f64>,
}

#[derive(Clone)]
struct State {
    cost: f64,
    packs: i64,
    counts: Vec<i64>,
}

fn cmp_cost_packs(a: &State, b: &State) -> Ordering {
    a.cost
        .total_cmp(&b.cost)
        .then_with(|| a.packs.cmp(&b.packs))
}

fn cmp_full(a: &State, b: &State) -> Ordering {
    cmp_cost_packs(a, b).then_with(|| a.counts.cmp(&b.counts))
}

/// `{product: packs}`: the cheapest mix making `want`, over by less than its smallest pack and at most
/// twice `want` (300 ml from a 500 ml pack, not a 5 l one); when the limits can't reach that, the most
/// under `want`, cheapest. Ties go to fewer packs.
pub fn cheapest(want: i64, offers: &[Offer]) -> IndexMap<Product, i64> {
    if offers.is_empty() || want <= 0 {
        return IndexMap::new();
    }
    let Some(min_size) = offers.iter().map(|o| o.size).filter(|&s| s > 0).min() else {
        return IndexMap::new();
    };
    let top = want
        .saturating_add(min_size.saturating_sub(1))
        .min(want.saturating_mul(2));

    let mut best: IndexMap<i64, State> = IndexMap::new();
    best.insert(
        0,
        State {
            cost: 0.0,
            packs: 0,
            counts: Vec::new(),
        },
    );

    for o in offers {
        let unit = o.price.unwrap_or(UNPRICED);
        let max_n = if o.size > 0 {
            o.most.clamp(0, MAX_PACKS)
        } else {
            0
        };
        let mut grown: IndexMap<i64, State> = IndexMap::new();
        for (&got, state) in &best {
            for n in 0..=max_n {
                let Some(total) = n.checked_mul(o.size).and_then(|add| got.checked_add(add)) else {
                    break;
                };
                if total > top {
                    break;
                }
                let mut counts = Vec::with_capacity(state.counts.len() + 1);
                counts.extend_from_slice(&state.counts);
                counts.push(n);
                let next = State {
                    cost: state.cost + n as f64 * unit,
                    packs: state.packs.saturating_add(n),
                    counts,
                };
                match grown.get_mut(&total) {
                    Some(prev) if cmp_cost_packs(&next, prev) == Ordering::Less => *prev = next,
                    Some(_) => {}
                    None => {
                        grown.insert(total, next);
                    }
                }
            }
        }
        best = grown;
    }

    let chosen = best
        .iter()
        .filter(|&(got, _)| *got >= want)
        .map(|(_, s)| s)
        .min_by(|a, b| cmp_full(a, b))
        .or_else(|| {
            best.iter()
                .max_by(|(ag, as_), (bg, bs_)| {
                    ag.cmp(bg)
                        .then_with(|| bs_.cost.total_cmp(&as_.cost))
                        .then_with(|| bs_.packs.cmp(&as_.packs))
                })
                .map(|(_, s)| s)
        });

    let Some(chosen) = chosen else {
        return IndexMap::new();
    };

    let mut result = IndexMap::new();
    for (o, &n) in offers.iter().zip(chosen.counts.iter()) {
        if n > 0 {
            result.insert(o.product.clone(), n);
        }
    }
    result
}
