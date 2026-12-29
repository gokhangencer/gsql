//! Passwords live in Windows Credential Manager, never in GSql's own files.

use crate::db::Engine;

fn entry(engine: Engine, server: &str, user: &str) -> keyring::Result<keyring::Entry> {
    let server = server.to_lowercase();
    let service = match engine {
        // Kept as it was when this was the only engine.
        Engine::SqlServer => format!("GSql:{server}"),
        engine => format!("GSql:{}:{server}", engine.key()),
    };
    keyring::Entry::new(&service, user)
}

pub fn load(engine: Engine, server: &str, user: &str) -> Option<String> {
    entry(engine, server, user).ok()?.get_password().ok()
}

pub fn save(engine: Engine, server: &str, user: &str, password: &str) -> keyring::Result<()> {
    entry(engine, server, user)?.set_password(password)
}

pub fn delete(engine: Engine, server: &str, user: &str) {
    if let Ok(entry) = entry(engine, server, user) {
        let _ = entry.delete_credential();
    }
}
