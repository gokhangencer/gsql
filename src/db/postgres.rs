//! PostgreSQL session on top of the wire protocol.
//!
//! Speaks the simple query protocol itself, because the common client library hides what the UI
//! needs: transaction state, column types and the origin of each column. Values arrive as the
//! server's own text, so they look the same as in psql.

use std::io;

use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres_protocol::{
    authentication::{md5_hash, sasl},
    message::{
        backend::{ErrorFields, Message},
        frontend,
    },
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    time::{Instant, sleep_until, timeout},
};

use super::{
    Auth, ColumnMeta, ConnectOptions, Event, MessageKind,
    engine::{Address, Engine},
    script::{CANCEL_TIMEOUT, Cancel, Driver, End, Output},
};

trait Transport: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Transport for T {}

const READ_SIZE: usize = 64 << 10;
const DEFAULT_DATABASE: &str = "postgres";

#[derive(Clone)]
struct Security {
    encrypt: bool,
    trust_cert: bool,
}

pub(crate) struct Postgres {
    stream: Box<dyn Transport>,
    buffer: BytesMut,
    address: Address,
    security: Security,
    /// Identifies this session in a cancel request.
    key: (i32, i32),
    transaction: bool,
}

impl Driver for Postgres {
    const ENGINE: Engine = Engine::Postgres;

    async fn connect(options: &ConnectOptions) -> Result<(Self, Event), String> {
        let address = Address::parse(Engine::Postgres, &options.server)?;
        let security = Security { encrypt: options.encrypt, trust_cert: options.trust_cert };
        let (stream, encrypted) = open(&address, &security).await?;
        let mut this =
            Self { stream, buffer: BytesMut::new(), address, security, key: (0, 0), transaction: false };
        let connected = this.log_in(options, encrypted).await?;
        Ok((this, connected))
    }

