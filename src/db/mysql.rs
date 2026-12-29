//! MySQL and MariaDB session built on mysql_async.

use std::pin::pin;

use mysql_async::{
    Column, Conn, DriverError, Error, Opts, OptsBuilder, Row, SslOpts, Value,
    consts::{ColumnType, StatusFlags},
    prelude::Queryable,
};
use tokio::time::{Instant, sleep_until, timeout};

use super::{
    Auth, ColumnMeta, ConnectOptions, Event, MessageKind, RowChunk,
    engine::{Address, Engine},
    script::{CANCEL_TIMEOUT, Cancel, Driver, End, Output},
};

pub(crate) struct MySql {
    conn: Conn,
    opts: Opts,
    transaction: bool,
}

/// The character set number that marks a column as raw bytes.
const BINARY: u16 = 63;

impl Driver for MySql {
    const ENGINE: Engine = Engine::MySql;

    async fn connect(options: &ConnectOptions) -> Result<(Self, Event), String> {
        let address = Address::parse(Engine::MySql, &options.server)?;
        let Auth::Sql { user, password } = &options.auth else {
            return Err("Windows Authentication is not supported for MySQL. Use a user name.".into());
        };
        let local = address.is_local();
        // Avoids trying IPv6 first, where Windows retries a refused port for seconds.
        let host = if address.host.eq_ignore_ascii_case("localhost") { "127.0.0.1" } else { &address.host };
        let trust = options.trust_cert || local;
        let tls = SslOpts::default().with_danger_accept_invalid_certs(trust).with_danger_skip_domain_validation(trust);
        let base = OptsBuilder::default()
            .ip_or_hostname(host)
            .tcp_port(address.port)
            .user(Some(user))
            .pass(Some(password))
            .db_name(Some(&options.database).filter(|d| !d.is_empty()))
            .prefer_socket(false);
        let mut opts: Opts = base.clone().ssl_opts(options.encrypt.then_some(tls)).into();
        let mut conn = Conn::new(opts.clone()).await;
        if local && matches!(conn, Err(Error::Driver(DriverError::NoClientSslFlagFromServer))) {
            // Nothing leaves this machine, so a server without a certificate is fine.
            opts = base.into();
            conn = Conn::new(opts.clone()).await;
        }
        let mut conn = conn.map_err(|e| match e {
            Error::Server(e) => format!("Error {} ({}): {}", e.code, e.state, e.message),
            Error::Driver(DriverError::NoClientSslFlagFromServer) => "The server does not support encryption.\n\
                Turn off \"Encrypt connection\" to connect anyway; everything is then readable on the network."
                .into(),
            Error::Io(mysql_async::IoError::Tls(e)) => format!(
                "Secure connection failed: {e}\nIf you trust this server, enable \"Trust server certificate\"."
            ),
            Error::Io(e) => format!("Cannot reach {} on port {}: {e}", address.host, address.port),
            e => e.to_string(),
        })?;
        let info: Option<(Option<String>, String)> =
            conn.query_first("SELECT DATABASE(), VERSION()").await.map_err(|e| e.to_string())?;
        let (database, version) = info.unwrap_or_default();
        let connected =
            Event::Connected { database: database.unwrap_or_default(), spid: conn.id() as i32, version };
        Ok((Self { conn, opts, transaction: false }, connected))
    }

    async fn execute(&mut self, sql: &str, line: usize, cancel: &mut Cancel, out: &mut Output) -> End {
        let mut stop = Stop { cancel, by: None, opts: self.opts.clone(), id: self.conn.id() };
        let read = read(&mut self.conn, sql, &mut stop, out).await;
        let cancelled = stop.by.is_some();
        out.flush().await;
        let warnings = match read {
            Ok(warnings) => warnings,
            Err(Failure::NoReaction) => {
                let reason = "The server did not react to the cancel request.".to_string();
                return End::Lost { cancelled: true, reason };
            }
            Err(Failure::Error(Error::Server(e))) => {
                if !cancelled {
                    let line = line + line_in_statement(&e.message) - 1;
                    let text = format!("Error {} ({}), Line {line}\n{}", e.code, e.state, e.message);
                    out.message(MessageKind::Error, text).await;
                }
                // An error rolls back at most the statement, or everything after a deadlock.
                self.update_state(sql, out).await;
                return if cancelled { End::Cancelled } else { End::Failed };
            }
            Err(Failure::Error(e)) => {
                let reason = e.to_string();
                out.message(MessageKind::Error, reason.clone()).await;
                return End::Lost { cancelled, reason };
            }
        };
        self.update_state(sql, out).await;
        if cancelled {
            return End::Cancelled;
        }
        if warnings > 0 && !first_word(sql).eq_ignore_ascii_case("show") {
            let details: Vec<(String, u32, String)> = self.conn.query("SHOW WARNINGS").await.unwrap_or_default();
            for (level, code, text) in details {
                out.message(MessageKind::Info, format!("{level} {code}: {text}")).await;
            }
        }
        End::Ok
    }
}

enum Failure {
    Error(Error),
    /// The connection is still busy with a cancelled statement.
    NoReaction,
}

struct Stop<'a> {
    cancel: &'a mut Cancel,
    /// Set once the cancel was sent: when to give up waiting for its effect.
    by: Option<Instant>,
    opts: Opts,
    id: u32,
}

