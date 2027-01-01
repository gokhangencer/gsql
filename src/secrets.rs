//! Passwords live in Windows Credential Manager, never in SqlNook's own files.

use crate::db::Engine;

const PREFIX: &str = "SqlNook";
/// The name of the program before 0.2. Its passwords move to the new name when they are first read.
const OLD_PREFIX: &str = "GSql";

fn entry(prefix: &str, engine: Engine, server: &str, user: &str) -> keyring::Result<keyring::Entry> {
    let server = server.to_lowercase();
    let service = match engine {
        // Kept as it was when this was the only engine.
        Engine::SqlServer => format!("{prefix}:{server}"),
        engine => format!("{prefix}:{}:{server}", engine.key()),
    };
    keyring::Entry::new(&service, user)
}

pub fn load(engine: Engine, server: &str, user: &str) -> Option<String> {
    if let Ok(password) = entry(PREFIX, engine, server, user).ok()?.get_password() {
        return Some(password);
    }
    let old = entry(OLD_PREFIX, engine, server, user).ok()?;
    let password = old.get_password().ok()?;
    if save(engine, server, user, &password).is_ok() {
        let _ = old.delete_credential();
    }
    Some(password)
}

pub fn save(engine: Engine, server: &str, user: &str, password: &str) -> keyring::Result<()> {
    entry(PREFIX, engine, server, user)?.set_password(password)
}

pub fn delete(engine: Engine, server: &str, user: &str) {
    for prefix in [PREFIX, OLD_PREFIX] {
        if let Ok(entry) = entry(prefix, engine, server, user) {
            let _ = entry.delete_credential();
        }
    }
}
