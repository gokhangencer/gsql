//! Metadata queries for PostgreSQL. They return the columns that `catalog` reads.

use super::catalog::{DbObject, ObjectKind};

pub fn databases() -> String {
    "SELECT datname FROM pg_database
     WHERE datallowconn AND NOT datistemplate AND has_database_privilege(oid, 'CONNECT')
     ORDER BY datname = 'postgres', datname"
        .into()
}

/// Aggregates are left out: they have no source to show and rarely matter. So are sequences that belong to a column.
/// What an extension brought along counts as part of the system.
pub fn objects() -> String {
    let extension = |class: &str, id: &str| {
        format!(
            "EXISTS (SELECT 1 FROM pg_catalog.pg_depend AS d
                WHERE d.classid = 'pg_catalog.{class}'::regclass AND d.objid = {id} AND d.deptype = 'e')"
        )
    };
    format!(
        "SELECT n.nspname, c.relname, CASE WHEN c.relkind IN ('v', 'm') THEN 'V' WHEN c.relkind = 'S' THEN 'SO' ELSE 'U' END,
            c.oid::int8, CASE WHEN n.nspname IN ('pg_catalog', 'information_schema') OR {} THEN 1 ELSE 0 END
         FROM pg_catalog.pg_class AS c JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm', 'S') AND n.nspname !~ '^pg_(toast|temp)'
            AND NOT (c.relkind = 'S' AND EXISTS (SELECT 1 FROM pg_catalog.pg_depend AS d
                WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = c.oid AND d.deptype IN ('a', 'i')))
         UNION ALL
         SELECT n.nspname, p.proname,
            CASE WHEN p.prokind = 'p' THEN 'P' WHEN p.proretset THEN 'TF' ELSE 'FN' END, p.oid::int8,
            CASE WHEN {} THEN 1 ELSE 0 END
         FROM pg_catalog.pg_proc AS p JOIN pg_catalog.pg_namespace AS n ON n.oid = p.pronamespace
         WHERE p.prokind IN ('f', 'p', 'w') AND n.nspname NOT IN ('pg_catalog', 'information_schema')
            AND n.nspname !~ '^pg_(toast|temp)'
         UNION ALL
         SELECT n.nspname, t.typname, 'TY', -t.oid::int8, CASE WHEN {} THEN 1 ELSE 0 END
         FROM pg_catalog.pg_type AS t JOIN pg_catalog.pg_namespace AS n ON n.oid = t.typnamespace
         LEFT JOIN pg_catalog.pg_class AS c ON c.oid = t.typrelid
         WHERE (t.typtype IN ('e', 'd') OR c.relkind = 'c') AND n.nspname NOT IN ('pg_catalog', 'information_schema')
            AND n.nspname !~ '^pg_(toast|temp)'
         ORDER BY 1, 2",
        extension("pg_class", "c.oid"),
        extension("pg_proc", "p.oid"),
        extension("pg_type", "t.oid"),
    )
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
