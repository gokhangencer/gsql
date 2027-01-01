//! SQL Server session built on tiberius.

use std::{
    pin::{Pin, pin},
    time::{Duration, Instant},
};

use futures::{StreamExt, TryStreamExt};
use tiberius::{AuthMethod, Client, Config, EncryptionLevel, QueryItem, SqlBrowser, error::Error};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpStream, windows::named_pipe::ClientOptions},
    sync::{mpsc::UnboundedReceiver, watch},
    time::{sleep, timeout},
};
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use tracing::instrument::WithSubscriber;

use super::{
    Auth, ColumnMeta, Command, ConnectOptions, Event, EventSender, MessageKind, Outcome, RowChunk,
    batch, emit,
    mssql_log::{LogItem, ServerLog},
    engine::Engine,
    mssql_value::{is_numeric, write_value},
    save::{self, Steps},
    script::{Cancel, End},
    target::{self, Target},
};

trait Transport: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Transport for T {}
type SqlClient = Client<Compat<Box<dyn Transport>>>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a cancelled query may keep reading to stop on a clean row boundary.
const CANCEL_GRACE: Duration = Duration::from_millis(250);
/// How long the server gets to acknowledge a cancel before the connection is given up.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(10);
/// How often `PRINT` output is shown while a query produces no rows.
const LOG_INTERVAL: Duration = Duration::from_millis(200);

/// Matches what SSMS sets. ARITHABORT in particular decides which cached plan a query gets.
const SESSION_SETUP: &str = "SET QUOTED_IDENTIFIER, ANSI_NULL_DFLT_ON, ANSI_PADDING, ANSI_WARNINGS, \
    ANSI_NULLS, CONCAT_NULL_YIELDS_NULL, ARITHABORT ON; SET TEXTSIZE 2147483647; \
    SELECT DB_NAME(), CAST(@@SPID AS int), CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(64));";

pub(crate) async fn run_session(
    options: ConnectOptions,
    commands: UnboundedReceiver<Command>,
    cancelled: watch::Receiver<u64>,
    events: EventSender,
) {
    let log = ServerLog::default();
    session_loop(options, commands, cancelled, events, log.clone()).with_subscriber(log).await;
}

async fn session_loop(
    options: ConnectOptions,
    mut commands: UnboundedReceiver<Command>,
    mut cancelled: watch::Receiver<u64>,
    mut events: EventSender,
    log: ServerLog,
) {
    let mut client = match timeout(CONNECT_TIMEOUT, connect(&options)).await {
        Ok(Ok((client, connected))) => {
            emit(&mut events, connected).await;
            client
        }
        Ok(Err(message)) => return emit(&mut events, Event::ConnectFailed(message)).await,
        Err(_) => {
            let message = format!("Timed out connecting to {}.", options.server);
            return emit(&mut events, Event::ConnectFailed(message)).await;
        }
    };
    log.take();

    while let Some(command) = commands.recv().await {
        let (id, sql, first_line) = match command {
            Command::Run { id, sql, first_line } => (id, sql, first_line),
            Command::Save { id, changes } => {
                let mut cancel = Cancel::new(id, cancelled.clone());
                if !save::run(&mut BatchSteps { client: &mut client, log: &log }, &changes, &mut cancel, &mut events).await {
                    return;
                }
                continue;
            }
        };
        let started = Instant::now();
        let mut outcome = Outcome::Success;
        let mut lost = None;
        'script: for batch in batch::split(&sql) {
            for _ in 0..batch.repeat {
                let mut run = BatchRun {
                    events: &mut events,
                    log: &log,
                    errors: Vec::new(),
                    line_offset: first_line - 1 + batch.line,
                };
                let cancel = async {
                    if cancelled.wait_for(|c| *c >= id).await.is_err() {
                        std::future::pending::<()>().await;
                    }
                };
                match run.execute(&mut client, batch.sql, cancel).await {
                    BatchEnd::Ok => {}
                    // Like SSMS, a failed batch does not stop the following ones.
                    BatchEnd::Failed => outcome = Outcome::Failed,
                    BatchEnd::Cancelled => {
                        outcome = Outcome::Cancelled;
                        break 'script;
                    }
                    BatchEnd::Lost { cancelled, reason } => {
                        outcome = if cancelled { Outcome::Cancelled } else { Outcome::Failed };
                        lost = Some(reason);
                        break 'script;
                    }
                }
            }
        }
        emit(&mut events, Event::Finished { outcome, elapsed: started.elapsed() }).await;
        if let Some(reason) = lost {
            return emit(&mut events, Event::Disconnected(reason)).await;
        }
    }
}

