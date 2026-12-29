//! Metadata queries for PostgreSQL. They return the columns that `catalog` reads.

use super::catalog::{DbObject, ObjectKind};

pub fn databases() -> String {
    "SELECT datname FROM pg_database
     WHERE datallowconn AND NOT datistemplate AND has_database_privilege(oid, 'CONNECT')
     ORDER BY datname = 'postgres', datname"
        .into()
}

/// Aggregates are left out: they have no source to show and rarely matter.
pub fn objects() -> String {
    "SELECT n.nspname, c.relname, CASE WHEN c.relkind IN ('v', 'm') THEN 'V' ELSE 'U' END, c.oid,
        CASE WHEN n.nspname IN ('pg_catalog', 'information_schema') THEN 1 ELSE 0 END
     FROM pg_catalog.pg_class AS c JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
     WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm') AND n.nspname !~ '^pg_(toast|temp)'
     UNION ALL
     SELECT n.nspname, p.proname,
        CASE WHEN p.prokind = 'p' THEN 'P' WHEN p.proretset THEN 'TF' ELSE 'FN' END, p.oid, 0
     FROM pg_catalog.pg_proc AS p JOIN pg_catalog.pg_namespace AS n ON n.oid = p.pronamespace
     WHERE p.prokind IN ('f', 'p', 'w') AND n.nspname NOT IN ('pg_catalog', 'information_schema')
        AND n.nspname !~ '^pg_(toast|temp)'
     ORDER BY 1, 2"
        .into()
}

pub fn columns(object: &DbObject) -> String {
    format!(
        "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod),
            CASE WHEN a.attnotnull THEN 0 ELSE 1 END,
            CASE WHEN EXISTS (
                SELECT 1 FROM pg_catalog.pg_index AS i
                WHERE i.indrelid = a.attrelid AND i.indisprimary AND a.attnum = ANY (i.indkey)
            ) THEN 1 ELSE 0 END,
            CASE WHEN a.attidentity <> '' OR EXISTS (
                SELECT 1 FROM pg_catalog.pg_attrdef AS d
                WHERE d.adrelid = a.attrelid AND d.adnum = a.attnum
                    AND pg_catalog.pg_get_expr(d.adbin, d.adrelid) LIKE 'nextval(%'
            ) THEN 1 ELSE 0 END
         FROM pg_catalog.pg_attribute AS a
         WHERE a.attrelid = {} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
        object.id
    )
}

pub fn definition(object: &DbObject) -> String {
    let id = object.id;
    if object.kind == ObjectKind::View {
        format!(
            "SELECT CASE relkind WHEN 'm' THEN 'CREATE MATERIALIZED VIEW ' ELSE 'CREATE OR REPLACE VIEW ' END
                || pg_catalog.quote_ident(nspname) || '.' || pg_catalog.quote_ident(relname) || E' AS\\n'
                || pg_catalog.pg_get_viewdef(c.oid, true)
             FROM pg_catalog.pg_class AS c JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
             WHERE c.oid = {id}"
        )
    } else {
        format!("SELECT pg_catalog.pg_get_functiondef({id})")
    }
}
