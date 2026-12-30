//! Metadata queries for Oracle. They return the columns that `catalog` reads.
//!
//! A schema takes the place of a database, because a connection sees all of them.

use super::{
    catalog::{DbObject, ObjectKind},
    ddl::{Piece, Row, unavailable},
    engine::Engine,
};
use crate::complete;

pub(super) fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The schemas, with the current one first and those of Oracle itself last.
pub fn databases() -> String {
    "SELECT username FROM all_users
     ORDER BY CASE
        WHEN username = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') THEN 0
        WHEN username IN ('SYS', 'SYSTEM', 'ANONYMOUS', 'APPQOSSYS', 'AUDSYS', 'BAASSYS', 'CTXSYS', 'DBSFWUSER', 'DBSNMP',
            'DGPDB_INT', 'DIP', 'DVF', 'DVSYS', 'EXFSYS', 'GGSHAREDCAP', 'GGSYS', 'GSMADMIN_INTERNAL', 'GSMCATUSER', 'GSMROOTUSER',
            'GSMUSER', 'LBACSYS', 'MDDATA', 'MDSYS', 'OJVMSYS', 'OLAPSYS', 'ORACLE_OCM', 'ORDDATA', 'ORDPLUGINS',
            'ORDSYS', 'OUTLN', 'REMOTE_SCHEDULER_AGENT', 'SI_INFORMTN_SCHEMA', 'SYS$UMF', 'SYSBACKUP', 'SYSDG', 'SYSKM',
            'SYSMAN', 'SYSRAC', 'VECSYS', 'WMSYS', 'XDB', 'XS$NULL') THEN 2
        ELSE 1 END, username"
        .into()
}

/// A materialized view is also listed as a table, which is enough here.
pub fn objects(schema: &str) -> String {
    format!(
        "SELECT owner, object_name,
            CASE object_type WHEN 'TABLE' THEN 'U' WHEN 'VIEW' THEN 'V' WHEN 'PROCEDURE' THEN 'P'
                WHEN 'PACKAGE' THEN 'PK' WHEN 'SYNONYM' THEN 'SN' WHEN 'SEQUENCE' THEN 'SO' WHEN 'TYPE' THEN 'TY' ELSE 'FN' END,
            object_id, 0
         FROM all_objects
         WHERE owner = {} AND object_type IN ('TABLE', 'VIEW', 'PROCEDURE', 'FUNCTION', 'PACKAGE', 'SYNONYM', 'SEQUENCE', 'TYPE')
            AND object_name NOT LIKE 'BIN$%' AND object_name NOT LIKE 'ISEQ$$%' AND object_name NOT LIKE 'SYS!_PLSQL!_%' ESCAPE '!' AND secondary = 'N' AND subobject_name IS NULL
         ORDER BY object_name",
        literal(schema)
    )
}

/// The type of a row `c` of `all_tab_columns` as a declaration writes it.
pub const TYPE: &str = "c.data_type || CASE
                WHEN c.data_type IN ('VARCHAR2', 'NVARCHAR2', 'CHAR', 'NCHAR')
                    THEN '(' || c.char_length || CASE c.char_used WHEN 'C' THEN ' CHAR' END || ')'
                WHEN c.data_type = 'RAW' THEN '(' || c.data_length || ')'
                WHEN c.data_type = 'NUMBER' AND c.data_precision IS NOT NULL
                    THEN '(' || c.data_precision || CASE WHEN c.data_scale != 0 THEN ',' || c.data_scale END || ')'
                WHEN c.data_type = 'NUMBER' AND c.data_scale = 0 THEN '(38)' END";

pub fn columns(schema: &str, object: &DbObject) -> String {
    let (owner, name) = (literal(schema), literal(&object.name));
    format!(
        "SELECT c.column_name,
            {TYPE},
            CASE c.nullable WHEN 'Y' THEN 1 ELSE 0 END,
            CASE WHEN c.column_name IN (
                SELECT cc.column_name
                FROM all_constraints k JOIN all_cons_columns cc
                    ON cc.owner = k.owner AND cc.constraint_name = k.constraint_name
                WHERE k.owner = {owner} AND k.table_name = {name} AND k.constraint_type = 'P'
            ) THEN 1 ELSE 0 END
         FROM all_tab_columns c WHERE c.owner = {owner} AND c.table_name = {name} ORDER BY c.column_id"
    )
}

pub fn definition(schema: &str, object: &DbObject) -> String {
    let (owner, name) = (literal(schema), literal(&object.name));
    let ddl = |kind: &str| format!("DBMS_METADATA.GET_DDL('{kind}', {name}, {owner})");
    let with_body = |kind: &str| {
        format!(
            "SELECT {} || CASE WHEN EXISTS (
                SELECT 1 FROM all_objects WHERE owner = {owner} AND object_name = {name} AND object_type = '{kind} BODY'
             ) THEN CHR(10) || '/' || CHR(10) || {} END FROM DUAL",
            ddl(&format!("{kind}_SPEC")),
            ddl(&format!("{kind}_BODY"))
        )
    };
    let kind = match object.kind {
        ObjectKind::Package => return with_body("PACKAGE"),
        ObjectKind::Type => return with_body("TYPE"),
        ObjectKind::Table => "TABLE",
        ObjectKind::Procedure => "PROCEDURE",
        ObjectKind::View => "VIEW",
        ObjectKind::Synonym => "SYNONYM",
        ObjectKind::Sequence => "SEQUENCE",
        ObjectKind::TableFunction | ObjectKind::ScalarFunction => "FUNCTION",
    };
    format!("SELECT {} FROM DUAL", ddl(kind))
}

