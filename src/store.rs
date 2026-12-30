//! Local state in one SQLite file: query history, unsaved tabs and saved connections.
//! Query results and passwords are never written here.

use std::{path::Path, sync::Mutex, time::Duration};

use rusqlite::{Connection, OptionalExtension, Result, Row, params};

use crate::db::Engine;

pub struct Store(Mutex<Connection>);

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    pub id: i64,
    /// Unix time in seconds.
    pub executed_at: i64,
    pub server: String,
    pub database: String,
    pub sql: String,
    pub duration_ms: i64,
    pub rows: i64,
    pub outcome: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedTab {
    pub title: String,
    pub path: Option<String>,
    pub text: String,
    /// True when `text` differs from the file at `path`.
    pub dirty: bool,
    pub connection: Option<i64>,
    /// Database or schema that was in use; empty for the one of the connection.
    pub database: String,
    pub active: bool,
    /// Zero-based lines.
    pub bookmarks: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedConnection {
    /// Zero until saved.
    pub id: i64,
    /// Chosen by the user; may be empty.
    pub name: String,
    pub engine: Engine,
    pub server: String,
    pub database: String,
    /// Empty for Windows Authentication.
    pub user: String,
    pub encrypt: bool,
    pub trust_cert: bool,
    /// One of the colors of the user interface, or 0.
    pub color: u8,
}

impl SavedConnection {
    /// What the user knows this connection by.
    pub fn title(&self) -> &str {
        if self.name.is_empty() { &self.server } else { &self.name }
    }

    /// Whether both open the same database as the same user. Only one of them can be saved.
    pub fn same_target(&self, other: &Self) -> bool {
        self.same_login(other) && self.database == other.database
    }

    /// Whether both use the same stored password.
    pub fn same_login(&self, other: &Self) -> bool {
        self.engine == other.engine && self.server == other.server && self.user == other.user
    }
}

/// Opened and saved files that are remembered.
const RECENT_FILES: usize = 50;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS history (
    id INTEGER PRIMARY KEY,
    executed_at INTEGER NOT NULL,
    server TEXT NOT NULL,
    database TEXT NOT NULL,
    sql TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    rows INTEGER NOT NULL,
    outcome TEXT NOT NULL
);
-- Trigram tokens allow substring search, which suits identifiers better than whole words.
CREATE VIRTUAL TABLE IF NOT EXISTS history_fts USING fts5(
    sql, content='history', content_rowid='id', tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS history_ai AFTER INSERT ON history BEGIN
    INSERT INTO history_fts(rowid, sql) VALUES (new.id, new.sql);
END;
CREATE TRIGGER IF NOT EXISTS history_ad AFTER DELETE ON history BEGIN
    INSERT INTO history_fts(history_fts, rowid, sql) VALUES ('delete', old.id, old.sql);
END;
CREATE TABLE IF NOT EXISTS tabs (
    position INTEGER PRIMARY KEY,
    title TEXT NOT NULL,
    path TEXT,
    text TEXT NOT NULL,
    dirty INTEGER NOT NULL,
    connection INTEGER,
    active INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS connections (
    id INTEGER PRIMARY KEY,
    engine TEXT NOT NULL,
    server TEXT NOT NULL,
    database TEXT NOT NULL,
    user TEXT NOT NULL,
    encrypt INTEGER NOT NULL,
    trust_cert INTEGER NOT NULL,
    last_used INTEGER NOT NULL DEFAULT 0,
    name TEXT NOT NULL DEFAULT '',
    color INTEGER NOT NULL DEFAULT 0,
    UNIQUE (engine, server, database, user)
);
-- Outlives the tab, so a file opened again later has its bookmarks.
CREATE TABLE IF NOT EXISTS file_bookmarks (path TEXT PRIMARY KEY COLLATE NOCASE, lines TEXT NOT NULL);
-- The files opened or saved last; the highest rowid is the newest.
CREATE TABLE IF NOT EXISTS recent_files (path TEXT PRIMARY KEY COLLATE NOCASE);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(db: Connection) -> Result<Self> {
        db.busy_timeout(Duration::from_secs(3))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-1024; PRAGMA secure_delete=ON;",
        )?;
        // Older files know SQL Server only. The table is replaced, because its unique key changed too.
        let old_connections =
            db.prepare("SELECT server FROM connections").is_ok() && db.prepare("SELECT engine FROM connections").is_err();
        if old_connections {
            db.execute_batch(&format!(
                "BEGIN; ALTER TABLE connections RENAME TO old_connections; {SCHEMA}
                 INSERT INTO connections (id, engine, server, database, user, encrypt, trust_cert, last_used)
                 SELECT id, 'mssql', server, database, user, encrypt, trust_cert, last_used FROM old_connections;
                 DROP TABLE old_connections; COMMIT;"
            ))?;
        } else {
            db.execute_batch(SCHEMA)?;
        }
        // Added after the first version, whose files have the table without it.
        if db.prepare("SELECT bookmarks FROM tabs").is_err() {
            db.execute_batch("ALTER TABLE tabs ADD COLUMN bookmarks TEXT NOT NULL DEFAULT ''")?;
        }
        if db.prepare("SELECT database FROM tabs").is_err() {
            db.execute_batch("ALTER TABLE tabs ADD COLUMN database TEXT NOT NULL DEFAULT ''")?;
        }
        if db.prepare("SELECT name FROM connections").is_err() {
            db.execute_batch("ALTER TABLE connections ADD COLUMN name TEXT NOT NULL DEFAULT ''")?;
        }
        if db.prepare("SELECT color FROM connections").is_err() {
            db.execute_batch("ALTER TABLE connections ADD COLUMN color INTEGER NOT NULL DEFAULT 0")?;
        }
        Ok(Self(Mutex::new(db)))
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add_history(&self, e: &HistoryEntry) -> Result<i64> {
        let db = self.db();
        db.prepare_cached(
            "INSERT INTO history (executed_at, server, database, sql, duration_ms, rows, outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?
        .execute(params![e.executed_at, e.server, e.database, e.sql, e.duration_ms, e.rows, e.outcome])?;
        Ok(db.last_insert_rowid())
    }

    /// Newest first. Every whitespace-separated term must appear somewhere in the query text.
    pub fn search_history(&self, search: &str, limit: usize) -> Result<Vec<HistoryEntry>> {
        let terms: Vec<&str> = search.split_whitespace().collect();
        // Trigram search needs at least three characters per term; shorter ones filter with LIKE.
        let (long, short): (Vec<&str>, Vec<&str>) = terms.iter().partition(|t| t.chars().count() >= 3);
        let mut sql = String::from(
            "SELECT id, executed_at, server, database, sql, duration_ms, rows, outcome FROM history WHERE 1",
        );
        let mut args: Vec<String> = Vec::new();
        if !long.is_empty() {
            let quoted: Vec<String> = long.iter().map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect();
            args.push(quoted.join(" AND "));
            sql.push_str(" AND id IN (SELECT rowid FROM history_fts WHERE history_fts MATCH ?)");
        }
        for term in short {
            let escaped = term.replace('\\', r"\\").replace('%', r"\%").replace('_', r"\_");
            args.push(format!("%{escaped}%"));
            sql.push_str(r" AND sql LIKE ? ESCAPE '\'");
        }
        sql.push_str(&format!(" ORDER BY id DESC LIMIT {limit}"));
        let db = self.db();
        let mut stmt = db.prepare(&sql)?;
        stmt.query_map(rusqlite::params_from_iter(args), history_row)?.collect()
    }

    pub fn delete_history(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM history WHERE id = ?1", [id]).map(drop)
    }

    pub fn clear_history(&self) -> Result<()> {
        self.db().execute("DELETE FROM history", []).map(drop)
    }

    /// Replaces the saved tabs atomically, so a crash leaves either the old or the new set.
    pub fn save_tabs(&self, tabs: &[SavedTab]) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM tabs", [])?;
        for (ix, t) in tabs.iter().enumerate() {
            tx.prepare_cached(
                "INSERT INTO tabs (position, title, path, text, dirty, connection, active, bookmarks, database)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(params![
                ix as i64,
                t.title,
                t.path,
                t.text,
                t.dirty,
                t.connection,
                t.active,
                join(&t.bookmarks),
                t.database
            ])?;
        }
        tx.commit()
    }

    pub fn load_tabs(&self) -> Result<Vec<SavedTab>> {
        let db = self.db();
        let mut stmt =
            db.prepare("SELECT title, path, text, dirty, connection, active, bookmarks, database FROM tabs ORDER BY position")?;
        stmt.query_map([], |r| {
            Ok(SavedTab {
                title: r.get(0)?,
                path: r.get(1)?,
                text: r.get(2)?,
                dirty: r.get(3)?,
                connection: r.get(4)?,
                active: r.get(5)?,
                bookmarks: split(&r.get::<_, String>(6)?),
                database: r.get(7)?,
            })
        })?
        .collect()
    }

    pub fn save_file_bookmarks(&self, path: &str, lines: &[usize]) -> Result<()> {
        let db = self.db();
        if lines.is_empty() {
            return db.execute("DELETE FROM file_bookmarks WHERE path = ?1", [path]).map(drop);
        }
        db.execute("INSERT OR REPLACE INTO file_bookmarks VALUES (?1, ?2)", [path, &join(lines)]).map(drop)
    }

    pub fn file_bookmarks(&self, path: &str) -> Result<Vec<usize>> {
        let lines: Option<String> = self
            .db()
            .query_row("SELECT lines FROM file_bookmarks WHERE path = ?1", [path], |r| r.get(0))
            .optional()?;
        Ok(split(&lines.unwrap_or_default()))
    }

    /// Puts the file at the top of the recent ones and forgets the oldest above the limit.
    pub fn add_recent_file(&self, path: &str) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO recent_files (rowid, path) SELECT coalesce(max(rowid), 0) + 1, ?1 FROM recent_files",
            [path],
        )?;
        tx.execute(
            "DELETE FROM recent_files WHERE rowid NOT IN (SELECT rowid FROM recent_files ORDER BY rowid DESC LIMIT ?1)",
            [RECENT_FILES as i64],
        )?;
        tx.commit()
    }

    /// Last used first.
    pub fn recent_files(&self) -> Result<Vec<String>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT path FROM recent_files ORDER BY rowid DESC")?;
        stmt.query_map([], |r| r.get(0))?.collect()
    }

    pub fn delete_recent_file(&self, path: &str) -> Result<()> {
        self.db().execute("DELETE FROM recent_files WHERE path = ?1", [path]).map(drop)
    }

    /// Updates a connection that has an id. Without one, inserts or updates by engine, server, database and user,
    /// where no name and no color keep the old ones. Returns the connection id.
    pub fn save_connection(&self, c: &SavedConnection, used_at: i64) -> Result<i64> {
        if c.id != 0 {
            let changed = self.db().execute(
                "UPDATE connections SET engine = ?1, server = ?2, database = ?3, user = ?4, encrypt = ?5, trust_cert = ?6,
                    last_used = ?7, name = ?8, color = ?9
                 WHERE id = ?10",
                params![c.engine.key(), c.server, c.database, c.user, c.encrypt, c.trust_cert, used_at, c.name, c.color, c.id],
            )?;
            // It may have been removed meanwhile; then it is saved as a new one.
            if changed > 0 {
                return Ok(c.id);
            }
        }
        self.db().query_row(
            "INSERT INTO connections (engine, server, database, user, encrypt, trust_cert, last_used, name, color)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (engine, server, database, user) DO UPDATE SET
                encrypt = excluded.encrypt, trust_cert = excluded.trust_cert, last_used = excluded.last_used,
                name = CASE excluded.name WHEN '' THEN name ELSE excluded.name END,
                color = CASE excluded.color WHEN 0 THEN color ELSE excluded.color END
             RETURNING id",
            params![c.engine.key(), c.server, c.database, c.user, c.encrypt, c.trust_cert, used_at, c.name, c.color],
            |r| r.get(0),
        )
    }

    /// Most recently used first.
    pub fn connections(&self) -> Result<Vec<SavedConnection>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT id, engine, server, database, user, encrypt, trust_cert, name, color FROM connections ORDER BY last_used DESC, id",
        )?;
        stmt.query_map([], |r| {
            Ok(SavedConnection {
                id: r.get(0)?,
                // Written by a newer version with more engines.
                engine: Engine::from_key(&r.get::<_, String>(1)?).unwrap_or_default(),
                server: r.get(2)?,
                database: r.get(3)?,
                user: r.get(4)?,
                encrypt: r.get(5)?,
                trust_cert: r.get(6)?,
                name: r.get(7)?,
                color: r.get(8)?,
            })
        })?
        .collect()
    }

    pub fn delete_connection(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM connections WHERE id = ?1", [id]).map(drop)
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        self.db().query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0)).optional()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.db()
            .execute(
                "INSERT INTO settings VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                [key, value],
            )
            .map(drop)
    }
}