struct BatchSteps<'a> {
    client: &'a mut SqlClient,
    log: &'a ServerLog,
}

impl Steps for BatchSteps<'_> {
    const ENGINE: Engine = Engine::SqlServer;

    async fn step(&mut self, sql: &str, cancel: &mut Cancel, mut events: EventSender) -> End {
        let mut run = BatchRun { events: &mut events, log: self.log, errors: Vec::new(), line_offset: 0 };
        match run.execute(self.client, sql, cancel.requested()).await {
            BatchEnd::Ok => End::Ok,
            BatchEnd::Failed => End::Failed,
            BatchEnd::Cancelled => End::Cancelled,
            BatchEnd::Lost { cancelled, reason } => End::Lost { cancelled, reason },
        }
    }
}

enum BatchEnd {
    Ok,
    Failed,
    Cancelled,
    Lost { cancelled: bool, reason: String },
}

struct BatchRun<'a> {
    events: &'a mut EventSender,
    log: &'a ServerLog,
    /// Held back until the batch ends, when the driver reveals line and severity of the first one.
    errors: Vec<(u32, String)>,
    line_offset: usize,
}

impl BatchRun<'_> {
    async fn execute(
        &mut self,
        client: &mut SqlClient,
        sql: &str,
        cancel: impl Future<Output = ()>,
    ) -> BatchEnd {
        let mut cancel = pin!(cancel);
        // The read future borrows the client, so it must be gone before a cancel can be sent.
        let result = self.read(client, sql, cancel.as_mut()).await;
        let end = match result {
            Ok(true) => BatchEnd::Ok,
            Ok(false) => match timeout(CANCEL_TIMEOUT, client.cancel_query()).await {
                Ok(Ok(())) => BatchEnd::Cancelled,
                Ok(Err(e)) => BatchEnd::Lost { cancelled: true, reason: e.to_string() },
                Err(_) => BatchEnd::Lost {
                    cancelled: true,
                    reason: "The server did not acknowledge the cancel request.".into(),
                },
            },
            Err(Error::Server(e)) => {
                self.drain_log().await;
                // Severity 20 and above terminates the connection on the server side.
                let fatal = e.class() >= 20;
                if self.errors.first().is_none_or(|(code, _)| *code != e.code()) {
                    self.errors.insert(0, (e.code(), e.message().to_string()));
                }
                let procedure = match e.procedure() {
                    "" => String::new(),
                    name => format!(", Procedure {name}"),
                };
                // Lines inside a procedure are relative to the procedure, not to the script.
                let line = e.line() as usize + if procedure.is_empty() { self.line_offset } else { 0 };
                self.errors[0].1 = format!(
                    "Msg {}, Level {}, State {}{procedure}, Line {line}\n{}",
                    e.code(), e.class(), e.state(), e.message()
                );
                if fatal {
                    BatchEnd::Lost { cancelled: false, reason: e.message().to_string() }
                } else {
                    BatchEnd::Failed
                }
            }
            Err(e) => {
                self.errors.push((0, e.to_string()));
                BatchEnd::Lost { cancelled: false, reason: e.to_string() }
            }
        };
        self.drain_log().await;
        for (ix, (code, text)) in std::mem::take(&mut self.errors).into_iter().enumerate() {
            let text = if ix == 0 || code == 0 { text } else { format!("Msg {code}\n{text}") };
            emit(self.events, Event::Message { kind: MessageKind::Error, text }).await;
        }
        end
    }

    /// Streams the batch to the UI. Returns false when it was cancelled and must be aborted.
    async fn read(
        &mut self,
        client: &mut SqlClient,
        sql: &str,
        mut cancel: Pin<&mut impl Future<Output = ()>>,
    ) -> Result<bool, Error> {
        let mut query = pin!(client.simple_query(sql));
        let mut stream = loop {
            tokio::select! {
                biased;
                _ = cancel.as_mut() => {
                    let _ = timeout(CANCEL_GRACE, query.as_mut()).await;
                    return Ok(false);
                }
                stream = query.as_mut() => break stream?,
                _ = sleep(LOG_INTERVAL) => self.drain_log().await,
            }
        };

        let mut chunk = RowChunk::new(0);
        let mut columns = 0;
        loop {
            let item = tokio::select! {
                biased;
                _ = cancel.as_mut() => {
                    // Stopping in the middle of a row would desynchronise the protocol, so finish
                    // the current one. If nothing arrives the server is busy and we are between rows.
                    let _ = timeout(CANCEL_GRACE, stream.next()).await;
                    self.flush(&mut chunk, columns).await;
                    return Ok(false);
                }
                item = stream.next() => item,
                _ = sleep(LOG_INTERVAL) => {
                    self.drain_log().await;
                    continue;
                }
            };
            match item {
                Some(Ok(QueryItem::Metadata(meta))) => {
                    self.flush(&mut chunk, columns).await;
                    self.drain_log().await;
                    columns = meta.columns().len();
                    chunk = RowChunk::new(columns);
                    let meta = meta.columns().iter().map(|c| ColumnMeta {
                        name: c.name().to_string(),
                        numeric: is_numeric(c.column_type()),
                    });
                    emit(self.events, Event::ResultStarted(meta.collect())).await;
                }
                Some(Ok(QueryItem::Row(row))) => {
                    for (column, value) in row.cells() {
                        chunk.push(|out| write_value(out, value, column.column_type()));
                    }
                    if chunk.is_full() {
                        self.flush(&mut chunk, columns).await;
                    }
                }
                Some(Err(e)) => {
                    self.flush(&mut chunk, columns).await;
                    return Err(e);
                }
                None => {
                    self.flush(&mut chunk, columns).await;
                    return Ok(true);
                }
            }
        }
    }

    async fn flush(&mut self, chunk: &mut RowChunk, columns: usize) {
        if !chunk.is_empty() {
            let full = std::mem::replace(chunk, RowChunk::new(columns));
            emit(self.events, Event::Rows(full)).await;
        }
    }

    async fn drain_log(&mut self) {
        for item in self.log.take() {
            let event = match item {
                LogItem::Error { code, text } => {
                    self.errors.push((code, text));
                    continue;
                }
                LogItem::Info(text) => Event::Message { kind: MessageKind::Info, text },
                LogItem::RowsAffected(n) => Event::RowsAffected(n),
                LogItem::Database(name) => Event::Database(name),
                LogItem::Transaction(open) => Event::Transaction(open),
            };
            emit(self.events, event).await;
        }
    }
}

