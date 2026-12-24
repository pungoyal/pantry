//! JSON lines on stdout, collected by Loki.
//! Never log message text, voice transcripts, tokens, phone/OTP, or street addresses.

use std::cell::RefCell;
use std::fmt;
use std::io::{self, Write};
use std::sync::OnceLock;

use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

/// Thread-local structured context mirrored from `structlog.contextvars`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogContext {
    fields: Map<String, Value>,
}

thread_local! {
    static CTX: RefCell<LogContext> = RefCell::new(LogContext::default());
}

pub fn clear_context() {
    CTX.with(|c| c.borrow_mut().fields.clear());
}

pub fn bind_context(key: impl Into<String>, value: impl Into<Value>) {
    let key = key.into();
    let value = value.into();
    CTX.with(|c| {
        c.borrow_mut().fields.insert(key, value);
    });
}

pub fn get_context() -> LogContext {
    CTX.with(|c| c.borrow().clone())
}

pub fn set_context(ctx: LogContext) {
    CTX.with(|c| {
        *c.borrow_mut() = ctx;
    });
}

/// Temporarily binds structured JSON fields on the current thread, restoring the prior state on return.
pub fn with_fields<R>(fields: &[(&str, Value)], f: impl FnOnce() -> R) -> R {
    let prev: Vec<(String, Option<Value>)> = CTX.with(|c| {
        let mut ctx = c.borrow_mut();
        fields
            .iter()
            .map(|(k, v)| {
                let key = (*k).to_string();
                let old = ctx.fields.insert(key.clone(), v.clone());
                (key, old)
            })
            .collect()
    });
    struct Guard(Vec<(String, Option<Value>)>);
    impl Drop for Guard {
        fn drop(&mut self) {
            CTX.with(|c| {
                let mut ctx = c.borrow_mut();
                for (key, old) in self.0.drain(..).rev() {
                    match old {
                        Some(v) => {
                            ctx.fields.insert(key, v);
                        }
                        None => {
                            ctx.fields.remove(&key);
                        }
                    }
                }
            });
        }
    }
    let _guard = Guard(prev);
    f()
}

/// Temporarily binds `(key, value)` on the current thread, restoring the prior state on return.
pub fn with_bound<R>(key: impl Into<String>, value: impl Into<Value>, f: impl FnOnce() -> R) -> R {
    let key = key.into();
    with_fields(&[(key.as_str(), value.into())], f)
}

struct JsonVisitor {
    msg: Option<String>,
    fields: Map<String, Value>,
}

impl JsonVisitor {
    fn new() -> Self {
        Self {
            msg: None,
            fields: Map::new(),
        }
    }
}

