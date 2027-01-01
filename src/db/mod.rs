//! Engine-neutral session protocol. Each query tab owns one session, like a query window in SSMS.
pub mod batch;
pub mod catalog;
pub mod compare;
pub mod ddl;
pub mod design;
pub mod engine;
pub mod isolation;
pub mod mssql;
mod mssql_catalog;
mod mssql_ddl;
mod mssql_log;
mod mssql_value;
mod mysql;
mod mysql_catalog;
mod oracle;
mod oracle_catalog;
mod pg_catalog;
mod pg_ddl;
mod postgres;
pub mod prerequisite;
pub mod result;
mod save;
mod script;
pub mod structure;
pub mod statement;
pub mod sync;
pub mod target;

use std::sync::OnceLock;

use futures::{SinkExt, StreamExt, channel::mpsc};
use tokio::{
    runtime::Runtime,
    sync::{mpsc::UnboundedSender, watch},
};

pub use engine::Engine;
pub use result::{ColumnMeta, ResultSet, RowChunk};
pub use save::Change;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Auth {
    Windows,
    Sql { user: String, password: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectOptions {
    pub engine: Engine,
    pub server: String,
    /// Empty means the login's default database, or `postgres` in PostgreSQL. In Oracle this is the schema.
    pub database: String,
    pub auth: Auth,
    pub encrypt: bool,
    pub trust_cert: bool,
}

impl ConnectOptions {
    /// The login name; empty for Windows Authentication.
    pub fn user(&self) -> &str {
        match &self.auth {
            Auth::Windows => "",
            Auth::Sql { user, .. } => user,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    Info,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failed,
    Cancelled,
}

#[derive(Debug)]
pub enum Event {
    Connected { database: String, spid: i32, version: String },
    ConnectFailed(String),
    ResultStarted(Vec<ColumnMeta>),
    Rows(RowChunk),
    Message { kind: MessageKind, text: String },
    /// Rows read or changed by a statement.
    RowsAffected(u64),
    /// The session switched to another database, for example through `USE`.
    Database(String),
    /// Whether the session has an open transaction. Sent when it changes.
    Transaction(bool),
    /// The connection is gone. Temp tables and open transactions are lost with it.
    Disconnected(String),
    Finished { outcome: Outcome, elapsed: std::time::Duration },
    /// The answer to `Session::save`: each changed row as it is now stored, or why nothing was saved.
    Saved(Result<Vec<Option<ResultSet>>, String>),
}

pub fn rows_affected(rows: u64) -> String {
    format!("({rows} row{} affected)", if rows == 1 { "" } else { "s" })
}

pub(crate) enum Command {
    Run { id: u64, sql: String, first_line: usize },
    Save { id: u64, changes: Vec<Change> },
}

/// Handle to a session running on the background runtime. Dropping it closes the connection.
pub struct Session {
    commands: UnboundedSender<Command>,
    /// Highest run id the user asked to cancel. Ids keep a late cancel from hitting the next run.
    cancelled: watch::Sender<u64>,
    last_run: u64,
    task: tokio::task::JoinHandle<()>,
}

/// The bound gives backpressure: a slow consumer slows the server down instead of filling memory.
const EVENT_QUEUE: usize = 16;

impl Session {
    pub fn open(options: ConnectOptions) -> (Self, mpsc::Receiver<Event>) {
        let (events, receiver) = mpsc::channel(EVENT_QUEUE);
        let (commands, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancelled, cancel_rx) = watch::channel(0);
        let task = match options.engine {
            Engine::SqlServer => runtime().spawn(mssql::run_session(options, command_rx, cancel_rx, events)),
            Engine::Postgres => {
                runtime().spawn(script::run_session::<postgres::Postgres>(options, command_rx, cancel_rx, events))
            }
            Engine::MySql => {
                runtime().spawn(script::run_session::<mysql::MySql>(options, command_rx, cancel_rx, events))
            }
            Engine::Oracle => {
                runtime().spawn(script::run_session::<oracle::Oracle>(options, command_rx, cancel_rx, events))
            }
        };
        (Self { commands, cancelled, last_run: 0, task }, receiver)
    }

    /// `first_line` is the 1-based editor line where `sql` starts, used for error line numbers.
    pub fn run(&mut self, sql: String, first_line: usize) -> bool {
        self.last_run += 1;
        self.commands.send(Command::Run { id: self.last_run, sql, first_line }).is_ok()
    }

    /// Stores all changes or none, in a transaction of its own. There must be no open transaction.
    pub fn save(&mut self, changes: Vec<Change>) -> bool {
        self.last_run += 1;
        self.commands.send(Command::Save { id: self.last_run, changes }).is_ok()
    }

    pub fn cancel(&self) {
        self.cancelled.send_replace(self.last_run);
    }
}

/// A session that has just connected.
pub struct Opened {
    pub session: Session,
    pub events: mpsc::Receiver<Event>,
    /// Its `Event::Connected`, which is no longer among `events`.
    pub connected: Event,
}

/// Waits until the connection works. Dropping the future gives up the attempt.
pub async fn open(options: ConnectOptions) -> Result<Opened, String> {
    let (session, mut events) = Session::open(options);
    match events.next().await {
        Some(connected @ Event::Connected { .. }) => Ok(Opened { session, events, connected }),
        Some(Event::ConnectFailed(message)) => Err(message),
        _ => Err("The connection was closed.".into()),
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) type EventSender = mpsc::Sender<Event>;

/// Errors mean the consumer is gone, in which case the session is about to be aborted anyway.
pub(crate) async fn emit(events: &mut EventSender, event: Event) {
    let _ = events.send(event).await;
}

/// Appends bytes the way SQL Server and MySQL write them, as in `0x00FF`.
fn push_hex(out: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.reserve(2 + bytes.len() * 2);
    out.push_str("0x");
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    }
}

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("sqlnook-db")
            .enable_all()
            .build()
            .expect("failed to start the database runtime")
    })
}
