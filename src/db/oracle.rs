//! Oracle session built on the `oracle` crate, which needs Oracle's own client library.
//!
//! The library only has blocking calls, so each statement runs on a thread of its own and sends
//! its results back through a channel.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use oracle::{
    Connection, Connector, InitParams, Privilege, ResultSet as Cursor, Row,
    oci_attr::TransactionInProgress,
    sql_type::OracleType,
};
use tokio::{
    sync::mpsc::{Receiver, Sender, channel},
    time::{Instant, sleep_until, timeout_at},
};

use super::{
    Auth, ColumnMeta, ConnectOptions, Event, MessageKind, RowChunk,
    engine::Engine,
    runtime,
    script::{CANCEL_TIMEOUT, Cancel, Driver, End, Output},
    statement::{is_plsql, skip_comments},
};

pub(crate) struct Oracle {
    conn: Arc<Connection>,
    transaction: bool,
}

/// Rows per round trip. The client reserves room for the longest possible value of each of them.
const FETCH_ROWS: u32 = 200;

/// Errors after which the connection cannot be used, such as "end-of-file on communication channel".
const LOST: [i32; 12] = [28, 1012, 1033, 1034, 1089, 1092, 2396, 3113, 3114, 3135, 12537, 12547];

impl Driver for Oracle {
    const ENGINE: Engine = Engine::Oracle;

    async fn connect(options: &ConnectOptions) -> Result<(Self, Event), String> {
        let options = options.clone();
        runtime().spawn_blocking(move || connect(&options)).await.map_err(|e| e.to_string())?
    }

    async fn execute(&mut self, sql: &str, line: usize, cancel: &mut Cancel, out: &mut Output) -> End {
        let (sender, mut events) = channel(4);
        let stop = Arc::new(AtomicBool::new(false));
        let mut running = Running { conn: self.conn.clone(), stop: stop.clone(), done: false };
        let (conn, sql) = (self.conn.clone(), sql.to_string());
        let work = runtime().spawn_blocking(move || {
            let run = Run { conn: &conn, events: &sender, stop: &stop };
            let result = run.statement(&sql).map_err(|e| Failure::new(&conn, &sql, line, &e));
            // Known to the client, so this costs no round trip. Clients before 12.1 cannot tell.
            let open = conn.oci_attr::<TransactionInProgress>().unwrap_or(false);
            (result, open)
        });
        let by = match forward(&mut events, &mut running, cancel, out).await {
            Ok(by) => by,
            Err(NoReaction) => {
                return End::Lost { cancelled: true, reason: "The server did not react to the cancel request.".into() };
            }
        };
        running.done = true;
        let (result, open) = match work.await {
            Ok(finished) => finished,
            Err(e) => return End::Lost { cancelled: by, reason: e.to_string() },
        };
        if open != self.transaction {
            self.transaction = open;
            out.send(Event::Transaction(open)).await;
        }
        match result {
            Ok(()) if by => End::Cancelled,
            Ok(()) => End::Ok,
            Err(Failure { text, lost: true }) => {
                out.message(MessageKind::Error, text.clone()).await;
                End::Lost { cancelled: by, reason: text }
            }
            Err(_) if by => End::Cancelled,
            Err(Failure { text, .. }) => {
                out.message(MessageKind::Error, text).await;
                End::Failed
            }
        }
    }
}

struct NoReaction;

/// Passes events on until the statement ends. Returns whether it was cancelled.
async fn forward(
    events: &mut Receiver<Event>,
    running: &mut Running,
    cancel: &mut Cancel,
    out: &mut Output,
) -> Result<bool, NoReaction> {
    let mut deadline = None;
    let mut interrupt = None;
    loop {
        tokio::select! {
            biased;
            _ = cancel.requested(), if deadline.is_none() => {
                deadline = Some(Instant::now() + CANCEL_TIMEOUT);
                interrupt = Some(running.interrupt());
            }
            event = events.recv() => match event {
                Some(event) if deadline.is_none() => out.send(event).await,
                Some(_) => {}
                None => break,
            },
            _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => return Err(NoReaction),
        }
    }
    if let (Some(interrupt), Some(deadline)) = (interrupt, deadline) {
        // It must not hit the next statement.
        timeout_at(deadline, interrupt).await.map_err(|_| NoReaction)?.ok();
    }
    Ok(deadline.is_some())
}