async fn connect(options: &ConnectOptions) -> Result<(SqlClient, Event), String> {
    let machine = std::env::var("COMPUTERNAME").unwrap_or_default();
    let mut target = target::parse(&options.server, &machine)?;
    // Azure SQL may redirect the login to another node, once.
    for _ in 0..2 {
        match login(options, &target).await {
            Ok(mut client) => {
                let connected = setup(&mut client).await.map_err(describe)?;
                return Ok((client, connected));
            }
            Err(LoginError::Redirect { host, port }) => target = Target::Tcp { host, port },
            Err(LoginError::Failed(message)) => return Err(message),
        }
    }
    Err("The server redirected the connection too many times.".into())
}

async fn setup(client: &mut SqlClient) -> Result<Event, Error> {
    let mut rows = client.simple_query(SESSION_SETUP).await?.into_row_stream();
    let mut connected = Event::Connected { database: String::new(), spid: 0, version: String::new() };
    while let Some(row) = rows.try_next().await? {
        connected = Event::Connected {
            database: row.try_get::<&str, _>(0)?.unwrap_or_default().to_string(),
            spid: row.try_get(1)?.unwrap_or_default(),
            version: row.try_get::<&str, _>(2)?.unwrap_or_default().to_string(),
        };
    }
    Ok(connected)
}

enum LoginError {
    Redirect { host: String, port: u16 },
    Failed(String),
}

