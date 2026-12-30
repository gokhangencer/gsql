//! Database metadata for the object explorer and completion.
//!
//! Uses its own connection so it never waits for, or interferes with, a query tab's session.

use std::{sync::Arc, time::Duration};

use futures::StreamExt;
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use super::{
    ConnectOptions, Event, MessageKind, ResultSet, Session, engine::Engine, mssql_catalog, mysql_catalog,
    oracle_catalog, pg_catalog, runtime,
};
use crate::complete;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    Table,
    View,
    Procedure,
    /// Returns rows, so it can be used in FROM.
    TableFunction,
    ScalarFunction,
    /// A group of routines in Oracle.
    Package,
    Synonym,
    Sequence,
    /// An alias, table, enumeration, domain or object type.
    Type,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DbObject {
    /// Shared between objects, since a database has few schemas and many objects.
    pub schema: Arc<str>,
    pub name: Box<str>,
    pub kind: ObjectKind,
    pub id: i64,
    /// Shipped with the server, such as `sys.tables`. Hidden in the explorer.
    pub system: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DbColumn {
    pub name: Box<str>,
    pub ty: Box<str>,
    pub nullable: bool,
    pub primary_key: bool,
    /// The server numbers new rows here. Not known for Oracle.
    pub automatic: bool,
}

type Reply = Result<ResultSet, String>;

struct Request {
    /// The database to be connected to, where the engine needs that to see its objects.
    database: Option<String>,
    sql: String,
    reply: oneshot::Sender<Reply>,
}

/// Cheap to clone. The connection opens on first use and closes when idle.
#[derive(Clone)]
pub struct Catalog {
    pub engine: Engine,
    requests: mpsc::UnboundedSender<Request>,
}

const IDLE_LIMIT: Duration = Duration::from_secs(120);
const QUERY_LIMIT: Duration = Duration::from_secs(60);

impl Catalog {
    pub fn new(options: ConnectOptions) -> Self {
        let engine = options.engine;
        let (requests, receiver) = mpsc::unbounded_channel();
        runtime().spawn(serve(options, receiver));
        Self { engine, requests }
    }

    pub(super) async fn fetch(&self, database: Option<&str>, sql: String) -> Reply {
        let closed = || "The metadata connection was closed.".to_string();
        // PostgreSQL connections cannot look into other databases.
        let database = database.filter(|_| self.engine == Engine::Postgres).map(str::to_string);
        let (reply, answer) = oneshot::channel();
        self.requests.send(Request { database, sql, reply }).map_err(|_| closed())?;
        answer.await.map_err(|_| closed())?
    }

    pub async fn databases(&self) -> Result<Vec<String>, String> {
        let sql = match self.engine {
            Engine::SqlServer => mssql_catalog::databases(),
            Engine::Postgres => pg_catalog::databases(),
            Engine::MySql => mysql_catalog::databases(),
            Engine::Oracle => oracle_catalog::databases(),
        };
        Ok(read_databases(&self.fetch(None, sql).await?))
    }

    pub async fn objects(&self, database: &str) -> Result<Vec<DbObject>, String> {
        let sql = match self.engine {
            Engine::SqlServer => mssql_catalog::objects(database),
            Engine::Postgres => pg_catalog::objects(),
            Engine::MySql => mysql_catalog::objects(database),
            Engine::Oracle => oracle_catalog::objects(database),
        };
        Ok(read_objects(&self.fetch(Some(database), sql).await?))
    }

    pub async fn columns(&self, database: &str, object: &DbObject) -> Result<Vec<DbColumn>, String> {
        let sql = match self.engine {
            Engine::SqlServer => mssql_catalog::columns(database, object.id),
            Engine::Postgres => pg_catalog::columns(object),
            Engine::MySql => mysql_catalog::columns(database, object),
            Engine::Oracle => oracle_catalog::columns(database, object),
        };
        Ok(read_columns(&self.fetch(Some(database), sql).await?))
    }

    /// The source as a script that changes the object when run. `None` when the source is
    /// encrypted or not visible to this login.
    pub async fn definition(&self, database: &str, object: &DbObject) -> Result<Option<String>, String> {
        let (sql, column) = match self.engine {
            Engine::SqlServer => (mssql_catalog::definition(database, object.id), 0),
            Engine::Postgres => (pg_catalog::definition(object), 0),
            Engine::MySql => mysql_catalog::definition(database, object),
            Engine::Oracle => (oracle_catalog::definition(database, object), 0),
        };
        let set = self.fetch(Some(database), sql).await?;
        Ok(set.cell(0, column).map(|source| match self.engine {
            Engine::SqlServer => complete::to_alter(source),
            Engine::Postgres => source.to_string(),
            Engine::MySql => mysql_catalog::to_script(object, source),
            Engine::Oracle => oracle_catalog::to_script(object, source),
        }))
    }
}

type Connection = (Session, futures::channel::mpsc::Receiver<Event>);

async fn serve(mut options: ConnectOptions, mut requests: mpsc::UnboundedReceiver<Request>) {
    let mut connection: Option<Connection> = None;
    loop {
        let request = if connection.is_some() {
            match timeout(IDLE_LIMIT, requests.recv()).await {
                Ok(request) => request,
                Err(_) => {
                    connection = None;
                    continue;
                }
            }
        } else {
            requests.recv().await
        };
        let Some(Request { database, sql, reply }) = request else { return };
        if let Some(database) = database.filter(|d| *d != options.database) {
            options.database = database;
            connection = None;
        }
        let result = timeout(QUERY_LIMIT, answer(&options, &mut connection, sql)).await.unwrap_or_else(|_| {
            // The connection is mid-query, so it cannot be reused.
            connection = None;
            Err("Reading metadata timed out.".into())
        });
        let _ = reply.send(result);
    }
}

async fn answer(options: &ConnectOptions, connection: &mut Option<Connection>, sql: String) -> Reply {
    if connection.is_none() {
        let (session, mut events) = Session::open(options.clone());
        match events.next().await {
            Some(Event::Connected { .. }) => *connection = Some((session, events)),
            Some(Event::ConnectFailed(message)) => return Err(message),
            _ => return Err("The connection was closed.".into()),
        }
    }
    let Some((session, events)) = connection else { unreachable!("connected above") };
    session.run(sql, 1);
    let mut set = ResultSet::default();
    let mut error = None;
    while let Some(event) = events.next().await {
        match event {
            Event::ResultStarted(columns) => set = ResultSet::new(columns),
            Event::Rows(chunk) => {
                set.append(chunk, usize::MAX);
            }
            Event::Message { kind: MessageKind::Error, text } => {
                error.get_or_insert(text);
            }
            Event::Finished { .. } => return error.map_or(Ok(set), Err),
            _ => {}
        }
    }
    *connection = None;
    Err(error.unwrap_or_else(|| "The connection was closed.".into()))
}

fn read_databases(set: &ResultSet) -> Vec<String> {
    (0..set.rows()).filter_map(|r| set.cell(r, 0)).map(str::to_string).collect()
}

/// Kinds use the type codes of SQL Server.
fn read_objects(set: &ResultSet) -> Vec<DbObject> {
    let mut schema: Arc<str> = "".into();
    let read = |row| {
        let name = set.cell(row, 0)?;
        // Rows are ordered by schema, so comparing with the previous one is enough to share it.
        if *schema != *name {
            schema = name.into();
        }
        let kind = match set.cell(row, 2)? {
            "U" => ObjectKind::Table,
            "V" => ObjectKind::View,
            "P" | "PC" => ObjectKind::Procedure,
            "IF" | "TF" | "FT" => ObjectKind::TableFunction,
            "PK" => ObjectKind::Package,
            "SN" => ObjectKind::Synonym,
            "SO" => ObjectKind::Sequence,
            "TY" => ObjectKind::Type,
            _ => ObjectKind::ScalarFunction,
        };
        Some(DbObject {
            schema: schema.clone(),
            name: set.cell(row, 1)?.into(),
            kind,
            id: set.cell(row, 3)?.parse().ok()?,
            system: set.cell(row, 4)? == "1",
        })
    };
    (0..set.rows()).filter_map(read).collect()
}

fn read_columns(set: &ResultSet) -> Vec<DbColumn> {
    let read = |row| {
        Some(DbColumn {
            name: set.cell(row, 0)?.into(),
            ty: set.cell(row, 1)?.into(),
            nullable: set.cell(row, 2)? == "1",
            primary_key: set.cell(row, 3)? == "1",
            automatic: set.cell(row, 4) == Some("1"),
        })
    };
    (0..set.rows()).filter_map(read).collect()
}
