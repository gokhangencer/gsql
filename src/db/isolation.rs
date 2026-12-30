//! The isolation level of transactions, which each session has for itself.

use super::{engine::Engine, result::ResultSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Snapshot,
    Serializable,
}

use Isolation::*;

impl Isolation {
    /// What the engine offers. PostgreSQL treats Read Uncommitted as Read Committed.
    pub fn of(engine: Engine) -> &'static [Self] {
        match engine {
            Engine::SqlServer => &[ReadUncommitted, ReadCommitted, RepeatableRead, Snapshot, Serializable],
            Engine::MySql => &[ReadUncommitted, ReadCommitted, RepeatableRead, Serializable],
            Engine::Postgres => &[ReadCommitted, RepeatableRead, Serializable],
            Engine::Oracle => &[ReadCommitted, Serializable],
        }
    }

    /// What a session starts with unless the server is set up in another way.
    pub fn default_of(engine: Engine) -> Self {
        if engine == Engine::MySql { RepeatableRead } else { ReadCommitted }
    }

    pub fn label(self) -> &'static str {
        match self {
            ReadUncommitted => "Read Uncommitted",
            ReadCommitted => "Read Committed",
            RepeatableRead => "Repeatable Read",
            Snapshot => "Snapshot",
            Serializable => "Serializable",
        }
    }

    /// Sets the level for the rest of the session.
    pub fn statement(self, engine: Engine) -> String {
        let level = self.label().to_uppercase();
        match engine {
            Engine::SqlServer => format!("SET TRANSACTION ISOLATION LEVEL {level}"),
            Engine::Postgres => format!("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL {level}"),
            Engine::MySql => format!("SET SESSION TRANSACTION ISOLATION LEVEL {level}"),
            Engine::Oracle => format!("ALTER SESSION SET ISOLATION_LEVEL = {level}"),
        }
    }

    /// Asks for the level of the session. Oracle shows it only to administrators.
    pub fn query(engine: Engine) -> Option<&'static str> {
        match engine {
            // Unlike a SELECT, it does not start a transaction where these start by themselves.
            Engine::SqlServer => Some("DBCC USEROPTIONS"),
            Engine::Postgres => Some("SHOW default_transaction_isolation"),
            // The name depends on the version.
            Engine::MySql => Some("SHOW SESSION VARIABLES WHERE Variable_name IN ('transaction_isolation', 'tx_isolation')"),
            Engine::Oracle => None,
        }
    }

    /// Finds the level in the answer to `query`.
    pub fn read(engine: Engine, answer: &ResultSet) -> Option<Self> {
        let row = (0..answer.rows()).find(|&r| engine != Engine::SqlServer || answer.cell(r, 0) == Some("isolation level"))?;
        Self::parse(engine, answer.cell(row, answer.columns.len().checked_sub(1)?)?)
    }

    fn parse(engine: Engine, text: &str) -> Option<Self> {
        let text = text.to_lowercase().replace(['-', '_'], " ");
        // SQL Server says `read committed snapshot` where the database reads committed rows from snapshots.
        let all = [ReadUncommitted, ReadCommitted, RepeatableRead, Snapshot, Serializable];
        let level = all.into_iter().find(|level| text.trim().starts_with(&level.label().to_lowercase()))?;
        Some(if engine == Engine::Postgres && level == ReadUncommitted { ReadCommitted } else { level })
    }

    /// Whether a script may have changed the level.
    pub fn is_mentioned(sql: &str) -> bool {
        sql.to_lowercase().contains("isolation")
    }

    /// The last level that a script sets, for the engine that does not tell.
    pub fn in_script(engine: Engine, sql: &str) -> Option<Self> {
        let sql = sql.to_lowercase();
        let (_, rest) = sql.rsplit_once("isolation_level")?;
        Self::parse(engine, rest.trim_start().strip_prefix('=')?.trim_start())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_understood() {
        assert_eq!(Isolation::parse(Engine::SqlServer, "read committed snapshot"), Some(ReadCommitted));
        assert_eq!(Isolation::parse(Engine::MySql, "REPEATABLE-READ"), Some(RepeatableRead));
        assert_eq!(Isolation::parse(Engine::Postgres, "read uncommitted"), Some(ReadCommitted));
        assert_eq!(Isolation::parse(Engine::Postgres, "?"), None);
        let script = "alter session set isolation_level = read committed;\nALTER SESSION SET ISOLATION_LEVEL=SERIALIZABLE;";
        assert_eq!(Isolation::in_script(Engine::Oracle, script), Some(Serializable));
    }
}
