//! How much of an item -> packs to buy: the cheapest mix of the sizes on sale, within each one's limit.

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

pub fn cheapest(_want: i64, _offers: &[Offer]) -> IndexMap<Product, i64> {
    todo!("implemented by core-data worker")
}
