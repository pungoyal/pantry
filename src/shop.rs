//! Zepto through its official MCP server.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::Value;

use crate::catalog::Product;
use crate::fmt::fmt_g;
use crate::http::{HttpClient, UreqHttpClient};

pub const SITE: &str = "https://www.zepto.com";
pub const MCP: &str = "https://mcp.zepto.co.in/mcp";
pub const RESOURCE: &str = "https://mcp.zepto.co.in";
pub const AUTH: &str = "https://auth.zepto.co.in";
pub const REDIRECT: &str = "http://localhost/callback";
pub const SCOPES: &str = "tools:read tools:write dev.ucp.shopping.cart:manage dev.ucp.shopping.catalog.search:read dev.ucp.shopping.catalog.lookup:read dev.ucp.common.location.search:read dev.ucp.common.location.lookup:read dev.ucp.shopping.order:manage dev.ucp.shopping.checkout:manage";
pub const TIMEOUT_SECS: u64 = 60;
pub const RENEW_SECS: f64 = 3.0 * 86400.0;
pub const DEVICE: &str = "pantry";
pub const NOT_CONNECTED: &str =
    "this account is not connected to the shop; its owner can /setup again";
pub const LOGIN_EXPIRED: &str = "the shop login has expired; the account's owner can /setup again";
pub const NOT_ANSWERING: &str = "the shop is not answering; try again in a minute";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{text}")]
pub struct ShopError {
    pub text: String,
    pub logged: String,
}

impl ShopError {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            logged: text.clone(),
            text,
        }
    }

    pub fn with_logged(text: impl Into<String>, logged: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            logged: logged.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    pub address_id: String,
    pub budget: f64,
}

impl Rules {
    pub fn over(&self, total: f64) -> Option<String> {
        if total > self.budget {
            Some(format!(
                "₹{} is more than what is left of today's limit (₹{})",
                fmt_g(total),
                fmt_g(self.budget)
            ))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub id: String,
    pub label: String,
    pub line: String,
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.label, self.line)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cart {
    pub total: Option<f64>,
    pub item_total: f64,
    pub problems: Vec<String>,
    pub cod: bool,
    pub prices: IndexMap<Product, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stock {
    Available(i64),
    Unavailable(String),
}

pub trait ShopLogin: Send {
    fn request_otp(&mut self, phone: &str) -> Result<(), ShopError>;
    fn enter_otp(&mut self, code: &str) -> Result<Value, ShopError>;
}

pub trait LoginFactory: Send + Sync {
    fn create(&self) -> Box<dyn ShopLogin>;
}

pub trait ShopSession: Send {
    fn addresses(&mut self) -> Result<Vec<Address>, ShopError>;
    fn deliver_to(&mut self, address_id: &str) -> Result<Address, ShopError>;
    fn search(&mut self, query: &str, limit: usize) -> Result<Vec<Product>, ShopError>;
    fn stock(&mut self, product: &Product) -> Result<Stock, ShopError>;
    fn price(&self, product: &Product) -> String;
    fn fill(&mut self, items: &IndexMap<Product, i64>) -> Result<(), ShopError>;
    fn review(
        &mut self,
        expected: &IndexMap<Product, i64>,
        rules: &Rules,
    ) -> Result<Cart, ShopError>;
    fn place(&mut self, rules: &Rules, cod: bool) -> Result<Option<String>, ShopError>;
    fn confirm(&mut self, placed: Option<&str>) -> bool;
    fn past_orders(&mut self, limit: usize, detail_limit: usize) -> Vec<(Product, i64)>;
}

pub trait ShopFactory: Send + Sync {
    fn open(&self, login_file: &Path) -> Result<Box<dyn ShopSession>, ShopError>;
}

pub fn reachable(_http: &dyn HttpClient) -> bool {
    todo!("implemented by shop-orders worker")
}

pub struct ZeptoLogin {
    _http: Arc<dyn HttpClient>,
}

impl ZeptoLogin {
    pub fn new(http: Arc<dyn HttpClient>) -> Self {
        Self { _http: http }
    }
}

impl ShopLogin for ZeptoLogin {
    fn request_otp(&mut self, _phone: &str) -> Result<(), ShopError> {
        todo!("implemented by shop-orders worker")
    }

    fn enter_otp(&mut self, _code: &str) -> Result<Value, ShopError> {
        todo!("implemented by shop-orders worker")
    }
}

pub struct ZeptoLoginFactory {
    http: Arc<dyn HttpClient>,
}

impl ZeptoLoginFactory {
    pub fn new(http: Arc<dyn HttpClient>) -> Self {
        Self { http }
    }

    pub fn default_client() -> Self {
        Self::new(Arc::new(UreqHttpClient::new()))
    }
}

impl LoginFactory for ZeptoLoginFactory {
    fn create(&self) -> Box<dyn ShopLogin> {
        Box::new(ZeptoLogin::new(self.http.clone()))
    }
}

pub struct ZeptoFactory {
    _http: Arc<dyn HttpClient>,
}

impl ZeptoFactory {
    pub fn new(http: Arc<dyn HttpClient>) -> Self {
        Self { _http: http }
    }

    pub fn default_client() -> Self {
        Self::new(Arc::new(UreqHttpClient::new()))
    }
}

impl ShopFactory for ZeptoFactory {
    fn open(&self, _login_file: &Path) -> Result<Box<dyn ShopSession>, ShopError> {
        todo!("implemented by shop-orders worker")
    }
}