async fn login(options: &ConnectOptions, target: &Target) -> Result<SqlClient, LoginError> {
    let failed = |e: std::io::Error| LoginError::Failed(format!("Cannot reach {}: {e}", options.server));
    let mut config = Config::new();
    config.application_name("SqlNook");
    if !options.database.is_empty() {
        config.database(&options.database);
    }
    config.authentication(match &options.auth {
        Auth::Windows => AuthMethod::Integrated,
        Auth::Sql { user, password } => AuthMethod::sql_server(user, password),
    });
    config.encryption(match target {
        // LocalDB has no encryption support, and its pipe is only reachable from this machine.
        Target::LocalDb { .. } => EncryptionLevel::NotSupported,
        _ if options.encrypt => EncryptionLevel::Required,
        _ => EncryptionLevel::Off,
    });

    // Traffic to a local pipe never leaves the machine, so its self-signed certificate is fine.
    let local = matches!(target, Target::Local { .. } | Target::LocalDb { .. });
    if options.trust_cert || local {
        config.trust_cert();
    }

    let stream: Box<dyn Transport> = match target {
        Target::Local { instance } => {
            match open_pipe(&format!(r"\\.\pipe\SQLLocal\{instance}")).await {
                Ok(pipe) => Box::new(pipe),
                // The default instance may live in a container that is reachable over TCP only.
                Err(_) if instance == "MSSQLSERVER" => {
                    config.host("localhost");
                    Box::new(open_tcp("localhost", 1433).await.map_err(failed)?)
                }
                Err(e) => return Err(failed(e)),
            }
        }
        Target::LocalDb { instance } => {
            let instance = instance.clone();
            let pipe = tokio::task::spawn_blocking(move || start_localdb(&instance))
                .await
                .map_err(|e| LoginError::Failed(e.to_string()))?
                .map_err(LoginError::Failed)?;
            Box::new(open_pipe(&pipe).await.map_err(failed)?)
        }
        Target::Pipe(path) => Box::new(open_pipe(path).await.map_err(failed)?),
        Target::Tcp { host, port } => {
            config.host(host);
            config.port(*port);
            Box::new(open_tcp(host, *port).await.map_err(failed)?)
        }
        Target::Browser { host, instance } => {
            config.host(host);
            config.instance_name(instance);
            let tcp = TcpStream::connect_named(&config).await.map_err(|e| LoginError::Failed(describe(e)))?;
            let _ = tcp.set_nodelay(true);
            Box::new(tcp)
        }
    };
    Client::connect(config, stream.compat_write()).await.map_err(|e| match e {
        Error::Routing { host, port } => LoginError::Redirect { host, port },
        e => LoginError::Failed(describe(e)),
    })
}

fn describe(error: Error) -> String {
    match error {
        Error::Server(e) => format!("Msg {}, Level {}, State {}\n{}", e.code(), e.class(), e.state(), e.message()),
        Error::Tls(e) => format!(
            "Secure connection failed: {e}\nIf you trust this server, enable \"Trust server certificate\"."
        ),
        e => e.to_string(),
    }
}

async fn open_tcp(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect((host, port)).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

async fn open_pipe(path: &str) -> std::io::Result<impl Transport + 'static> {
    const ERROR_PIPE_BUSY: i32 = 231;
    loop {
        match ClientOptions::new().open(path) {
            // All instances of the pipe are taken; the caller's connect timeout bounds the wait.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => sleep(Duration::from_millis(50)).await,
            result => return result,
        }
    }
}

/// Starts the LocalDB instance if needed and returns its pipe, whose name changes on every start.
fn start_localdb(instance: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let program = super::prerequisite::localdb_program()
        .ok_or("SQL Server LocalDB is not installed on this computer.")?;
    let run = |action: &str| {
        std::process::Command::new(&program)
            .args([action, instance])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .map_err(|e| format!("Cannot run sqllocaldb: {e}"))
    };
    let started = run("start")?;
    // Labels are localised, so look for the pipe itself.
    run("info")?
        .split_whitespace()
        .find_map(|word| word.strip_prefix("np:").map(str::to_string))
        .ok_or_else(|| format!("LocalDB instance {instance} could not be started.\n{}", started.trim()))
}