impl Visit for JsonVisitor {
    fn record_f64(&mut self, field: &Field, value: f64) {
        if let Some(num) = serde_json::Number::from_f64(value) {
            self.fields
                .insert(field.name().to_string(), Value::Number(num));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .insert(field.name().to_string(), Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .insert(field.name().to_string(), Value::Number(value.into()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .insert(field.name().to_string(), Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.msg = Some(value.to_string());
        } else {
            self.fields
                .insert(field.name().to_string(), Value::String(value.to_string()));
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.fields
            .insert(field.name().to_string(), Value::String(value.to_string()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let rendered = format!("{value:?}");
        if field.name() == "message" {
            self.msg = Some(rendered);
        } else {
            self.fields
                .insert(field.name().to_string(), Value::String(rendered));
        }
    }
}

fn format_event_json(event: &Event<'_>, ctx_snapshot: &LogContext) -> Value {
    let meta = event.metadata();
    let mut visitor = JsonVisitor::new();
    event.record(&mut visitor);

    let level = match *meta.level() {
        Level::ERROR => "error",
        Level::WARN => "warning",
        Level::INFO => "info",
        Level::DEBUG => "debug",
        Level::TRACE => "debug",
    };

    let mut obj = Map::new();
    obj.insert(
        "ts".to_string(),
        Value::String(Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)),
    );
    obj.insert("level".to_string(), Value::String(level.to_string()));
    obj.insert(
        "logger".to_string(),
        Value::String(meta.target().to_string()),
    );
    obj.insert(
        "msg".to_string(),
        Value::String(visitor.msg.unwrap_or_default()),
    );

    for (k, v) in &ctx_snapshot.fields {
        obj.insert(k.clone(), v.clone());
    }
    for (k, v) in visitor.fields {
        obj.insert(k, v);
    }

    Value::Object(obj)
}

struct JsonStdoutLayer;

impl<S: Subscriber> Layer<S> for JsonStdoutLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let snapshot = get_context();
        let line = format_event_json(event, &snapshot);
        if let Ok(mut serialized) = serde_json::to_string(&line) {
            serialized.push('\n');
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(serialized.as_bytes());
        }
    }
}

static INIT: OnceLock<()> = OnceLock::new();

/// Installs the global structured JSON logger on stdout.
/// `DEBUG` applies to `pantry` targets only; third-party crates stay at `warn`/`info`.
pub fn setup(level: &str) {
    INIT.get_or_init(|| {
        let upper = level.trim().to_ascii_uppercase();
        let pantry_level = match upper.as_str() {
            "DEBUG" | "TRACE" => "debug",
            "WARN" | "WARNING" => "warn",
            "ERROR" => "error",
            _ => "info",
        };
        let root_level = match upper.as_str() {
            "WARN" | "WARNING" => "warn",
            "ERROR" => "error",
            _ => "info",
        };
        let directive = format!("{root_level},pantry={pantry_level},ureq=warn,rustls=warn");
        let filter = EnvFilter::new(directive);
        let subscriber = tracing_subscriber::registry()
            .with(filter)
            .with(JsonStdoutLayer);
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    struct CaptureLayer(Arc<Mutex<Vec<Value>>>);

    impl<S: Subscriber> Layer<S> for CaptureLayer {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let line = format_event_json(event, &get_context());
            self.0.lock().unwrap().push(line);
        }
    }

    #[test]
    fn emits_expected_loki_fields_and_context() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(CaptureLayer(captured.clone()));

        clear_context();
        bind_context("update_id", 42);
        tracing::subscriber::with_default(subscriber, || {
            with_bound("household_id", "h1", || {
                tracing::info!(total = 150.0, cod = false, "order finished");
            });
            tracing::warn!(error = "timeout", "health check failed");
        });
        clear_context();

        let lines = captured.lock().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["level"], "info");
        assert_eq!(lines[0]["msg"], "order finished");
        assert_eq!(lines[0]["update_id"], 42);
        assert_eq!(lines[0]["household_id"], "h1");
        assert_eq!(lines[0]["total"], 150.0);
        assert_eq!(lines[0]["cod"], false);
        assert!(lines[0]["ts"].as_str().unwrap().ends_with('Z'));
        assert!(lines[0]["logger"].as_str().unwrap().contains("pantry"));

        assert_eq!(lines[1]["level"], "warning");
        assert_eq!(lines[1]["msg"], "health check failed");
        assert_eq!(lines[1]["update_id"], 42);
        assert!(lines[1].get("household_id").is_none());
    }

    #[test]
    fn with_fields_emits_native_json_containers_and_restores_prior_context() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(CaptureLayer(captured.clone()));

        clear_context();
        bind_context("problems", serde_json::json!(["outer"]));
        tracing::subscriber::with_default(subscriber, || {
            with_fields(
                &[
                    ("unavailable", serde_json::json!({"milk": "out of stock"})),
                    ("problems", serde_json::json!([])),
                    ("settings", serde_json::json!(["limit"])),
                ],
                || {
                    tracing::info!(items = 1, "order finished");
                },
            );
            tracing::info!("after");
        });
        clear_context();

        let lines = captured.lock().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0]["unavailable"],
            serde_json::json!({"milk": "out of stock"})
        );
        assert_eq!(lines[0]["problems"], serde_json::json!([]));
        assert_eq!(lines[0]["settings"], serde_json::json!(["limit"]));
        assert!(lines[0]["unavailable"].is_object());
        assert!(lines[0]["problems"].is_array());
        assert!(lines[0]["settings"].is_array());

        assert_eq!(lines[1]["problems"], serde_json::json!(["outer"]));
        assert!(lines[1].get("unavailable").is_none());
        assert!(lines[1].get("settings").is_none());
    }
}
