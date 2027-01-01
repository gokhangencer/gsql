//! The supported database engines and what differs between them outside of their protocols.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Engine {
    #[default]
    SqlServer,
    Postgres,
    /// Also MariaDB.
    MySql,
    Oracle,
}

impl Engine {
    pub const ALL: [Engine; 4] = [Engine::SqlServer, Engine::Postgres, Engine::MySql, Engine::Oracle];

    pub fn label(self) -> &'static str {
        match self {
            Engine::SqlServer => "SQL Server",
            Engine::Postgres => "PostgreSQL",
            Engine::MySql => "MySQL",
            Engine::Oracle => "Oracle",
        }
    }

    /// Stable name used in SqlNook's own files.
    pub fn key(self) -> &'static str {
        match self {
            Engine::SqlServer => "mssql",
            Engine::Postgres => "postgres",
            Engine::MySql => "mysql",
            Engine::Oracle => "oracle",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.key() == key)
    }

    pub fn default_user(self) -> &'static str {
        match self {
            Engine::SqlServer | Engine::Oracle => "",
            Engine::Postgres => "postgres",
            Engine::MySql => "root",
        }
    }

    pub fn quote(self, name: &str) -> String {
        match self {
            Engine::SqlServer => format!("[{}]", name.replace(']', "]]")),
            Engine::Postgres | Engine::Oracle => format!("\"{}\"", name.replace('"', "\"\"")),
            Engine::MySql => format!("`{}`", name.replace('`', "``")),
        }
    }

    /// Whether names in `schema` are normally written without it.
    pub fn hides_schema(self, schema: &str) -> bool {
        match self {
            Engine::SqlServer => false,
            Engine::Postgres => schema == "public",
            Engine::MySql | Engine::Oracle => true,
        }
    }

    /// Whether what the explorer lists below a server are schemas, so that objects need no schema.
    pub fn schema_is_database(self) -> bool {
        matches!(self, Engine::MySql | Engine::Oracle)
    }

    /// The statement that moves an open session to another database or schema. `None` when that takes a new session.
    pub fn use_database(self, name: &str) -> Option<String> {
        match self {
            Engine::SqlServer | Engine::MySql => Some(format!("USE {}", self.quote(name))),
            Engine::Oracle => Some(format!("ALTER SESSION SET CURRENT_SCHEMA = {}", self.quote(name))),
            Engine::Postgres => None,
        }
    }

    /// A script showing the first rows of `table`, which must already be quoted.
    pub fn select_top(self, table: &str) -> String {
        match self {
            Engine::SqlServer => format!("SELECT TOP (1000) *\nFROM {table};"),
            // FETCH FIRST needs version 12.
            Engine::Oracle => format!("SELECT *\nFROM {table}\nWHERE ROWNUM <= 1000;"),
            _ => format!("SELECT *\nFROM {table}\nLIMIT 1000;"),
        }
    }
}

/// A TCP address of PostgreSQL or MySQL, written as `host`, `host:port` or `[ipv6]:port`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub host: String,
    pub port: u16,
}

impl Address {
    pub fn parse(engine: Engine, server: &str) -> Result<Self, String> {
        let server = server.trim();
        let (host, port) = if let Some(rest) = server.strip_prefix('[') {
            let (host, rest) = rest.split_once(']').ok_or("Missing ] after the IPv6 address.")?;
            (host, rest.strip_prefix(':'))
        } else {
            match server.split_once([':', ',']) {
                // More than one colon is an IPv6 address without a port.
                Some((_, port)) if port.contains(':') => (server, None),
                Some((host, port)) => (host.trim(), Some(port)),
                None => (server, None),
            }
        };
        if host.is_empty() {
            return Err("Server name is required.".into());
        }
        let port = match port {
            Some(port) => port.trim().parse().map_err(|_| format!("Invalid port: {}", port.trim()))?,
            None if engine == Engine::MySql => 3306,
            None => 5432,
        };
        // Like SSMS, so the habit works everywhere.
        let host = if host == "." { "localhost" } else { host };
        Ok(Self { host: host.into(), port })
    }

    /// Traffic to this address never leaves the machine.
    pub fn is_local(&self) -> bool {
        self.host.eq_ignore_ascii_case("localhost")
            || self.host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_addresses() {
        let p = |s: &str| Address::parse(Engine::Postgres, s).map(|a| (a.host, a.port));
        let ok = |h: &str, port| Ok((h.to_string(), port));
        assert_eq!(p("db01"), ok("db01", 5432));
        assert_eq!(p(" db01 : 6000 "), ok("db01", 6000));
        assert_eq!(p("db01,6000"), ok("db01", 6000));
        assert_eq!(p("."), ok("localhost", 5432));
        assert_eq!(p("::1"), ok("::1", 5432));
        assert_eq!(p("[::1]:7000"), ok("::1", 7000));
        assert_eq!(Address::parse(Engine::MySql, "x").unwrap().port, 3306);
        for bad in ["", ":5432", "db:abc", "[::1"] {
            assert!(p(bad).is_err(), "{bad}");
        }
        for local in ["localhost", "127.0.0.1", "[::1]", "."] {
            assert!(Address::parse(Engine::Postgres, local).unwrap().is_local(), "{local}");
        }
        assert!(!Address::parse(Engine::Postgres, "10.0.0.1").unwrap().is_local());
    }
}
