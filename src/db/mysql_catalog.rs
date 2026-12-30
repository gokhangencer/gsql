//! Metadata queries for MySQL and MariaDB. They return the columns that `catalog` reads.

use super::{
    catalog::{DbObject, ObjectKind},
    engine::Engine,
};

/// Written as hex, because the meaning of a backslash in a string depends on the server's settings.
pub(super) fn literal(text: &str) -> String {
    let mut out = String::from("_utf8mb4 ");
    super::push_hex(&mut out, text.as_bytes());
    if text.is_empty() { "''".into() } else { out }
}

/// The default of a row `c` of `information_schema.columns` as SQL writes it. MySQL gives a constant as plain text and an
/// expression with escaped quotes, MariaDB both as SQL.
pub const DEFAULT: &str = "CASE WHEN c.column_default IS NULL THEN NULL
                WHEN VERSION() LIKE '%MariaDB%' THEN NULLIF(c.column_default, 'NULL')
                WHEN c.column_default LIKE 'CURRENT_TIMESTAMP%' AND c.data_type IN ('timestamp', 'datetime') THEN c.column_default
                WHEN c.extra LIKE '%DEFAULT_GENERATED%' THEN CONCAT('(', REPLACE(c.column_default, CONCAT(CHAR(92), ''''), ''''), ')')
                WHEN c.data_type = 'bit' OR c.numeric_precision IS NOT NULL THEN c.column_default
                ELSE QUOTE(c.column_default) END";

/// Other attributes of the same row, whose table is `t`.
pub const EXTRA: &str = "CONCAT_WS(' ',
                IF(c.collation_name <> t.table_collation, CONCAT('COLLATE ', c.collation_name), NULL),
                IF(c.extra LIKE '%on update%', SUBSTRING(c.extra, LOCATE('on update', LOWER(c.extra))), NULL),
                IF(c.extra LIKE '%INVISIBLE%', 'INVISIBLE', NULL))";

/// Returns a row where the server knows check constraints.
pub const HAS_CHECKS: &str = "SELECT 1 FROM information_schema.tables
     WHERE table_schema = 'information_schema' AND table_name = 'CHECK_CONSTRAINTS'";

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
    format!("DROP {kind} IF EXISTS {name};\n{}", delimited(source))
}

/// Without the database in front of the names, so that the script also runs in another one. MySQL leaves it out where
/// it is the current database.
pub fn show_create(database: &str, object: &DbObject) -> (String, usize) {
    let (sql, column) = if object.kind == ObjectKind::Table {
        (format!("SHOW CREATE TABLE {}", Engine::MySql.quote(&object.name)), 1)
    } else {
        let (sql, column) = definition(database, object);
        (sql.replacen(&format!("{}.", Engine::MySql.quote(database)), "", 1), column)
    };
    (format!("USE {}; {sql}", Engine::MySql.quote(database)), column)
}

/// Table and name of each trigger.
pub fn triggers(database: &str) -> String {
    format!(
        "SELECT event_object_table, trigger_name FROM information_schema.triggers WHERE trigger_schema = {}
         ORDER BY event_object_table, action_timing, event_manipulation, action_order",
        literal(database)
    )
}

pub fn show_trigger(database: &str, name: &str) -> String {
    format!("USE {}; SHOW CREATE TRIGGER {}", Engine::MySql.quote(database), Engine::MySql.quote(name))
}

/// A source that contains semicolons.
pub fn delimited(source: &str) -> String {
    format!("DELIMITER $$\n{source}$$\nDELIMITER ;\n")
}

pub fn to_create(object: &DbObject, source: &str) -> String {
    match object.kind {
        ObjectKind::Table | ObjectKind::View => format!("{source};\n"),
        _ => delimited(source),
    }
}

pub fn parameters(database: &str, object: &DbObject) -> String {
    format!(
        "SELECT parameter_name, dtd_identifier, IF(parameter_mode IN ('OUT', 'INOUT'), 1, 0)
         FROM information_schema.parameters
         WHERE specific_schema = {} AND specific_name = {} AND ordinal_position > 0 AND routine_type = '{}'
         ORDER BY ordinal_position",
        literal(database),
        literal(&object.name),
        if object.kind == ObjectKind::Procedure { "PROCEDURE" } else { "FUNCTION" }
    )
}
