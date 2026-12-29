//! Recovers server messages that tiberius decodes but does not expose.
//!
//! `PRINT` output, extra errors, row counts and environment changes only surface as `tracing`
//! events. A subscriber scoped to the session's future turns them back into data. This relies on
//! event formats of the tiberius copy in `vendor/`; `tests/mssql.rs` covers it.

use std::{
    fmt::{self, Write},
    sync::{Arc, Mutex},
};

use tracing::{Level, Metadata, Subscriber, field::Field, span};

#[derive(Debug, PartialEq, Eq)]
pub enum LogItem {
    Info(String),
    Error { code: u32, text: String },
    RowsAffected(u64),
    Database(String),
    Transaction(bool),
}

#[derive(Clone, Default)]
pub struct ServerLog(Arc<Mutex<Vec<LogItem>>>);

impl ServerLog {
    pub fn take(&self) -> Vec<LogItem> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

const TOKEN_MODULE: &str = "tiberius::tds::stream::token";
/// Source line of the ENVCHANGE event. INFO events share its level and shape, and their text is
/// user controlled (`PRINT`), so the call site is the only reliable way to tell them apart.
const ENV_CHANGE_LINE: u32 = 408;

impl Subscriber for ServerLog {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_event() && metadata.target() == TOKEN_MODULE
    }

    fn event(&self, event: &tracing::Event<'_>) {
        let metadata = event.metadata();
        let mut fields = Fields { trace: *metadata.level() == Level::TRACE, ..Default::default() };
        event.record(&mut fields);
        let text = fields.message;
        let item = match *metadata.level() {
            Level::TRACE => parse_row_count(&text).map(LogItem::RowsAffected),
            Level::ERROR => Some(LogItem::Error { code: fields.code, text }),
            Level::DEBUG if metadata.line() == Some(ENV_CHANGE_LINE) => parse_env_change(&text),
            // Sent along with every ENVCHANGE for `USE`; SSMS hides it as well.
            Level::DEBUG if text.starts_with("Changed database context to ") => None,
            Level::DEBUG => Some(LogItem::Info(text)),
            _ => None,
        };
        if let Some(item) = item {
            self.0.lock().unwrap().push(item);
        }
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

#[derive(Default)]
struct Fields {
    trace: bool,
    message: String,
    code: u32,
}

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() != "message" {
            return;
        }
        if self.trace {
            // Every row is traced too. Abort formatting at once unless this is a DONE token.
            let _ = write!(DoneOnly(&mut self.message), "{value:?}");
        } else {
            let _ = write!(self.message, "{value:?}");
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "code" {
            self.code = value as u32;
        }
    }
}

struct DoneOnly<'a>(&'a mut String);

impl Write for DoneOnly<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        const PREFIX: &str = "Done with";
        self.0.push_str(s);
        let checked = self.0.len().min(PREFIX.len());
        if self.0.as_bytes()[..checked] == PREFIX.as_bytes()[..checked] { Ok(()) } else { Err(fmt::Error) }
    }
}

/// Parses `Done with status BitFlags<..>(.., Count) (3 rows left)`.
fn parse_row_count(text: &str) -> Option<u64> {
    if !text.starts_with("Done with status") || !text.contains("Count") {
        return None;
    }
    match text.strip_suffix(" rows left)").or_else(|| text.strip_suffix(" row left)")) {
        Some(head) => head.rsplit('(').next()?.parse().ok(),
        None => Some(0),
    }
}

fn parse_env_change(text: &str) -> Option<LogItem> {
    if let Some(rest) = text.strip_prefix("Database change from '") {
        let name = rest.split_once("' to '")?.1.strip_suffix('\'')?;
        return Some(LogItem::Database(name.to_string()));
    }
    match text {
        "Begin transaction" => Some(LogItem::Transaction(true)),
        "Commit transaction" | "Rollback transaction" | "Defect transaction" => {
            Some(LogItem::Transaction(false))
        }
        _ => None,
    }
}