    async fn execute(&mut self, sql: &str, line: usize, cancel: &mut Cancel, out: &mut Output) -> End {
        let mut request = BytesMut::new();
        if let Err(e) = frontend::query(sql, &mut request) {
            // A NUL character, which cannot be sent.
            out.message(MessageKind::Error, format!("{e}, Line {line}")).await;
            return End::Failed;
        }
        if let Err(e) = self.send(&request).await {
            return lost(out, false, e.to_string()).await;
        }

        let mut failed = false;
        let mut stop_by: Option<Instant> = None;
        // Said by the server just before it closes the connection.
        let mut fatal = None;
        let mut booleans: Vec<bool> = Vec::new();
        loop {
            // Rows already received are handled without the cost of waiting for a cancel.
            let message = match Message::parse(&mut self.buffer) {
                Ok(Some(message)) => message,
                Ok(None) => {
                    let read = tokio::select! {
                        biased;
                        _ = cancel.requested(), if stop_by.is_none() => {
                            stop_by = Some(Instant::now() + CANCEL_TIMEOUT);
                            // If it cannot be delivered, the deadline ends the wait.
                            let request = request_cancel(self.address.clone(), self.security.clone(), self.key);
                            let _ = timeout(CANCEL_TIMEOUT, request).await;
                            continue;
                        }
                        _ = sleep_until(stop_by.unwrap_or_else(Instant::now)), if stop_by.is_some() => {
                            let reason = "The server did not react to the cancel request.".to_string();
                            return End::Lost { cancelled: true, reason };
                        }
                        read = self.read() => read,
                    };
                    if let Err(e) = read {
                        let shown = fatal.is_some();
                        let reason = fatal.unwrap_or_else(|| e.to_string());
                        if shown {
                            return End::Lost { cancelled: stop_by.is_some(), reason };
                        }
                        return lost(out, stop_by.is_some(), reason).await;
                    }
                    continue;
                }
                Err(e) => return lost(out, stop_by.is_some(), e.to_string()).await,
            };
            match message {
                Message::DataRow(_) | Message::CopyData(_) if stop_by.is_some() => {}
                Message::DataRow(row) => {
                    let data = row.buffer();
                    let mut ranges = row.ranges();
                    let mut column = 0;
                    loop {
                        let range = match ranges.next() {
                            Ok(Some(range)) => range,
                            Ok(None) => break,
                            Err(e) => return lost(out, false, e.to_string()).await,
                        };
                        let boolean = booleans.get(column) == Some(&true);
                        column += 1;
                        out.chunk.push(|text| {
                            let Some(range) = range else { return false };
                            match &data[range] {
                                b"t" if boolean => text.push_str("true"),
                                b"f" if boolean => text.push_str("false"),
                                bytes => push_text(text, bytes),
                            }
                            true
                        });
                    }
                    out.row_done().await;
                }
                Message::RowDescription(row) => {
                    let mut columns = Vec::new();
                    booleans.clear();
                    let mut fields = row.fields();
                    while let Ok(Some(field)) = fields.next() {
                        booleans.push(field.type_oid() == 16);
                        columns.push(ColumnMeta {
                            name: field.name().to_string(),
                            numeric: is_numeric(field.type_oid()),
                        });
                    }
                    out.start_set(columns).await;
                }
                Message::CommandComplete(done) => {
                    out.flush().await;
                    let tag = done.tag().unwrap_or_default();
                    match tag.rsplit_once(' ').and_then(|(_, rows)| rows.parse().ok()) {
                        Some(rows) => out.rows_affected(rows).await,
                        None => out.message(MessageKind::Info, tag.to_string()).await,
                    }
                }
                Message::CopyOutResponse(_) => {
                    booleans.clear();
                    out.start_set(vec![ColumnMeta { name: "COPY".into(), numeric: false }]).await;
                }
                Message::CopyData(data) => {
                    let line = data.data().strip_suffix(b"\n").unwrap_or(data.data());
                    out.chunk.push(|text| {
                        push_text(text, line);
                        true
                    });
                    out.row_done().await;
                }
                Message::CopyInResponse(_) => {
                    let mut refusal = BytesMut::new();
                    let sent = match frontend::copy_fail("SqlNook cannot send data for COPY FROM STDIN", &mut refusal) {
                        Ok(()) => self.send(&refusal).await,
                        Err(e) => Err(e),
                    };
                    if let Err(e) = sent {
                        return lost(out, false, e.to_string()).await;
                    }
                }
                Message::ErrorResponse(e) => {
                    out.flush().await;
                    let error = ServerMessage::read(e.fields());
                    if error.code == "57014" && stop_by.is_some() {
                        continue;
                    }
                    failed = true;
                    if matches!(error.severity.as_str(), "FATAL" | "PANIC") {
                        fatal = Some(error.text.clone());
                    }
                    out.message(MessageKind::Error, error.describe(sql, line)).await;
                }
                Message::NoticeResponse(notice) => {
                    let notice = ServerMessage::read(notice.fields());
                    let text = format!("{}: {}{}", notice.severity, notice.text, notice.extra);
                    out.message(MessageKind::Info, text).await;
                }
                Message::ReadyForQuery(ready) => {
                    out.flush().await;
                    let open = ready.status() != b'I';
                    if open != self.transaction {
                        self.transaction = open;
                        out.send(Event::Transaction(open)).await;
                    }
                    return match (stop_by, failed) {
                        (Some(_), _) => End::Cancelled,
                        (None, true) => End::Failed,
                        (None, false) => End::Ok,
                    };
                }
                _ => {}
            }
        }
    }
}

async fn lost(out: &mut Output, cancelled: bool, reason: String) -> End {
    out.flush().await;
    out.message(MessageKind::Error, reason.clone()).await;
    End::Lost { cancelled, reason }
}

fn push_text(out: &mut String, bytes: &[u8]) {
    match std::str::from_utf8(bytes) {
        Ok(text) => out.push_str(text),
        // Databases with the SQL_ASCII encoding may hold anything.
        Err(_) => out.push_str(&String::from_utf8_lossy(bytes)),
    }
}

fn is_numeric(oid: u32) -> bool {
    // int8, int2, int4, oid, float4, float8, money, numeric
    matches!(oid, 20 | 21 | 23 | 26 | 700 | 701 | 790 | 1700)
}

