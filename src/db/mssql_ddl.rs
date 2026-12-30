//! `CREATE` scripts for SQL Server, put together from its catalog views.

use super::{
    catalog::{Catalog, DbObject, ObjectKind},
    ddl::{Piece, Row, quote_text, script_name, unavailable},
    engine::Engine,
    mssql_catalog::{PREFIX, quote, type_name},
};
use crate::complete;

const ENGINE: Engine = Engine::SqlServer;

fn ident(name: &str) -> String {
    complete::ident(ENGINE, name)
}

fn text(value: &str) -> String {
    format!("N{}", quote_text(value))
}

fn columns(database: &str, ids: &str) -> String {
    let db = quote(database);
    format!(
        "{PREFIX}SELECT c.object_id, c.name, {ty}, c.is_nullable,
            CASE WHEN c.collation_name <> CONVERT(sysname, DATABASEPROPERTYEX({db_text}, 'Collation')) THEN c.collation_name END,
            CONVERT(varchar(40), i.seed_value), CONVERT(varchar(40), i.increment_value),
            CASE WHEN d.is_system_named = 0 THEN d.name END, d.definition, cc.definition, cc.is_persisted,
            c.is_rowguidcol, c.is_sparse, CASE WHEN cc.is_persisted = 1 THEN c.is_nullable ELSE 1 END
         FROM {db}.sys.columns AS c
         JOIN {db}.sys.types AS t ON t.user_type_id = c.user_type_id
         JOIN {db}.sys.schemas AS ts ON ts.schema_id = t.schema_id
         LEFT JOIN {db}.sys.identity_columns AS i ON i.object_id = c.object_id AND i.column_id = c.column_id
         LEFT JOIN {db}.sys.default_constraints AS d ON d.parent_object_id = c.object_id AND d.parent_column_id = c.column_id
         LEFT JOIN {db}.sys.computed_columns AS cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id
         WHERE c.object_id IN ({ids}) ORDER BY c.object_id, c.column_id",
        ty = type_name("c"),
        db_text = text(database),
    )
}

fn column(row: &Row) -> String {
    let mut out = ident(row.text(1));
    if let Some(computed) = row.get(9) {
        out += &format!(" AS {computed}");
        if row.is(10) {
            out += if row.is(13) { " PERSISTED" } else { " PERSISTED NOT NULL" };
        }
        return out;
    }
    out += &format!(" {}", row.text(2));
    if let Some(collation) = row.get(4) {
        out += &format!(" COLLATE {collation}");
    }
    if row.is(12) {
        out += " SPARSE";
    }
    if let Some(seed) = row.get(5) {
        out += &format!(" IDENTITY({seed},{})", row.text(6));
    }
    out += if row.is(3) { " NULL" } else { " NOT NULL" };
    if row.is(11) {
        out += " ROWGUIDCOL";
    }
    if let Some(default) = row.get(8) {
        if let Some(name) = row.get(7) {
            out += &format!(" CONSTRAINT {}", ident(name));
        }
        out += &format!(" DEFAULT {default}");
    }
    out
}

fn indexes(database: &str, ids: &str) -> String {
    let db = quote(database);
    format!(
        "{PREFIX}SELECT i.object_id, i.index_id, i.name, i.is_primary_key, i.is_unique, i.is_unique_constraint, i.type,
            i.filter_definition, c.name, ic.is_descending_key, ic.is_included_column, ISNULL(k.is_system_named, 0)
         FROM {db}.sys.indexes AS i
         LEFT JOIN {db}.sys.index_columns AS ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
         LEFT JOIN {db}.sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
         LEFT JOIN {db}.sys.key_constraints AS k ON k.parent_object_id = i.object_id AND k.unique_index_id = i.index_id
         WHERE i.object_id IN ({ids}) AND i.type > 0 AND i.is_hypothetical = 0
         ORDER BY i.object_id, i.is_primary_key DESC, i.is_unique_constraint DESC, i.index_id,
            ic.is_included_column, ic.key_ordinal, ic.index_column_id"
    )
}