/// Stops the statement when the session is dropped while it runs.
struct Running {
    conn: Arc<Connection>,
    stop: Arc<AtomicBool>,
    done: bool,
}

impl Running {
    fn interrupt(&self) -> tokio::task::JoinHandle<()> {
        self.stop.store(true, Ordering::Relaxed);
        let conn = self.conn.clone();
        runtime().spawn_blocking(move || {
            let _ = conn.break_execution();
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.done {
            self.interrupt();
        }
    }
}

struct Failure {
    text: String,
    lost: bool,
}

impl Failure {
    fn new(conn: &Connection, sql: &str, line: usize, error: &oracle::Error) -> Self {
        let Some(db) = error.db_error() else { return Self { text: error.to_string(), lost: false } };
        let lost = LOST.contains(&db.code()) || !matches!(conn.status(), Ok(oracle::ConnStatus::Normal));
        let line = line + error_line(sql, db.message(), db.offset() as usize) - 1;
        Self { text: format!("Error ORA-{:05}, Line {line}\n{}", db.code(), without_help(db.message())), lost }
    }
}

/// The message without the link that newer clients add as a last line.
fn without_help(message: &str) -> &str {
    message.split_once("\nHelp: http").map_or(message, |(text, _)| text)
}

fn describe(error: oracle::Error) -> String {
    match error.db_error() {
        Some(db) => without_help(db.message()).to_string(),
        None => error.to_string(),
    }
}

/// The 1-based line of the statement that an error is about.
fn error_line(sql: &str, message: &str, offset: usize) -> usize {
    // PL/SQL counts lines itself, in compile errors and at the end of a runtime error's stack.
    for mark in ["ORA-06550: line ", "ORA-06512: at line "] {
        let digits = message.split_once(mark).map(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next());
        if let Some(line) = digits.flatten().and_then(|d| d.parse().ok()) {
            return line;
        }
    }
    1 + sql.as_bytes().iter().take(offset).filter(|b| **b == b'\n').count()
}

struct Run<'a> {
    conn: &'a Connection,
    events: &'a Sender<Event>,
    stop: &'a AtomicBool,
}

impl Run<'_> {
    /// False when nobody wants the results any more.
    fn send(&self, event: Event) -> bool {
        self.events.blocking_send(event).is_ok() && !self.stop.load(Ordering::Relaxed)
    }

    fn info(&self, text: String) {
        self.send(Event::Message { kind: MessageKind::Info, text });
    }

    fn statement(&self, sql: &str) -> oracle::Result<()> {
        let call = as_call(sql);
        let sql = call.as_deref().unwrap_or(sql);
        let mut statement = self.conn.statement(sql).fetch_array_size(FETCH_ROWS).build()?;
        if statement.is_query() {
            return self.rows(statement.query(&[])?);
        }
        statement.execute(&[])?;
        if statement.is_plsql() {
            while let Some(mut cursor) = statement.implicit_result()? {
                self.rows(cursor.query()?)?;
            }
            self.server_output()?;
        }
        if statement.is_dml() {
            self.send(Event::RowsAffected(statement.row_count()?));
        } else if !self.compile_errors(sql)? {
            self.info("Completed.".into());
        }
        if first_word(sql).eq_ignore_ascii_case("alter") {
            // The statement may have been ALTER SESSION SET CURRENT_SCHEMA.
            let schema = self.conn.query_row_as::<String>("SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM DUAL", &[])?;
            self.send(Event::Database(schema));
        }
        Ok(())
    }