impl Postgres {
    async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        self.stream.write_all(data).await?;
        self.stream.flush().await
    }

    /// Adds what the server has sent to the buffer. Safe to drop while waiting.
    async fn read(&mut self) -> io::Result<()> {
        self.buffer.reserve(READ_SIZE);
        if self.stream.read_buf(&mut self.buffer).await? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "The server closed the connection."));
        }
        Ok(())
    }

    async fn receive(&mut self) -> Result<Message, String> {
        loop {
            match Message::parse(&mut self.buffer).map_err(|e| e.to_string())? {
                Some(Message::ErrorResponse(e)) => {
                    let error = ServerMessage::read(e.fields());
                    return Err(format!("{}: {} ({}){}", error.severity, error.text, error.code, error.extra));
                }
                Some(message) => return Ok(message),
                None => self.read().await.map_err(|e| e.to_string())?,
            }
        }
    }

    async fn log_in(&mut self, options: &ConnectOptions, encrypted: bool) -> Result<Event, String> {
        let Auth::Sql { user, password } = &options.auth else {
            return Err("Windows Authentication is not supported for PostgreSQL. Use a user name.".into());
        };
        let database = if options.database.is_empty() { DEFAULT_DATABASE } else { &options.database };
        let parameters =
            [("user", user.as_str()), ("database", database), ("application_name", "SqlNook"), ("client_encoding", "UTF8")];
        let mut request = BytesMut::new();
        let io = |e: io::Error| e.to_string();
        frontend::startup_message(parameters, &mut request).map_err(io)?;
        self.send(&request).await.map_err(io)?;

        let mut version = String::new();
        let mut scram: Option<sasl::ScramSha256> = None;
        loop {
            let mut reply = BytesMut::new();
            match self.receive().await? {
                Message::AuthenticationCleartextPassword => {
                    if !encrypted && !self.address.is_local() {
                        return Err("The server wants the password in readable form over an unencrypted connection. \
                            Turn on \"Encrypt connection\"."
                            .into());
                    }
                    frontend::password_message(password.as_bytes(), &mut reply).map_err(io)?;
                }
                Message::AuthenticationMd5Password(body) => {
                    let hash = md5_hash(user.as_bytes(), password.as_bytes(), body.salt());
                    frontend::password_message(hash.as_bytes(), &mut reply).map_err(io)?;
                }
                Message::AuthenticationSasl(body) => {
                    let offered: Vec<String> =
                        body.mechanisms().map(|m| Ok(m.to_string())).collect().map_err(io)?;
                    if !offered.iter().any(|m| m == sasl::SCRAM_SHA_256) {
                        return Err(format!("Unsupported sign-in method: {}.", offered.join(", ")));
                    }
                    let state = sasl::ScramSha256::new(password.as_bytes(), sasl::ChannelBinding::unsupported());
                    frontend::sasl_initial_response(sasl::SCRAM_SHA_256, state.message(), &mut reply).map_err(io)?;
                    scram = Some(state);
                }
                Message::AuthenticationSaslContinue(body) => {
                    let state = scram.as_mut().ok_or("Unexpected sign-in message.")?;
                    state.update(body.data()).map_err(io)?;
                    frontend::sasl_response(state.message(), &mut reply).map_err(io)?;
                }
                // Proves that the server knows the password too.
                Message::AuthenticationSaslFinal(body) => {
                    scram.as_mut().ok_or("Unexpected sign-in message.")?.finish(body.data()).map_err(io)?;
                }
                Message::AuthenticationGss | Message::AuthenticationSspi | Message::AuthenticationKerberosV5 => {
                    return Err("The server wants a Windows or Kerberos sign-in, which SqlNook does not support for \
                        PostgreSQL. Use a user with a password."
                        .into());
                }
                Message::BackendKeyData(key) => self.key = (key.process_id(), key.secret_key()),
                Message::ParameterStatus(p) if p.name().is_ok_and(|n| n == "server_version") => {
                    // Packagers append their own details, as in "17.2 (Debian 17.2-1)".
                    let full = p.value().unwrap_or_default();
                    version = full.split_whitespace().next().unwrap_or_default().to_string();
                }
                Message::ReadyForQuery(_) => {
                    return Ok(Event::Connected { database: database.to_string(), spid: self.key.0, version });
                }
                _ => {}
            }
            if !reply.is_empty() {
                self.send(&reply).await.map_err(io)?;
            }
        }
    }
}