/// Turns the source into a script that can be edited and run again.
pub fn to_script(object: &DbObject, source: &str) -> String {
    let source = source.trim();
    if matches!(object.kind, ObjectKind::View | ObjectKind::Synonym | ObjectKind::Sequence) { format!("{source};\n") } else { format!("{source}\n/\n") }
}

/// Rows with a kind and a source: 1 the table, 2 an index, 3 a comment, 4 a foreign key, 5 a trigger.
/// The settings stay for later queries of the session, which they do not affect.
pub fn table_parts(schema: &str, object: &DbObject) -> String {
    let (owner, name) = (literal(schema), literal(&object.name));
    let ddl = |kind: &str, name: &str, owner: &str| format!("DBMS_METADATA.GET_DDL('{kind}', {name}, {owner})");
    let setting = |name: &str| {
        format!("DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, '{name}', FALSE);")
    };
    let table = literal(&Engine::Oracle.quote(schema)).trim_end_matches('\'').to_string()
        + "."
        + literal(&Engine::Oracle.quote(&object.name)).trim_start_matches('\'');
    format!(
        "BEGIN {} {} {} END;\n/\n
         SELECT 1, {}, NULL FROM DUAL
         UNION ALL
         SELECT 2, {}, i.index_name FROM all_indexes i
         WHERE i.table_owner = {owner} AND i.table_name = {name} AND i.index_type != 'LOB' AND NOT EXISTS (
            SELECT 1 FROM all_constraints k
            WHERE k.owner = i.table_owner AND k.table_name = i.table_name AND k.index_name = i.index_name)
         UNION ALL
         SELECT 3, TO_CLOB('COMMENT ON TABLE ' || {table} || ' IS ''' || REPLACE(comments, '''', '''''') || ''''), NULL
         FROM all_tab_comments WHERE owner = {owner} AND table_name = {name} AND comments IS NOT NULL
         UNION ALL
         SELECT 3, TO_CLOB('COMMENT ON COLUMN ' || {table} || '.\"' || column_name || '\" IS ''')
            || REPLACE(comments, '''', '''''') || '''', column_name
         FROM all_col_comments WHERE owner = {owner} AND table_name = {name} AND comments IS NOT NULL
         UNION ALL
         SELECT 4, {}, k.constraint_name FROM all_constraints k
         WHERE k.owner = {owner} AND k.table_name = {name} AND k.constraint_type = 'R'
         UNION ALL
         SELECT 5, {}, t.trigger_name FROM all_triggers t WHERE t.table_owner = {owner} AND t.table_name = {name}
         ORDER BY 1, 3",
        setting("STORAGE"),
        setting("SEGMENT_ATTRIBUTES"),
        setting("REF_CONSTRAINTS"),
        ddl("TABLE", &name, &owner),
        ddl("INDEX", "i.index_name", "i.owner"),
        ddl("REF_CONSTRAINT", "k.constraint_name", "k.owner"),
        ddl("TRIGGER", "t.trigger_name", "t.owner"),
    )
}

pub fn table(object: &DbObject, parts: &[Row]) -> Piece {
    let mut piece = Piece::default();
    for part in parts {
        let source = part.text(1).trim();
        match part.text(0) {
            "4" => piece.late += &format!("{source};\n"),
            // The source is followed by a statement that enables or disables the trigger.
            "5" => match source.rfind("ALTER TRIGGER") {
                Some(at) => piece.late += &format!("{}\n/\n{};\n", source[..at].trim_end(), &source[at..]),
                None => piece.late += &format!("{source}\n/\n"),
            },
            _ => piece.create += &format!("{source};\n"),
        }
    }
    if piece.create.is_empty() {
        piece.create = unavailable(&complete::ident(Engine::Oracle, &object.name));
    }
    piece
}

/// Queries for the kind, the name and the source of all objects but tables. A source can have several rows.
/// The text of a view is a LONG, which no expression can contain.
pub fn sources(schema: &str) -> [String; 4] {
    let owner = literal(schema);
    [
        format!(
            "SELECT type, name, text FROM all_source WHERE owner = {owner} AND type IN
                ('PROCEDURE', 'FUNCTION', 'PACKAGE', 'PACKAGE BODY', 'TYPE', 'TYPE BODY') ORDER BY name, type, line"
        ),
        format!("SELECT 'VIEW', view_name, text FROM all_views WHERE owner = {owner}"),
        format!(
            "SELECT 'SEQUENCE', sequence_name, 'INCREMENT BY ' || increment_by || ' MINVALUE ' || min_value || ' MAXVALUE '
                || max_value || ' CACHE ' || cache_size || CASE cycle_flag WHEN 'Y' THEN ' CYCLE' END
             FROM all_sequences WHERE sequence_owner = {owner}"
        ),
        format!(
            "SELECT 'SYNONYM', synonym_name, 'FOR ' || table_owner || '.' || table_name || NVL2(db_link, '@' || db_link, '')
             FROM all_synonyms WHERE owner = {owner}"
        ),
    ]
}

pub fn parameters(schema: &str, object: &DbObject) -> String {
    format!(
        "SELECT argument_name, data_type, CASE in_out WHEN 'IN' THEN 0 ELSE 1 END FROM all_arguments
         WHERE owner = {} AND object_name = {} AND package_name IS NULL AND position > 0 AND data_level = 0
            AND argument_name IS NOT NULL
         ORDER BY position",
        literal(schema),
        literal(&object.name)
    )
}