    fn rows(&self, cursor: Cursor<'_, Row>) -> oracle::Result<()> {
        let types: Vec<OracleType> = cursor.column_info().iter().map(|c| c.oracle_type().clone()).collect();
        let columns = cursor.column_info().iter().zip(&types);
        let meta = columns.map(|(c, ty)| ColumnMeta { name: c.name().to_string(), numeric: is_numeric(ty) });
        if !self.send(Event::ResultStarted(meta.collect())) {
            return Ok(());
        }
        let mut chunk = RowChunk::new(types.len());
        let mut count = 0;
        for row in cursor {
            let row = row?;
            for (value, ty) in row.sql_values().iter().zip(&types) {
                chunk.push(|out| match value.get::<Option<String>>() {
                    Ok(None) => false,
                    Ok(Some(text)) => {
                        out.push_str(&text);
                        true
                    }
                    Err(e) => {
                        out.push_str(&format!("<{ty} cannot be shown: {e}>"));
                        true
                    }
                });
            }
            count += 1;
            if chunk.is_full() && !self.send(Event::Rows(std::mem::replace(&mut chunk, RowChunk::new(types.len())))) {
                return Ok(());
            }
        }
        if !chunk.is_empty() {
            self.send(Event::Rows(chunk));
        }
        self.send(Event::RowsAffected(count));
        Ok(())
    }

    /// Shows what the statement wrote with DBMS_OUTPUT.PUT_LINE.
    fn server_output(&self) -> oracle::Result<()> {
        const READ: &str = "DECLARE
                line VARCHAR2(32767); done INTEGER; text CLOB;
            BEGIN
                LOOP
                    DBMS_OUTPUT.GET_LINE(line, done);
                    EXIT WHEN done != 0;
                    line := SUBSTR(line, 1, 32766) || CHR(10);
                    IF text IS NULL THEN text := line; ELSE DBMS_LOB.WRITEAPPEND(text, LENGTH(line), line); END IF;
                END LOOP;
                :text := text;
            END;";
        let read = self.conn.execute(READ, &[&OracleType::CLOB])?;
        if let Some(text) = read.bind_value::<_, Option<String>>(1)? {
            self.info(text.trim_end_matches('\n').to_string());
        }
        Ok(())
    }