impl Stop<'_> {
    /// Finishes `work`, asking the server to stop the statement if the user cancels meanwhile.
    async fn guard<T>(&mut self, work: impl Future<Output = Result<T, Error>>) -> Result<T, Failure> {
        let mut work = pin!(work);
        loop {
            tokio::select! {
                biased;
                done = work.as_mut() => return done.map_err(Failure::Error),
                _ = self.cancel.requested(), if self.by.is_none() => {}
                _ = sleep_until(self.by.unwrap_or_else(Instant::now)), if self.by.is_some() => {
                    return Err(Failure::NoReaction);
                }
            }
            self.send().await;
        }
    }

    async fn send(&mut self) {
        self.by = Some(Instant::now() + CANCEL_TIMEOUT);
        let kill = async {
            let mut conn = Conn::new(self.opts.clone()).await?;
            conn.query_drop(format!("KILL QUERY {}", self.id)).await?;
            conn.disconnect().await
        };
        // If it cannot be delivered, the deadline ends the wait.
        let _ = timeout(CANCEL_TIMEOUT, kill).await;
    }
}

/// Streams all result sets of the statement. Returns the number of warnings.
async fn read(conn: &mut Conn, sql: &str, stop: &mut Stop<'_>, out: &mut Output) -> Result<u16, Failure> {
    let mut result = stop.guard(conn.query_iter(sql)).await?;
    let mut shown_sets = false;
    loop {
        let columns = result.columns().filter(|c| !c.is_empty());
        let Some(columns) = columns else {
            // A procedure ends with a status of its own after its result sets.
            if !shown_sets {
                out.rows_affected(result.affected_rows()).await;
                let info = result.info().into_owned();
                if !info.is_empty() {
                    out.message(MessageKind::Info, info).await;
                }
            }
            if result.is_empty() {
                return Ok(result.warnings());
            }
            stop.guard(result.next()).await?;
            continue;
        };
        shown_sets = true;
        let meta = columns.iter().map(|c| ColumnMeta { name: c.name_str().into_owned(), numeric: is_numeric(c) });
        out.start_set(meta.collect()).await;
        let mut rows = 0u64;
        while let Some(row) = stop.guard(result.next()).await? {
            if stop.by.is_some() {
                continue;
            }
            push_row(&mut out.chunk, row, &columns);
            rows += 1;
            out.row_done().await;
            // While rows keep coming, `guard` never gets to look at the cancel request.
            if rows.is_multiple_of(RowChunk::ROWS as u64) && stop.cancel.is_requested() {
                stop.send().await;
            }
        }
        out.flush().await;
        if stop.by.is_none() {
            out.rows_affected(rows).await;
        }
        if result.is_empty() {
            return Ok(result.warnings());
        }
    }
}

impl MySql {
    /// Reports what the statement changed about the session.
    async fn update_state(&mut self, sql: &str, out: &mut Output) {
        if let Some(ok) = self.conn.last_ok_packet() {
            let open = ok.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS);
            if open != self.transaction {
                self.transaction = open;
                out.send(Event::Transaction(open)).await;
            }
        }
        if first_word(sql).eq_ignore_ascii_case("use")
            && let Ok(Some(Some(database))) = self.conn.query_first::<Option<String>, _>("SELECT DATABASE()").await
        {
            out.send(Event::Database(database)).await;
        }
    }
}

fn first_word(sql: &str) -> &str {
    sql.split(|c: char| !c.is_alphanumeric()).next().unwrap_or_default()
}

/// Syntax errors end with "at line N", counted from the start of the statement.
fn line_in_statement(message: &str) -> usize {
    message.rsplit_once(" at line ").and_then(|(_, line)| line.parse().ok()).unwrap_or(1).max(1)
}

fn is_numeric(column: &Column) -> bool {
    use ColumnType::*;
    matches!(
        column.column_type(),
        MYSQL_TYPE_DECIMAL
            | MYSQL_TYPE_NEWDECIMAL
            | MYSQL_TYPE_TINY
            | MYSQL_TYPE_SHORT
            | MYSQL_TYPE_INT24
            | MYSQL_TYPE_LONG
            | MYSQL_TYPE_LONGLONG
            | MYSQL_TYPE_FLOAT
            | MYSQL_TYPE_DOUBLE
            | MYSQL_TYPE_YEAR
            | MYSQL_TYPE_BIT
    )
}

fn push_row(chunk: &mut RowChunk, row: Row, columns: &[Column]) {
    use ColumnType::*;
    for (value, column) in row.unwrap().into_iter().zip(columns) {
        chunk.push(|out| {
            let bytes = match value {
                Value::NULL => return false,
                Value::Bytes(bytes) => bytes,
                // Only prepared statements return other kinds.
                other => {
                    out.push_str(&other.as_sql(true));
                    return true;
                }
            };
            match column.column_type() {
                MYSQL_TYPE_BIT => {
                    let number = bytes.iter().fold(0u64, |n, b| n << 8 | u64::from(*b));
                    out.push_str(&number.to_string());
                }
                MYSQL_TYPE_GEOMETRY => super::push_hex(out, &bytes),
                MYSQL_TYPE_STRING
                | MYSQL_TYPE_VAR_STRING
                | MYSQL_TYPE_VARCHAR
                | MYSQL_TYPE_TINY_BLOB
                | MYSQL_TYPE_BLOB
                | MYSQL_TYPE_MEDIUM_BLOB
                | MYSQL_TYPE_LONG_BLOB
                    if column.character_set() == BINARY =>
                {
                    super::push_hex(out, &bytes)
                }
                _ => out.push_str(&String::from_utf8_lossy(&bytes)),
            }
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_error_lines() {
        assert_eq!(line_in_statement("You have an error ... near 'x' at line 3"), 3);
        assert_eq!(line_in_statement("Table 'a.b' doesn't exist"), 1);
        assert_eq!(first_word("USE `x`"), "USE");
    }
}
