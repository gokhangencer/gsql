//! Metadata queries for Oracle. They return the columns that `catalog` reads.
//!
//! A schema takes the place of a database, because a connection sees all of them.

use super::catalog::{DbObject, ObjectKind};

fn literal(text: &str) -> String {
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
                WHEN 'PACKAGE' THEN 'PK' WHEN 'SYNONYM' THEN 'SN' ELSE 'FN' END,
            object_id, 0
         FROM all_objects
         WHERE owner = {} AND object_type IN ('TABLE', 'VIEW', 'PROCEDURE', 'FUNCTION', 'PACKAGE', 'SYNONYM')
            AND object_name NOT LIKE 'BIN$%' AND secondary = 'N' AND subobject_name IS NULL
         ORDER BY object_name",
        literal(schema)
    )
}

pub fn columns(schema: &str, object: &DbObject) -> String {
    let (owner, name) = (literal(schema), literal(&object.name));
    format!(
        "SELECT c.column_name,
            c.data_type || CASE
                WHEN c.data_type IN ('VARCHAR2', 'NVARCHAR2', 'CHAR', 'NCHAR')
                    THEN '(' || c.char_length || CASE c.char_used WHEN 'C' THEN ' CHAR' END || ')'
                WHEN c.data_type = 'RAW' THEN '(' || c.data_length || ')'
                WHEN c.data_type = 'NUMBER' AND c.data_precision IS NOT NULL
                    THEN '(' || c.data_precision || CASE WHEN c.data_scale != 0 THEN ',' || c.data_scale END || ')'
                WHEN c.data_type = 'NUMBER' AND c.data_scale = 0 THEN '(38)' END,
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
    match object.kind {
        ObjectKind::Package => format!(
            "SELECT {} || CASE WHEN EXISTS (
                SELECT 1 FROM all_objects WHERE owner = {owner} AND object_name = {name} AND object_type = 'PACKAGE BODY'
             ) THEN CHR(10) || '/' || CHR(10) || {} END FROM DUAL",
            ddl("PACKAGE_SPEC"),
            ddl("PACKAGE_BODY")
        ),
        ObjectKind::Procedure => format!("SELECT {} FROM DUAL", ddl("PROCEDURE")),
        ObjectKind::View => format!("SELECT {} FROM DUAL", ddl("VIEW")),
        _ => format!("SELECT {} FROM DUAL", ddl("FUNCTION")),
    }
}

/// Turns the source into a script that can be edited and run again.
pub fn to_script(object: &DbObject, source: &str) -> String {
    let source = source.trim();
    if object.kind == ObjectKind::View { format!("{source};\n") } else { format!("{source}\n/\n") }
}