    /// Objects are created even when their source has errors, which the server only warns about.
    fn compile_errors(&self, sql: &str) -> oracle::Result<bool> {
        const COMPILED_WITH_ERRORS: i32 = 24344;
        if self.conn.last_warning().and_then(|w| w.oci_code()) != Some(COMPILED_WITH_ERRORS) {
            return Ok(false);
        }
        let mut text = "Created with compilation errors.".to_string();
        if let Some((schema, name)) = created_name(sql) {
            let rows = self.conn.query_as::<(u32, u32, String)>(
                "SELECT line, position, text FROM all_errors
                 WHERE owner = NVL(:1, SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')) AND name = :2 AND attribute = 'ERROR'
                 ORDER BY type, sequence",
                &[&schema, &name],
            )?;
            for row in rows {
                let (line, column, message) = row?;
                text += &format!("\n{name}, line {line}, column {column}: {}", message.trim_end());
            }
        }
        self.send(Event::Message { kind: MessageKind::Error, text });
        Ok(true)
    }
}

fn is_numeric(ty: &OracleType) -> bool {
    use OracleType::*;
    matches!(ty, Number(..) | Float(_) | BinaryFloat | BinaryDouble | Int64 | UInt64)
}

fn first_word(sql: &str) -> &str {
    skip_comments(sql).split(|c: char| !c.is_alphanumeric()).next().unwrap_or_default()
}

/// `EXEC name(...)` is a command of SQL*Plus that stands for a block.
fn as_call(sql: &str) -> Option<String> {
    let word = first_word(sql);
    // The comments stay, so line numbers do not change.
    let (comments, call) = sql.split_at(sql.len() - skip_comments(sql).len());
    let rest = &call[word.len()..];
    (word.eq_ignore_ascii_case("exec") || word.eq_ignore_ascii_case("execute"))
        .then(|| format!("{comments}BEGIN{} ; END;", rest.trim_end().trim_end_matches(';')))
}

/// Schema and name of the object that `CREATE ...` makes, spelled as in the data dictionary.
fn created_name(sql: &str) -> Option<(Option<String>, String)> {
    if !is_plsql(sql) {
        return None;
    }
    const BEFORE_NAME: [&str; 14] = [
        "create", "or", "replace", "editionable", "noneditionable", "function", "procedure", "package", "trigger",
        "type", "body", "if", "not", "exists",
    ];
    let mut rest = skip_comments(sql);
    loop {
        rest = rest.trim_start();
        let word = first_word(rest);
        if word.is_empty() || !BEFORE_NAME.iter().any(|w| w.eq_ignore_ascii_case(word)) {
            break;
        }
        rest = &rest[word.len()..];
    }
    let part = |text: &mut &str| -> Option<String> {
        if let Some(quoted) = text.strip_prefix('"') {
            let (name, after) = quoted.split_once('"')?;
            *text = after;
            return Some(name.into());
        }
        let end = text.find(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$' | '#')).unwrap_or(text.len());
        let name = text[..end].to_uppercase();
        *text = &text[end..];
        (!name.is_empty()).then_some(name)
    };
    let first = part(&mut rest)?;
    match rest.strip_prefix('.') {
        Some(mut rest) => Some((Some(first), part(&mut rest)?)),
        None => Some((None, first)),
    }
}

fn connect(options: &ConnectOptions) -> Result<(Oracle, Event), String> {
    let Auth::Sql { user, password } = &options.auth else {
        return Err("Windows Authentication is not supported for Oracle. Use a user name.".into());
    };
    init_client()?;
    let (user, privilege) = split_privilege(user);
    let mut connector = Connector::new(user, password.as_str(), connect_string(&options.server));
    if let Some(privilege) = privilege {
        connector.privilege(privilege);
    }
    let conn = connector.connect().map_err(describe)?;
    let start = || -> oracle::Result<Event> {
        if !options.database.is_empty() {
            let set = |name: &str| {
                conn.execute(&format!("ALTER SESSION SET CURRENT_SCHEMA = {}", Engine::Oracle.quote(name)), &[])
            };
            // Typed names are mostly in lower case, but Oracle stores them in upper case.
            set(&options.database).or_else(|e| set(&options.database.to_uppercase()).map_err(|_| e))?;
        }
        // Without a limit; the default loses output with an error.
        conn.execute("BEGIN DBMS_OUTPUT.ENABLE(NULL); END;", &[])?;
        let (database, spid) = conn.query_row_as::<(String, i32)>(
            "SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA'), TO_NUMBER(SYS_CONTEXT('USERENV', 'SID')) FROM DUAL",
            &[],
        )?;
        Ok(Event::Connected { database, spid, version: conn.server_version()?.0.to_string() })
    };
    let connected = start().map_err(describe)?;
    Ok((Oracle { conn: Arc::new(conn), transaction: false }, connected))
}

/// `sys as sysdba`, the way SQL*Plus takes it.
fn split_privilege(user: &str) -> (&str, Option<Privilege>) {
    let words: Vec<&str> = user.split_whitespace().collect();
    match words[..] {
        [name, by, role] if by.eq_ignore_ascii_case("as") => match role.to_ascii_lowercase().as_str() {
            "sysdba" => (name, Some(Privilege::Sysdba)),
            "sysoper" => (name, Some(Privilege::Sysoper)),
            _ => (user, None),
        },
        _ => (user, None),
    }
}

/// Everything but `host:port:sid` is understood by the client library itself.
fn connect_string(server: &str) -> String {
    let server = server.trim();
    let parts: Vec<&str> = server.split(':').map(str::trim).collect();
    match parts[..] {
        [host, port, sid]
            if !host.is_empty()
                && port.parse::<u16>().is_ok()
                && !sid.is_empty()
                && sid.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '#')) =>
        {
            format!(
                "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST={host})(PORT={port}))(CONNECT_DATA=(SID={sid})))"
            )
        }
        _ => server.to_string(),
    }
}

fn init_client() -> Result<(), String> {
    if InitParams::is_initialized() {
        return Ok(());
    }
    let dir = client_dir().ok_or("Oracle Instant Client (64-bit) was not found on this computer.")?;
    let mut params = InitParams::new();
    params.oracle_client_lib_dir(dir.as_os_str()).and_then(|p| p.init()).map(drop).map_err(|e| {
        format!("The Oracle client in {} could not be loaded: {e}", dir.display())
    })
}

