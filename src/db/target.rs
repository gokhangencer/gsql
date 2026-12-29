//! Resolves SSMS-style server names to a transport.

#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    /// Shared-memory style local pipe, used by SSMS for servers on this machine.
    Local { instance: String },
    LocalDb { instance: String },
    Pipe(String),
    Tcp { host: String, port: u16 },
    /// A named instance whose port must be asked from SQL Server Browser.
    Browser { host: String, instance: String },
}

pub fn parse(server: &str, machine: &str) -> Result<Target, String> {
    let server = server.trim();
    let lower = server.to_ascii_lowercase();
    if let Some(instance) = lower.strip_prefix(r"(localdb)\") {
        // The name is passed to an external program, so accept only plain instance names.
        let valid = |c: char| c.is_alphanumeric() || "_-.#$".contains(c);
        if instance.is_empty() || instance.starts_with('-') || !instance.chars().all(valid) {
            return Err(format!("Invalid LocalDB instance name: {instance}"));
        }
        return Ok(Target::LocalDb { instance: server[r"(localdb)\".len()..].to_string() });
    }
    if lower.starts_with("np:") {
        return Ok(Target::Pipe(server[3..].to_string()));
    }
    if server.starts_with(r"\\") {
        return Ok(Target::Pipe(server.to_string()));
    }

    let force_tcp = lower.starts_with("tcp:");
    let address = if force_tcp { &server[4..] } else { server };
    let (name, port) = match address.split_once(',') {
        Some((name, port)) => {
            let port = port.trim().parse().map_err(|_| format!("Invalid port: {}", port.trim()))?;
            (name.trim(), Some(port))
        }
        None => (address, None),
    };
    let (host, instance) = match name.split_once('\\') {
        Some((host, instance)) => (host.trim(), Some(instance.trim()).filter(|i| !i.is_empty())),
        None => (name, None),
    };
    if host.is_empty() {
        return Err("Server name is required.".into());
    }

    let is_local = [".", "(local)", "localhost"].iter().any(|n| host.eq_ignore_ascii_case(n))
        || (!machine.is_empty() && host.eq_ignore_ascii_case(machine));
    let host = if [".", "(local)"].contains(&host.to_ascii_lowercase().as_str()) { "localhost" } else { host };
    Ok(match (port, instance) {
        (Some(port), _) => Target::Tcp { host: host.into(), port },
        (None, instance) if is_local && !force_tcp => {
            Target::Local { instance: instance.unwrap_or("MSSQLSERVER").to_ascii_uppercase() }
        }
        (None, Some(instance)) if !instance.eq_ignore_ascii_case("MSSQLSERVER") => {
            Target::Browser { host: host.into(), instance: instance.into() }
        }
        _ => Target::Tcp { host: host.into(), port: 1433 },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssms_style_names() {
        let p = |s| parse(s, "MYPC").unwrap();
        let local = |i: &str| Target::Local { instance: i.into() };
        let tcp = |h: &str, port| Target::Tcp { host: h.into(), port };
        assert_eq!(p("."), local("MSSQLSERVER"));
        assert_eq!(p(r"localhost\SqlExpress"), local("SQLEXPRESS"));
        assert_eq!(p(r"mypc\X"), local("X"));
        assert_eq!(p("db01"), tcp("db01", 1433));
        assert_eq!(p("db01, 1500"), tcp("db01", 1500));
        assert_eq!(p(r"db01\INST,1500"), tcp("db01", 1500));
        assert_eq!(p("tcp:localhost"), tcp("localhost", 1433));
        assert_eq!(p(".,1444"), tcp("localhost", 1444));
        assert_eq!(p(r"db01\INST"), Target::Browser { host: "db01".into(), instance: "INST".into() });
        assert_eq!(p(r"(LocalDB)\MSSQLLocalDB"), Target::LocalDb { instance: "MSSQLLocalDB".into() });
        assert_eq!(p(r"np:\\.\pipe\x"), Target::Pipe(r"\\.\pipe\x".into()));
    }

    #[test]
    fn rejects_bad_names() {
        for bad in ["", "  ", "db,abc", r"(localdb)\", r"(localdb)\a & b"] {
            assert!(parse(bad, "").is_err(), "{bad}");
        }
    }
}