/// Cancelling needs a second connection. The server closes it once the signal is sent.
async fn request_cancel(address: Address, security: Security, key: (i32, i32)) -> Result<(), String> {
    let (mut stream, _) = open(&address, &security).await?;
    let mut request = BytesMut::new();
    frontend::cancel_request(key.0, key.1, &mut request);
    stream.write_all(&request).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;
    let _ = stream.read(&mut [0; 1]).await;
    Ok(())
}

/// Opens the transport. Returns whether it is encrypted.
async fn open(address: &Address, security: &Security) -> Result<(Box<dyn Transport>, bool), String> {
    let mut tcp = connect_tcp(address).await?;
    if !security.encrypt {
        return Ok((Box::new(tcp), false));
    }
    let io = |e: io::Error| format!("Secure connection failed: {e}");
    let mut request = BytesMut::new();
    frontend::ssl_request(&mut request);
    tcp.write_all(&request).await.map_err(io)?;
    let mut answer = [0];
    tcp.read_exact(&mut answer).await.map_err(io)?;
    if answer != *b"S" {
        // A default local installation has no certificate, and there is nothing to protect.
        if address.is_local() {
            return Ok((Box::new(tcp), false));
        }
        return Err("The server does not support encryption.\n\
            Turn off \"Encrypt connection\" to connect anyway; everything is then readable on the network."
            .into());
    }
    let trust = security.trust_cert || address.is_local();
    let connector = native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(trust)
        .danger_accept_invalid_hostnames(trust)
        .build()
        .map_err(|e| e.to_string())?;
    let stream = tokio_native_tls::TlsConnector::from(connector).connect(&address.host, tcp).await.map_err(|e| {
        format!("Secure connection failed: {e}\nIf you trust this server, enable \"Trust server certificate\".")
    })?;
    Ok((Box::new(stream), true))
}

pub(crate) async fn connect_tcp(address: &Address) -> Result<TcpStream, String> {
    let port = address.port;
    let connected = if address.host.eq_ignore_ascii_case("localhost") {
        // Windows retries a refused port for seconds, so the address most servers use goes first.
        match TcpStream::connect(("127.0.0.1", port)).await {
            Err(_) => TcpStream::connect(("::1", port)).await,
            ok => ok,
        }
    } else {
        TcpStream::connect((address.host.as_str(), port)).await
    };
    let stream = connected.map_err(|e| format!("Cannot reach {} on port {port}: {e}", address.host))?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

#[derive(Default)]
struct ServerMessage {
    severity: String,
    code: String,
    text: String,
    /// Detail and hint, each on its own line.
    extra: String,
    /// Where in a routine it happened. Shown for errors only, like in psql.
    context: String,
    /// 1-based character position in the statement.
    position: Option<usize>,
}

impl ServerMessage {
    fn read(mut fields: ErrorFields<'_>) -> Self {
        let mut message = Self::default();
        while let Ok(Some(field)) = fields.next() {
            let value = String::from_utf8_lossy(field.value_bytes());
            match field.type_() {
                b'S' => message.severity = value.into_owned(),
                // The same without translation; sent after `S`.
                b'V' => message.severity = value.into_owned(),
                b'C' => message.code = value.into_owned(),
                b'M' => message.text = value.into_owned(),
                b'P' => message.position = value.parse().ok(),
                b'D' => message.extra.push_str(&format!("\nDetail: {value}")),
                b'H' => message.extra.push_str(&format!("\nHint: {value}")),
                b'W' => message.context = format!("\nContext: {value}"),
                _ => {}
            }
        }
        message
    }

    fn describe(&self, sql: &str, first_line: usize) -> String {
        let before = self.position.map_or(0, |p| sql.chars().take(p.saturating_sub(1)).filter(|c| *c == '\n').count());
        let line = first_line + before;
        format!("{} {}, Line {line}\n{}{}{}", self.severity, self.code, self.text, self.extra, self.context)
    }
}