/// The folder with a 64-bit `oci.dll`: on PATH, or where Instant Client is usually unpacked.
pub(crate) fn client_dir() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    dirs.extend(std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)));
    if let Some(home) = std::env::var_os("ORACLE_HOME").map(PathBuf::from) {
        dirs.extend([home.join("bin"), home]);
    }
    dirs.extend(std::env::var_os("PATH").iter().flat_map(std::env::split_paths));
    let is_client = |dir: &PathBuf| is_64_bit(&dir.join("oci.dll")).unwrap_or(false);
    if let Some(found) = dirs.into_iter().find(is_client) {
        return Some(found);
    }
    let mut roots = vec![PathBuf::from(r"C:\"), PathBuf::from(r"C:\oracle")];
    if let Some(programs) = std::env::var_os("ProgramFiles").map(PathBuf::from) {
        roots.extend([programs.join("Oracle"), programs]);
    }
    let folders = roots.iter().filter_map(|root| std::fs::read_dir(root).ok()).flat_map(|dir| dir.flatten());
    let unpacked = folders.map(|f| f.path()).filter(|path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        name.starts_with("instantclient")
    });
    unpacked.filter(is_client).max_by_key(|path| version_in(path))
}

/// `instantclient_21_13` gives 21, 13.
fn version_in(path: &Path) -> Vec<u32> {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    name.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect()
}

/// Reads the machine type from the header. A 32-bit library cannot be loaded.
fn is_64_bit(dll: &Path) -> Option<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(dll).ok()?;
    let mut word = [0u8; 4];
    file.seek(SeekFrom::Start(0x3c)).ok()?;
    file.read_exact(&mut word).ok()?;
    // Skips the signature "PE\0\0".
    file.seek(SeekFrom::Start(u64::from(u32::from_le_bytes(word)) + 4)).ok()?;
    file.read_exact(&mut word[..2]).ok()?;
    Some(u16::from_le_bytes([word[0], word[1]]) == 0x8664)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_error_lines() {
        assert_eq!(error_line("select\nx\nfrom dual", "ORA-00904: \"X\": invalid identifier", 7), 2);
        assert_eq!(error_line("begin", "ORA-06550: line 3, column 5:\nPLS-00201", 0), 3);
        assert_eq!(error_line("begin", "ORA-01403: no data found\nORA-06512: at \"A.B\", line 9\nORA-06512: at line 4", 0), 4);
        assert_eq!(error_line("x", "ORA-1", 500), 1);
    }

    #[test]
    fn understands_servers_and_users() {
        assert_eq!(connect_string(" db:1521/orcl "), "db:1521/orcl");
        assert_eq!(connect_string("PROD"), "PROD");
        assert_eq!(connect_string("tcps://db:2484/orcl"), "tcps://db:2484/orcl");
        assert!(connect_string("db:1521:ORCL").contains("(SID=ORCL)"));
        assert!(matches!(split_privilege("sys AS sysdba"), ("sys", Some(Privilege::Sysdba))));
        assert!(matches!(split_privilege("scott"), ("scott", None)));
    }

    #[test]
    fn rewrites_exec_and_reads_created_names() {
        assert_eq!(as_call("exec p(1);").as_deref(), Some("BEGIN p(1) ; END;"));
        assert_eq!(as_call("-- x\nexecute p").as_deref(), Some("-- x\nBEGIN p ; END;"));
        assert_eq!(as_call("executed"), None);
        let name = |sql| created_name(sql).map(|(schema, name)| (schema.unwrap_or_default(), name));
        let is = |schema: &str, name: &str| Some((schema.to_string(), name.to_string()));
        assert_eq!(name("create or replace procedure hr.p_1(x int) is"), is("HR", "P_1"));
        assert_eq!(name("CREATE EDITIONABLE PACKAGE BODY \"My Pkg\" as"), is("", "My Pkg"));
        assert_eq!(name("create table t (a int)"), None);
    }

    #[test]
    fn picks_the_newest_client() {
        let newer = version_in(Path::new("instantclient_21_13")) > version_in(Path::new("instantclient_21_9"));
        assert!(newer);
    }

    /// Needs no server, but does load the client when this computer has one.
    #[test]
    fn explains_an_unreachable_server() {
        if client_dir().is_none() {
            return;
        }
        let options = ConnectOptions {
            engine: Engine::Oracle,
            server: "127.0.0.1:1/none".into(),
            database: String::new(),
            auth: Auth::Sql { user: "u".into(), password: "p".into() },
            encrypt: false,
            trust_cert: false,
        };
        let error = connect(&options).err().unwrap();
        assert!(error.starts_with("ORA-125") && !error.contains("Help:"), "{error}");
    }
}