/// The constraints among the indexes, and statements for the others.
fn read_indexes(rows: &[Row], table: &str) -> (Vec<String>, String) {
    let (mut constraints, mut others) = (Vec::new(), String::new());
    for index in rows.chunk_by(|a, b| a.text(1) == b.text(1)) {
        let first = &index[0];
        let name = ident(first.text(2));
        let list = |included: bool| {
            let columns = index.iter().filter(|r| r.is(10) == included && r.get(8).is_some());
            let columns = columns.map(|r| format!("{}{}", ident(r.text(8)), if r.is(9) { " DESC" } else { "" }));
            columns.collect::<Vec<_>>().join(", ")
        };
        let clustered = if first.text(6) == "1" { "CLUSTERED" } else { "NONCLUSTERED" };
        if first.is(3) || first.is(5) {
            let named = if first.is(11) { String::new() } else { format!("CONSTRAINT {name} ") };
            let kind = if first.is(3) { "PRIMARY KEY" } else { "UNIQUE" };
            constraints.push(format!("{named}{kind} {clustered} ({})", list(false)));
            continue;
        }
        let filter = first.get(7).map(|f| format!("\nWHERE {f}")).unwrap_or_default();
        others += &match first.text(6) {
            "1" | "2" => {
                let unique = if first.is(4) { "UNIQUE " } else { "" };
                let included = list(true);
                let include = if included.is_empty() { String::new() } else { format!("\nINCLUDE ({included})") };
                format!("CREATE {unique}{clustered} INDEX {name} ON {table} ({}){include}{filter};\n", list(false))
            }
            "5" => format!("CREATE CLUSTERED COLUMNSTORE INDEX {name} ON {table};\n"),
            "6" => format!("CREATE NONCLUSTERED COLUMNSTORE INDEX {name} ON {table} ({}){filter};\n", list(true)),
            _ => format!("-- Not scripted: index {name}, whose kind is not supported.\n"),
        };
    }
    (constraints, others)
}

fn checks(database: &str, ids: &str) -> String {
    let db = quote(database);
    format!(
        "{PREFIX}SELECT parent_object_id, CASE WHEN is_system_named = 0 THEN name END, definition, is_disabled, name
         FROM {db}.sys.check_constraints WHERE parent_object_id IN ({ids}) ORDER BY parent_object_id, object_id"
    )
}

fn foreign_keys(database: &str, ids: &str) -> String {
    let db = quote(database);
    format!(
        "{PREFIX}SELECT f.parent_object_id, f.name, rs.name, rt.name, c.name, rc.name,
            REPLACE(f.delete_referential_action_desc, '_', ' '), REPLACE(f.update_referential_action_desc, '_', ' '),
            f.is_disabled, f.is_not_trusted
         FROM {db}.sys.foreign_keys AS f
         JOIN {db}.sys.objects AS rt ON rt.object_id = f.referenced_object_id
         JOIN {db}.sys.schemas AS rs ON rs.schema_id = rt.schema_id
         JOIN {db}.sys.foreign_key_columns AS fc ON fc.constraint_object_id = f.object_id
         JOIN {db}.sys.columns AS c ON c.object_id = fc.parent_object_id AND c.column_id = fc.parent_column_id
         JOIN {db}.sys.columns AS rc ON rc.object_id = fc.referenced_object_id AND rc.column_id = fc.referenced_column_id
         WHERE f.parent_object_id IN ({ids}) ORDER BY f.parent_object_id, f.object_id, fc.constraint_column_id"
    )
}

