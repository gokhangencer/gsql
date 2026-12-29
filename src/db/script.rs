//! Runs scripts for engines that take one statement at a time.

use std::time::{Duration, Instant};

use tokio::{
    sync::{mpsc::UnboundedReceiver, watch},
    time::timeout,
};

use super::{
    ColumnMeta, Command, ConnectOptions, Event, EventSender, MessageKind, Outcome, RowChunk, emit, engine::Engine,
    save::{self, Steps},
    statement,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the server gets to stop a cancelled statement before the connection is given up.
pub(crate) const CANCEL_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) enum End {
    Ok,
    Failed,
    Cancelled,
    Lost { cancelled: bool, reason: String },
}

pub(crate) trait Driver: Send + Sized {
    const ENGINE: Engine;

    /// Returns the connection and its `Event::Connected`.
    fn connect(options: &ConnectOptions) -> impl Future<Output = Result<(Self, Event), String>> + Send;

    /// Runs one statement and reads everything it returns. `line` is its 1-based editor line.
    fn execute(
        &mut self,
        sql: &str,
        line: usize,
        cancel: &mut Cancel,
        out: &mut Output,
    ) -> impl Future<Output = End> + Send;
}

/// The user's request to stop one run.
pub(crate) struct Cancel {
    run: u64,
    latest: watch::Receiver<u64>,
}

impl Cancel {
    pub fn new(run: u64, latest: watch::Receiver<u64>) -> Self {
        Self { run, latest }
    }

    /// For statements that must not be interrupted.
    pub fn never(&self) -> Self {
        Self { run: u64::MAX, latest: self.latest.clone() }
    }

    pub async fn requested(&mut self) {
        if self.latest.wait_for(|c| *c >= self.run).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    pub fn is_requested(&self) -> bool {
        *self.latest.borrow() >= self.run
    }
}

/// Collects rows into chunks on their way to the UI.
pub(crate) struct Output {
    events: EventSender,
    pub chunk: RowChunk,
    columns: usize,
}

impl Output {
    fn new(events: EventSender) -> Self {
        Self { events, chunk: RowChunk::new(0), columns: 0 }
    }

    pub async fn start_set(&mut self, columns: Vec<ColumnMeta>) {
        self.flush().await;
        self.columns = columns.len();
        self.chunk = RowChunk::new(self.columns);
        emit(&mut self.events, Event::ResultStarted(columns)).await;
    }

    /// Call after each row.
    pub async fn row_done(&mut self) {
        if self.chunk.is_full() {
            self.flush().await;
        }
    }

    pub async fn flush(&mut self) {
        if !self.chunk.is_empty() {
            let full = std::mem::replace(&mut self.chunk, RowChunk::new(self.columns));
            emit(&mut self.events, Event::Rows(full)).await;
        }
    }

    pub async fn message(&mut self, kind: MessageKind, text: String) {
        emit(&mut self.events, Event::Message { kind, text }).await;
    }

    pub async fn rows_affected(&mut self, rows: u64) {
        self.send(Event::RowsAffected(rows)).await;
    }

    pub async fn send(&mut self, event: Event) {
        emit(&mut self.events, event).await;
    }
}

struct ScriptSteps<'a, D>(&'a mut D);

impl<D: Driver> Steps for ScriptSteps<'_, D> {
    const ENGINE: Engine = D::ENGINE;

    async fn step(&mut self, sql: &str, cancel: &mut Cancel, events: EventSender) -> End {
        let mut out = Output::new(events);
        let end = self.0.execute(sql, 1, cancel, &mut out).await;
        out.flush().await;
        end
    }
}

pub(crate) async fn run_session<D: Driver>(
    options: ConnectOptions,
    mut commands: UnboundedReceiver<Command>,
    cancelled: watch::Receiver<u64>,
    events: EventSender,
) {
    let mut out = Output::new(events);
    let mut driver = match timeout(CONNECT_TIMEOUT, D::connect(&options)).await {
        Ok(Ok((driver, connected))) => {
            out.send(connected).await;
            driver
        }
        Ok(Err(message)) => return out.send(Event::ConnectFailed(message)).await,
        Err(_) => {
            let message = format!("Timed out connecting to {}.", options.server);
            return out.send(Event::ConnectFailed(message)).await;
        }
    };

    while let Some(command) = commands.recv().await {
        let (id, sql, first_line) = match command {
            Command::Run { id, sql, first_line } => (id, sql, first_line),
            Command::Save { id, changes } => {
                let mut cancel = Cancel::new(id, cancelled.clone());
                if !save::run(&mut ScriptSteps(&mut driver), &changes, &mut cancel, &mut out.events).await {
                    return;
                }
                continue;
            }
        };
        let started = Instant::now();
        let mut cancel = Cancel::new(id, cancelled.clone());
        let mut outcome = Outcome::Success;
        let mut lost = None;
        for statement in statement::split(D::ENGINE, &sql) {
            if cancel.is_requested() {
                outcome = Outcome::Cancelled;
                break;
            }
            match driver.execute(statement.sql, first_line + statement.line, &mut cancel, &mut out).await {
                End::Ok => continue,
                // The rest often depends on the failed statement, such as a DELETE after a failed BEGIN.
                End::Failed => outcome = Outcome::Failed,
                End::Cancelled => outcome = Outcome::Cancelled,
                End::Lost { cancelled, reason } => {
                    outcome = if cancelled { Outcome::Cancelled } else { Outcome::Failed };
                    lost = Some(reason);
                }
            }
            break;
        }
        out.flush().await;
        out.send(Event::Finished { outcome, elapsed: started.elapsed() }).await;
        if let Some(reason) = lost {
            return out.send(Event::Disconnected(reason)).await;
        }
    }
}
