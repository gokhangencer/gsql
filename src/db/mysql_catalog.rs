//! Metadata queries for MySQL and MariaDB. They return the columns that `catalog` reads.

use super::{
    catalog::{DbObject, ObjectKind},
    engine::Engine,
};

/// Written as hex, because the meaning of a backslash in a string depends on the server's settings.
fn literal(text: &str) -> String {
    let mut out = String::from("_utf8mb4 ");
    super::push_hex(&mut out, text.as_bytes());
    if text.is_empty() { "''".into() } else { out }
}

pub fn databases() -> String {
    "SELECT schema_name FROM information_schema.schemata
     ORDER BY schema_name IN ('information_schema', 'mysql', 'performance_schema', 'sys'), schema_name"
        .into()
}

/// MySQL has no object ids, so one is derived from kind and name.
pub fn objects(database: &str) -> String {
    let db = literal(database);
    let id = |kind: &str, name: &str| format!("CONV(LEFT(MD5(CONCAT({kind}, {name})), 15), 16, 10)");
    format!(
        "SELECT table_schema, table_name, IF(table_type = 'BASE TABLE', 'U', 'V'), {}, 0
         FROM information_schema.tables WHERE table_schema = {db}
         UNION ALL
         SELECT routine_schema, routine_name, IF(routine_type = 'PROCEDURE', 'P', 'FN'), {}, 0
         FROM information_schema.routines WHERE routine_schema = {db}
         ORDER BY 1, 2",
        id("'t'", "table_name"),
        id("routine_type", "routine_name"),
    )
}

pub fn columns(database: &str, object: &DbObject) -> String {
    format!(
        "SELECT column_name, column_type, IF(is_nullable = 'YES', 1, 0), IF(column_key = 'PRI', 1, 0),
            IF(extra LIKE '%auto_increment%', 1, 0)
         FROM information_schema.columns WHERE table_schema = {} AND table_name = {} ORDER BY ordinal_position",
        literal(database),
        literal(&object.name)
    )
}

/// The query and the result column that holds the source.
pub fn definition(database: &str, object: &DbObject) -> (String, usize) {
    let (kind, column) = match object.kind {
        ObjectKind::Procedure => ("PROCEDURE", 2),
        ObjectKind::ScalarFunction => ("FUNCTION", 2),
        _ => ("VIEW", 1),
    };
    let name = format!("{}.{}", Engine::MySql.quote(database), Engine::MySql.quote(&object.name));
    (format!("SHOW CREATE {kind} {name}"), column)
}

/// Turns the source into a script that can be edited and run again.
pub fn to_script(object: &DbObject, source: &str) -> String {
    let kind = match object.kind {
        ObjectKind::Procedure => "PROCEDURE",
        ObjectKind::ScalarFunction => "FUNCTION",
        _ => return format!("{};", source.replacen("CREATE ", "CREATE OR REPLACE ", 1)),
    };
    // Routines cannot be replaced in place.
    let name = Engine::MySql.quote(&object.name);
    format!("DROP {kind} IF EXISTS {name};\nDELIMITER $$\n{source}$$\nDELIMITER ;\n")
}