fn join(lines: &[usize]) -> String {
    lines.iter().map(usize::to_string).collect::<Vec<_>>().join(",")
}

fn split(lines: &str) -> Vec<usize> {
    lines.split(',').filter_map(|l| l.parse().ok()).collect()
}

fn history_row(r: &Row<'_>) -> Result<HistoryEntry> {
    Ok(HistoryEntry {
        id: r.get(0)?,
        executed_at: r.get(1)?,
        server: r.get(2)?,
        database: r.get(3)?,
        sql: r.get(4)?,
        duration_ms: r.get(5)?,
        rows: r.get(6)?,
        outcome: r.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with(queries: &[&str]) -> Store {
        let store = Store::in_memory().unwrap();
        for sql in queries {
            let entry = HistoryEntry {
                id: 0,
                executed_at: 1,
                server: "s".into(),
                database: "d".into(),
                sql: sql.to_string(),
                duration_ms: 5,
                rows: 1,
                outcome: "ok".into(),
            };
            store.add_history(&entry).unwrap();
        }
        store
    }

    fn found(store: &Store, search: &str) -> Vec<String> {
        store.search_history(search, 50).unwrap().into_iter().map(|e| e.sql).collect()
    }

    #[test]
    fn history_search_matches_substrings_and_all_terms() {
        let s = store_with(&["select * from Orders", "delete from OrderLines", "select 100% as [a_b]", "SELECT 'ığüş'"]);
        assert_eq!(found(&s, "").len(), 4);
        assert_eq!(found(&s, "order"), ["delete from OrderLines", "select * from Orders"]);
        assert_eq!(found(&s, "order select"), ["select * from Orders"]);
        assert_eq!(found(&s, "ORDER *"), ["select * from Orders"]);
        assert_eq!(found(&s, "0%"), ["select 100% as [a_b]"]);
        assert_eq!(found(&s, "_b"), ["select 100% as [a_b]"]);
        assert_eq!(found(&s, "ğüş"), ["SELECT 'ığüş'"]);
        assert!(found(&s, "\" OR \"x").is_empty());
    }

    #[test]
    fn deleted_history_is_not_searchable() {
        let s = store_with(&["select secret_value", "select other"]);
        let id = s.search_history("secret", 1).unwrap()[0].id;
        s.delete_history(id).unwrap();
        assert!(found(&s, "secret").is_empty());
        s.clear_history().unwrap();
        assert!(found(&s, "").is_empty() && found(&s, "other").is_empty());
    }

    #[test]
    fn upgrades_the_first_version() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE tabs (position INTEGER PRIMARY KEY, title TEXT NOT NULL, path TEXT, text TEXT NOT NULL,
                dirty INTEGER NOT NULL, connection INTEGER, active INTEGER NOT NULL);
             INSERT INTO tabs VALUES (0, 'old', NULL, 'select 1', 1, NULL, 1);
             CREATE TABLE connections (id INTEGER PRIMARY KEY, server TEXT NOT NULL, database TEXT NOT NULL,
                user TEXT NOT NULL, encrypt INTEGER NOT NULL, trust_cert INTEGER NOT NULL,
                last_used INTEGER NOT NULL DEFAULT 0, UNIQUE (server, database, user));
             INSERT INTO connections VALUES (7, 'srv', 'db', 'sa', 1, 0, 5);",
        )
        .unwrap();
        let store = Store::init(db).unwrap();
        let tabs = store.load_tabs().unwrap();
        assert_eq!((tabs[0].text.as_str(), tabs[0].bookmarks.len()), ("select 1", 0));
        let old = SavedConnection {
            id: 7,
            name: String::new(),
            engine: Engine::SqlServer,
            server: "srv".into(),
            database: "db".into(),
            user: "sa".into(),
            encrypt: true,
            trust_cert: false,
            color: 0,
        };
        assert_eq!(store.connections().unwrap(), [old.clone()]);
        let id = store.save_connection(&SavedConnection { id: 0, engine: Engine::MySql, ..old }, 6).unwrap();
        assert_ne!(id, 7, "the same address in another engine is a different connection");
        assert_eq!(store.connections().unwrap()[0].engine, Engine::MySql);
    }

    #[test]
    fn bookmarks_round_trip() {
        let s = Store::in_memory().unwrap();
        s.save_tabs(&[SavedTab { bookmarks: vec![0, 12], ..Default::default() }]).unwrap();
        assert_eq!(s.load_tabs().unwrap()[0].bookmarks, [0, 12]);
        s.save_file_bookmarks(r"C:\a.sql", &[3, 4]).unwrap();
        assert_eq!(s.file_bookmarks(r"c:\A.sql").unwrap(), [3, 4]);
        s.save_file_bookmarks(r"C:\a.sql", &[]).unwrap();
        assert!(s.file_bookmarks(r"C:\a.sql").unwrap().is_empty());
    }

    #[test]
    fn recent_files_are_unique_ordered_and_limited() {
        let s = Store::in_memory().unwrap();
        for ix in 0..60 {
            s.add_recent_file(&format!(r"C:\{ix}.sql")).unwrap();
        }
        s.add_recent_file(r"C:\30.SQL").unwrap();
        let files = s.recent_files().unwrap();
        assert_eq!(files.len(), RECENT_FILES);
        assert_eq!(files[..3], [r"C:\30.SQL", r"C:\59.sql", r"C:\58.sql"]);
        s.delete_recent_file(r"C:\59.sql").unwrap();
        assert_eq!(s.recent_files().unwrap()[1], r"C:\58.sql");
    }

    #[test]
    fn tabs_connections_and_settings_round_trip() {
        let s = Store::in_memory().unwrap();
        let tab = |t: &str| SavedTab { title: t.into(), text: "x".into(), database: "BI".into(), dirty: true, ..Default::default() };
        s.save_tabs(&[tab("a"), tab("b")]).unwrap();
        s.save_tabs(&[tab("c")]).unwrap();
        assert_eq!(s.load_tabs().unwrap(), [tab("c")]);

        let c = SavedConnection { server: "x".into(), encrypt: true, ..Default::default() };
        let id = s.save_connection(&c, 1).unwrap();
        assert_eq!(s.save_connection(&SavedConnection { encrypt: false, ..c }, 2).unwrap(), id);
        let all = s.connections().unwrap();
        assert_eq!((all.len(), all[0].encrypt), (1, false));

        let named = SavedConnection { id, name: "Prod".into(), server: "y".into(), color: 1, ..Default::default() };
        assert_eq!(s.save_connection(&named, 3).unwrap(), id, "an edited connection stays the same one");
        assert_eq!(s.save_connection(&SavedConnection { id: 0, name: String::new(), color: 0, ..named.clone() }, 4).unwrap(), id);
        assert_eq!(s.connections().unwrap(), [named], "connecting again without a name keeps name and color");

        assert_eq!(s.setting("theme").unwrap(), None);
        s.set_setting("theme", "dark").unwrap();
        s.set_setting("theme", "light").unwrap();
        assert_eq!(s.setting("theme").unwrap().as_deref(), Some("light"));
    }
}