fn foreign_key(rows: &[Row], table: &str) -> String {
    let first = &rows[0];
    let name = ident(first.text(1));
    let list = |column: usize| rows.iter().map(|r| ident(r.text(column))).collect::<Vec<_>>().join(", ");
    let action = |event: &str, action: &str| {
        if action == "NO ACTION" { String::new() } else { format!(" ON {event} {action}") }
    };
    let check = if first.is(9) { " WITH NOCHECK" } else { "" };
    let mut out = format!(
        "ALTER TABLE {table}{check} ADD CONSTRAINT {name} FOREIGN KEY ({})\n    REFERENCES {}.{} ({}){}{};\n",
        list(4),
        ident(first.text(2)),
        ident(first.text(3)),
        list(5),
        action("DELETE", first.text(6)),
        action("UPDATE", first.text(7)),
    );
    if first.is(8) {
        out += &format!("ALTER TABLE {table} NOCHECK CONSTRAINT {name};\n");
    }
    out
}

/// Sources of triggers by table, or of modules by their own id.
fn modules(database: &str, ids: &str, triggers: bool) -> String {
    let db = quote(database);
    let (id, join) = if triggers {
        ("t.parent_id", format!("JOIN {db}.sys.triggers AS t ON t.object_id = m.object_id"))
    } else {
        ("m.object_id", String::new())
    };
    let (name, disabled) = if triggers { ("t.name", "t.is_disabled") } else { ("NULL", "0") };
    format!(
        "{PREFIX}SELECT {id}, m.definition, m.uses_ansi_nulls, m.uses_quoted_identifier, {name}, {disabled}
         FROM {db}.sys.sql_modules AS m {join} WHERE {id} IN ({ids}) ORDER BY 1, 5"
    )
}

/// A source as a batch of its own, with the settings it was created with.
fn module(row: &Row, name: &str) -> String {
    let Some(source) = row.get(1) else { return unavailable(name) };
    let settings = [("ANSI_NULLS", row.is(2)), ("QUOTED_IDENTIFIER", row.is(3))];
    let set = |value: &str| -> String {
        settings.iter().filter(|(_, on)| !on).map(|(setting, _)| format!("SET {setting} {value};\nGO\n")).collect()
    };
    format!("{}{}\nGO\n{}", set("OFF"), source.trim(), set("ON"))
}

fn descriptions(database: &str, ids: &str) -> String {
    let db = quote(database);
    format!(
        "{PREFIX}SELECT p.major_id, c.name, CONVERT(nvarchar(4000), p.value)
         FROM {db}.sys.extended_properties AS p
         LEFT JOIN {db}.sys.columns AS c ON c.object_id = p.major_id AND c.column_id = p.minor_id
         WHERE p.class = 1 AND p.name = 'MS_Description' AND p.major_id IN ({ids}) AND (p.minor_id = 0 OR c.name IS NOT NULL)
         ORDER BY p.major_id, p.minor_id"
    )
}

/// Calls one of the `sp_...extendedproperty` procedures for a description. `value` is `None` to drop it.
pub(super) fn describe(action: &str, schema: &str, kind: &str, object: &str, column: Option<&str>, value: Option<&str>) -> String {
    let value = value.map(|v| format!(", @value = {}", text(v))).unwrap_or_default();
    let column = column
        .map(|c| format!(",\n    @level2type = N'COLUMN', @level2name = {}", text(c)))
        .unwrap_or_default();
    format!(
        "EXEC sys.sp_{action}extendedproperty @name = N'MS_Description'{value},\n    \
         @level0type = N'SCHEMA', @level0name = {}, @level1type = N'{kind}', @level1name = {}{column};\n",
        text(schema),
        text(object)
    )
}

fn types(database: &str, ids: &str) -> String {
    let db = quote(database);
    let alias = type_name("a").replace("t.", "b.").replace("ts.", "bs.");
    format!(
        "{PREFIX}SELECT -a.user_type_id, CASE WHEN a.is_table_type = 0 THEN {alias} END, a.is_nullable, tt.type_table_object_id
         FROM {db}.sys.types AS a
         LEFT JOIN {db}.sys.types AS b ON b.user_type_id = a.system_type_id
         LEFT JOIN {db}.sys.schemas AS bs ON bs.schema_id = b.schema_id
         LEFT JOIN {db}.sys.table_types AS tt ON tt.user_type_id = a.user_type_id
         WHERE -a.user_type_id IN ({ids})"
    )
}

