//! Finds out whether something a connection needs is missing on this computer.

use std::{path::PathBuf, time::Duration};

use tokio::time::timeout;

use super::{
    engine::{Address, Engine},
    oracle,
    postgres::connect_tcp,
    runtime,
    target::{self, Target},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Missing {
    pub message: String,
    /// The vendor's official download page. SqlNook only opens it and never installs anything.
    pub url: &'static str,
}

const PROBE_LIMIT: Duration = Duration::from_secs(5);

/// Only looks at this computer; other servers are left alone until the user connects.
pub async fn check(engine: Engine, server: String) -> Option<Missing> {
    runtime().spawn(async move { probe(engine, &server).await }).await.ok().flatten()
}

async fn probe(engine: Engine, server: &str) -> Option<Missing> {
    let url = match engine {
        Engine::SqlServer => {
            let localdb = matches!(target::parse(server, ""), Ok(Target::LocalDb { .. }));
            return (localdb && localdb_program().is_none()).then(|| Missing {
                message: "SQL Server LocalDB is not installed on this computer.".into(),
                url: "https://learn.microsoft.com/en-us/sql/database-engine/configure-windows/sql-server-express-localdb",
            });
        }
        Engine::Oracle => {
            return oracle::client_dir().is_none().then(|| Missing {
                message: "Oracle Instant Client (64-bit) was not found on this computer. Unpack the \"Basic\" package \
                    into C:\\oracle, or put its folder on PATH."
                    .into(),
                url: "https://www.oracle.com/database/technologies/instant-client/winx64-64-downloads.html",
            });
        }
        Engine::Postgres => "https://www.postgresql.org/download/windows/",
        Engine::MySql => "https://dev.mysql.com/downloads/mysql/",
    };
    let address = Address::parse(engine, server).ok().filter(Address::is_local)?;
    if matches!(timeout(PROBE_LIMIT, connect_tcp(&address)).await, Ok(Ok(_))) {
        return None;
    }
    let message = format!(
        "No {} server answers on this computer at port {}. It is either stopped or not installed.",
        engine.label(),
        address.port
    );
    Some(Missing { message, url })
}

/// Also looks in the installation folders, because a fresh install is not on our PATH yet.
pub(crate) fn localdb_program() -> Option<PathBuf> {
    const NAME: &str = "SqlLocalDB.exe";
    let on_path = std::env::split_paths(&std::env::var_os("PATH")?).map(|dir| dir.join(NAME)).find(|p| p.is_file());
    on_path.or_else(|| {
        let root = PathBuf::from(std::env::var_os("ProgramFiles")?).join("Microsoft SQL Server");
        let versions = std::fs::read_dir(root).ok()?.flatten();
        let mut found: Vec<_> =
            versions.map(|v| v.path().join(r"Tools\Binn").join(NAME)).filter(|p| p.is_file()).collect();
        found.sort();
        found.pop()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_only_what_is_missing_here() {
        let check = |engine, server: &str| futures::executor::block_on(check(engine, server.into()));
        // Port 1 is reserved and never has a server.
        let missing = check(Engine::Postgres, "127.0.0.1:1").unwrap();
        assert!(missing.message.contains("PostgreSQL") && missing.message.contains("port 1."), "{}", missing.message);
        assert_eq!(check(Engine::MySql, "db.example.invalid"), None, "other machines are not probed");
        assert_eq!(check(Engine::SqlServer, "."), None);
    }
}