fn sequences(database: &str, ids: &str) -> String {
    let db = quote(database);
    let number = |c: &str| format!("CONVERT(varchar(40), c.{c})");
    format!(
        "{PREFIX}SELECT c.object_id, {}, {}, {}, {}, {}, c.is_cycling, c.is_cached, c.cache_size
         FROM {db}.sys.sequences AS c
         JOIN {db}.sys.types AS t ON t.user_type_id = c.user_type_id
         JOIN {db}.sys.schemas AS ts ON ts.schema_id = t.schema_id
         WHERE c.object_id IN ({ids})",
        type_name("c").replace("c.max_length", "0"),
        number("start_value"),
        number("increment"),
        number("minimum_value"),
        number("maximum_value"),
    )
}

pub(super) fn parameters(database: &str, id: i64) -> String {
    let db = quote(database);
    format!(
        "{PREFIX}SELECT c.name, {}, c.is_output
         FROM {db}.sys.parameters AS c
         JOIN {db}.sys.types AS t ON t.user_type_id = c.user_type_id
         JOIN {db}.sys.schemas AS ts ON ts.schema_id = t.schema_id
         WHERE c.object_id = {id} AND c.parameter_id > 0 ORDER BY c.parameter_id",
        type_name("c")
    )
}

pub(super) async fn pieces(catalog: &Catalog, database: &str, objects: &[DbObject]) -> Result<Vec<Piece>, String> {
    use ObjectKind::*;
    let ids = |kinds: &[ObjectKind]| -> Vec<i64> {
        objects.iter().filter(|o| kinds.contains(&o.kind)).map(|o| o.id).collect()
    };
    let load = async |ids: Vec<i64>, sql: &dyn Fn(&str) -> String| catalog.by_id(database, &ids, sql).await;

    let sources = load(ids(&[View, Procedure, TableFunction, ScalarFunction]), &|ids| modules(database, ids, false)).await?;
    let types = load(ids(&[Type]), &|ids| types(database, ids)).await?;
    let sequences = load(ids(&[Sequence]), &|ids| sequences(database, ids)).await?;
    let synonyms = load(ids(&[Synonym]), &|ids| {
        format!("{PREFIX}SELECT object_id, base_object_name FROM {}.sys.synonyms WHERE object_id IN ({ids})", quote(database))
    })
    .await?;
    let described = ids(&[Table, View, Procedure, TableFunction, ScalarFunction]);
    let descriptions = load(described, &|ids| descriptions(database, ids)).await?;
    let foreign_keys = load(ids(&[Table]), &|ids| foreign_keys(database, ids)).await?;
    let triggers = load(ids(&[Table, View]), &|ids| modules(database, ids, true)).await?;
    // The columns of a table type belong to a hidden table.
    let hidden = |rows: &Vec<Row>| rows[0].text(3).parse::<i64>().ok();
    let mut tables = ids(&[Table]);
    tables.extend(types.values().filter_map(hidden));
    let columns = load(tables.clone(), &|ids| columns(database, ids)).await?;
    let checks = load(tables.clone(), &|ids| checks(database, ids)).await?;
    tables.extend(ids(&[View]));
    let indexes = load(tables, &|ids| indexes(database, ids)).await?;

    let none = Vec::new();
    let body = |id: i64, name: &str| {
        let mut lines: Vec<String> = columns.get(&id).unwrap_or(&none).iter().map(column).collect();
        let (constraints, others) = read_indexes(indexes.get(&id).unwrap_or(&none), name);
        lines.extend(constraints);
        for check in checks.get(&id).unwrap_or(&none) {
            let named = check.get(1).map(|n| format!("CONSTRAINT {} ", ident(n))).unwrap_or_default();
            lines.push(format!("{named}CHECK {}", check.text(2)));
        }
        (lines.join(",\n    "), others)
    };
    let make = |object: &DbObject| {
        let name = script_name(ENGINE, object);
        let mut piece = Piece::default();
        let level = match object.kind {
            Table => {
                if !columns.contains_key(&object.id) {
                    piece.create = unavailable(&name);
                    return piece;
                }
                let (lines, others) = body(object.id, &name);
                piece.create = format!("CREATE TABLE {name} (\n    {lines}\n);\nGO\n");
                for check in checks.get(&object.id).unwrap_or(&none).iter().filter(|c| c.is(3)) {
                    piece.create += &format!("ALTER TABLE {name} NOCHECK CONSTRAINT {};\n", ident(check.text(4)));
                }
                if !others.is_empty() {
                    piece.create += &format!("{others}GO\n");
                }
                for key in foreign_keys.get(&object.id).unwrap_or(&none).chunk_by(|a, b| a.text(1) == b.text(1)) {
                    piece.late += &format!("{}GO\n", foreign_key(key, &name));
                    let key = ident(key[0].text(1));
                    let full = text(&format!("{}.{key}", ident(&object.schema)));
                    piece.release += &format!("IF OBJECT_ID({full}) IS NOT NULL ALTER TABLE {name} DROP CONSTRAINT {key};\n");
                }
                "TABLE"
            }
            Type => {
                let Some(row) = types.get(&object.id).map(|rows| &rows[0]) else {
                    piece.create = unavailable(&name);
                    return piece;
                };
                piece.create = match row.text(3).parse() {
                    Ok(hidden) => format!("CREATE TYPE {name} AS TABLE (\n    {}\n);\nGO\n", body(hidden, &name).0),
                    Err(_) => format!("CREATE TYPE {name} FROM {}{};\nGO\n", row.text(1), if row.is(2) { "" } else { " NOT NULL" }),
                };
                return piece;
            }
            Sequence => {
                piece.create = match sequences.get(&object.id).map(|rows| &rows[0]) {
                    Some(r) => format!(
                        "CREATE SEQUENCE {name} AS {}\n    START WITH {} INCREMENT BY {}\n    MINVALUE {} MAXVALUE {}{}{};\nGO\n",
                        r.text(1),
                        r.text(2),
                        r.text(3),
                        r.text(4),
                        r.text(5),
                        if r.is(6) { " CYCLE" } else { "" },
                        match r.get(8) {
                            Some(size) => format!(" CACHE {size}"),
                            None if r.is(7) => String::new(),
                            None => " NO CACHE".into(),
                        }
                    ),
                    None => unavailable(&name),
                };
                return piece;
            }
            Synonym => {
                piece.create = match synonyms.get(&object.id) {
                    Some(rows) => format!("CREATE SYNONYM {name} FOR {};\nGO\n", rows[0].text(1)),
                    None => unavailable(&name),
                };
                return piece;
            }
            View | Procedure | TableFunction | ScalarFunction | Package => {
                piece.create = match sources.get(&object.id) {
                    Some(rows) => module(&rows[0], &name),
                    None => unavailable(&name),
                };
                if object.kind == View {
                    let (_, others) = read_indexes(indexes.get(&object.id).unwrap_or(&none), &name);
                    if !others.is_empty() {
                        piece.create += &format!("{others}GO\n");
                    }
                }
                match object.kind {
                    View => "VIEW",
                    Procedure => "PROCEDURE",
                    _ => "FUNCTION",
                }
            }
        };
        for trigger in triggers.get(&object.id).unwrap_or(&none) {
            let full = format!("{}.{}", ident(&object.schema), ident(trigger.text(4)));
            piece.late += &module(trigger, &full);
            if trigger.is(5) {
                piece.late += &format!("DISABLE TRIGGER {full} ON {name};\nGO\n");
            }
        }
        let described = descriptions.get(&object.id).unwrap_or(&none);
        for d in described {
            piece.create += &describe("add", &object.schema, level, &object.name, d.get(1), Some(d.text(2)));
        }
        if !described.is_empty() {
            piece.create += "GO\n";
        }
        piece
    };
    Ok(objects.iter().map(make).collect())
}
