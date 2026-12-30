//! The structure of a table as the designer edits it, and the scripts that create or change the table accordingly.

use super::{
    catalog::{Catalog, DbObject},
    ddl::{quote_text, rows},
    engine::Engine,
    mssql_catalog::{self, type_name},
    mssql_ddl::describe,
    mysql_catalog, oracle_catalog,
};
use crate::complete;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnDesign {
    /// The name in the database. `None` for a new column.
    pub original: Option<String>,
    pub name: String,
    pub ty: String,
    pub nullable: bool,
    /// Position in the primary key, counted from 1.
    pub key: Option<u32>,
    /// Sorted downwards in the key, which only SQL Server knows.
    pub key_descending: bool,
    /// The server numbers new rows.
    pub automatic: bool,
    /// An expression as SQL writes it; empty for none.
    pub default: String,
    pub comment: String,
    /// Calculated by the server. It can be removed but not changed.
    pub computed: bool,
    /// Attributes that the designer does not show, which a changed column has to repeat.
    pub extra: String,
    /// The default is an object with this name in SQL Server.
    pub default_name: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableDesign {
    /// Empty where the current database or schema is meant.
    pub schema: String,
    pub name: String,
    pub columns: Vec<ColumnDesign>,
    /// The constraint with the primary key; empty when there is none or it needs no name.
    pub key_name: String,
    /// Only SQL Server knows other ones.
    pub key_clustered: bool,
}

impl TableDesign {
    fn key(&self) -> Vec<&ColumnDesign> {
        let mut key: Vec<_> = self.columns.iter().filter(|c| c.key.is_some()).collect();
        key.sort_by_key(|c| c.key);
        key
    }

    fn full_name(&self, engine: Engine) -> String {
        let name = complete::ident(engine, &self.name);
        if self.schema.is_empty() { name } else { format!("{}.{name}", complete::ident(engine, &self.schema)) }
    }

    /// Why no script can be written yet.
    fn problem(&self) -> Option<String> {
        if self.name.trim().is_empty() {
            return Some("The table needs a name.".into());
        }
        if self.columns.is_empty() {
            return Some("The table needs a column.".into());
        }
        for (ix, c) in self.columns.iter().enumerate() {
            if c.name.trim().is_empty() {
                return Some(format!("Column {} needs a name.", ix + 1));
            }
            if c.ty.trim().is_empty() && !c.computed {
                return Some(format!("{} needs a type.", c.name));
            }
            if self.columns[..ix].iter().any(|other| other.name.eq_ignore_ascii_case(&c.name)) {
                return Some(format!("There are two columns named {}.", c.name));
            }
        }
        None
    }
}

impl Catalog {
    pub async fn design(&self, database: &str, object: &DbObject) -> Result<TableDesign, String> {
        let engine = self.engine;
        let sql = match engine {
            Engine::SqlServer => read_mssql(database, object.id),
            Engine::Postgres => read_postgres(object.id),
            Engine::MySql => read_mysql(database, object),
            Engine::Oracle => read_oracle(database, object),
        };
        let rows = rows(&self.fetch(Some(database), sql).await?);
        let Some(first) = rows.first() else { return Err("The table no longer exists.".into()) };
        let column = |r: &super::ddl::Row| {
            let (mut default, mut automatic) = (r.text(5).trim().to_string(), r.is(4));
            if engine == Engine::Oracle && default.contains("ISEQ$$") {
                (default, automatic) = (String::new(), true);
            }
            ColumnDesign {
                original: Some(r.text(0).into()),
                name: r.text(0).into(),
                ty: r.text(1).into(),
                nullable: r.is(2),
                key: r.get(3).and_then(|k| k.parse().ok()),
                key_descending: r.is(12),
                automatic,
                default,
                comment: r.text(6).into(),
                computed: r.is(7),
                extra: r.text(8).trim().into(),
                default_name: r.get(9).map(str::to_string),
            }
        };
        Ok(TableDesign {
            schema: if engine.schema_is_database() { String::new() } else { object.schema.to_string() },
            name: object.name.to_string(),
            columns: rows.iter().map(column).collect(),
            key_name: first.text(10).into(),
            key_clustered: engine == Engine::SqlServer && first.text(11) != "2",
        })
    }
}

fn read_mssql(database: &str, id: i64) -> String {
    let db = mssql_catalog::quote(database);
    format!(
        "{}SELECT c.name, {}, c.is_nullable, ic.key_ordinal, c.is_identity, d.definition,
            CONVERT(nvarchar(4000), p.value), c.is_computed,
            CASE WHEN c.collation_name <> CONVERT(sysname, DATABASEPROPERTYEX(N{}, 'Collation'))
                THEN 'COLLATE ' + c.collation_name END,
            d.name, k.name, k.type, ic.is_descending_key
         FROM {db}.sys.columns AS c
         JOIN {db}.sys.types AS t ON t.user_type_id = c.user_type_id
         JOIN {db}.sys.schemas AS ts ON ts.schema_id = t.schema_id
         LEFT JOIN {db}.sys.indexes AS k ON k.object_id = c.object_id AND k.is_primary_key = 1
         LEFT JOIN {db}.sys.index_columns AS ic
            ON ic.object_id = c.object_id AND ic.index_id = k.index_id AND ic.column_id = c.column_id
         LEFT JOIN {db}.sys.default_constraints AS d ON d.object_id = c.default_object_id
         LEFT JOIN {db}.sys.extended_properties AS p
            ON p.class = 1 AND p.major_id = c.object_id AND p.minor_id = c.column_id AND p.name = 'MS_Description'
         WHERE c.object_id = {id} ORDER BY c.column_id",
        mssql_catalog::PREFIX,
        type_name("c"),
        quote_text(database),
    )
}

fn read_postgres(id: i64) -> String {
    format!(
        "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), CASE WHEN a.attnotnull THEN 0 ELSE 1 END,
            array_position(k.conkey, a.attnum), CASE WHEN a.attidentity <> '' THEN 1 ELSE 0 END,
            pg_catalog.pg_get_expr(d.adbin, d.adrelid), pg_catalog.col_description(a.attrelid, a.attnum),
            CASE WHEN coalesce(pg_catalog.row_to_json(a)->>'attgenerated', '') <> '' THEN 1 ELSE 0 END, NULL, NULL, k.conname
         FROM pg_catalog.pg_attribute AS a
         LEFT JOIN pg_catalog.pg_attrdef AS d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
         LEFT JOIN pg_catalog.pg_constraint AS k ON k.conrelid = a.attrelid AND k.contype = 'p'
         WHERE a.attrelid = {id} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
    )
}

/// MySQL gives a constant default as plain text and an expression with escaped quotes, MariaDB both as SQL.
fn read_mysql(database: &str, object: &DbObject) -> String {
    let (db, table) = (mysql_catalog::literal(database), mysql_catalog::literal(&object.name));
    format!(
        "SELECT c.column_name, c.column_type, IF(c.is_nullable = 'YES', 1, 0), k.ordinal_position,
            IF(c.extra LIKE '%auto_increment%', 1, 0),
            CASE WHEN c.column_default IS NULL THEN NULL
                WHEN VERSION() LIKE '%MariaDB%' THEN NULLIF(c.column_default, 'NULL')
                WHEN c.column_default LIKE 'CURRENT_TIMESTAMP%' AND c.data_type IN ('timestamp', 'datetime') THEN c.column_default
                WHEN c.extra LIKE '%DEFAULT_GENERATED%' THEN CONCAT('(', REPLACE(c.column_default, CONCAT(CHAR(92), ''''), ''''), ')')
                WHEN c.data_type = 'bit' OR c.numeric_precision IS NOT NULL THEN c.column_default
                ELSE QUOTE(c.column_default) END,
            c.column_comment, IF(COALESCE(c.generation_expression, '') <> '', 1, 0),
            CONCAT_WS(' ',
                IF(c.collation_name <> t.table_collation, CONCAT('COLLATE ', c.collation_name), NULL),
                IF(c.extra LIKE '%on update%', SUBSTRING(c.extra, LOCATE('on update', LOWER(c.extra))), NULL),
                IF(c.extra LIKE '%INVISIBLE%', 'INVISIBLE', NULL))
         FROM information_schema.columns AS c
         JOIN information_schema.tables AS t ON t.table_schema = c.table_schema AND t.table_name = c.table_name
         LEFT JOIN information_schema.key_column_usage AS k ON k.table_schema = c.table_schema AND k.table_name = c.table_name
            AND k.column_name = c.column_name AND k.constraint_name = 'PRIMARY'
         WHERE c.table_schema = {db} AND c.table_name = {table} ORDER BY c.ordinal_position"
    )
}

/// The default is a LONG, which no expression can contain.
fn read_oracle(schema: &str, object: &DbObject) -> String {
    let (owner, name) = (oracle_catalog::literal(schema), oracle_catalog::literal(&object.name));
    format!(
        "SELECT c.column_name, {}, CASE c.nullable WHEN 'Y' THEN 1 ELSE 0 END, kc.position, 0, c.data_default, m.comments,
            CASE c.virtual_column WHEN 'YES' THEN 1 ELSE 0 END, NULL, NULL, k.constraint_name
         FROM all_tab_cols c
         LEFT JOIN all_constraints k ON k.owner = c.owner AND k.table_name = c.table_name AND k.constraint_type = 'P'
         LEFT JOIN all_cons_columns kc
            ON kc.owner = k.owner AND kc.constraint_name = k.constraint_name AND kc.column_name = c.column_name
         LEFT JOIN all_col_comments m
            ON m.owner = c.owner AND m.table_name = c.table_name AND m.column_name = c.column_name
         WHERE c.owner = {owner} AND c.table_name = {name} AND c.hidden_column = 'NO' ORDER BY c.column_id",
        oracle_catalog::TYPE
    )
}

/// A column as `CREATE TABLE` and `ADD` write it.
fn definition(engine: Engine, table: &TableDesign, c: &ColumnDesign) -> String {
    let null = if c.nullable && c.key.is_none() { "NULL" } else { "NOT NULL" };
    let default = c.default.trim();
    let mut parts = vec![complete::ident(engine, c.name.trim()), c.ty.trim().to_string()];
    let mut add = |part: String| parts.push(part);
    match engine {
        Engine::SqlServer => {
            if !c.extra.is_empty() {
                add(c.extra.clone());
            }
            if c.automatic {
                add("IDENTITY(1,1)".into());
            }
            add(null.into());
            if !default.is_empty() {
                add(format!("CONSTRAINT {} DEFAULT {default}", default_name(table, c)));
            }
        }
        Engine::Postgres | Engine::Oracle => {
            if c.automatic {
                add("GENERATED BY DEFAULT AS IDENTITY".into());
            } else if !default.is_empty() {
                add(format!("DEFAULT {default}"));
            }
            if null == "NOT NULL" {
                add(null.into());
            }
        }
        Engine::MySql => {
            add(null.into());
            if c.automatic {
                add("AUTO_INCREMENT".into());
            } else if !default.is_empty() {
                add(format!("DEFAULT {default}"));
            }
            if !c.extra.is_empty() {
                add(c.extra.clone());
            }
            if !c.comment.is_empty() {
                add(format!("COMMENT {}", quote_text(&c.comment.replace('\\', "\\\\"))));
            }
        }
    }
    parts.join(" ")
}

fn default_name(table: &TableDesign, c: &ColumnDesign) -> String {
    let name = c.default_name.clone().unwrap_or_else(|| format!("DF_{}_{}", table.name, c.name));
    complete::ident(Engine::SqlServer, &name)
}

/// `renamed` tells whether the columns already have their new names.
fn key_constraint(engine: Engine, table: &TableDesign, renamed: bool) -> String {
    let name = |c: &&ColumnDesign| {
        let name = if renamed { c.name.trim() } else { c.original.as_deref().unwrap_or(c.name.trim()) };
        complete::ident(engine, name) + if c.key_descending { " DESC" } else { "" }
    };
    let columns = table.key().iter().map(name).collect::<Vec<_>>().join(", ");
    let named = match (engine, table.key_name.is_empty()) {
        (Engine::MySql, _) => String::new(),
        (_, false) => format!("CONSTRAINT {} ", complete::ident(engine, &table.key_name)),
        (Engine::SqlServer, true) => format!("CONSTRAINT {} ", complete::ident(engine, &format!("PK_{}", table.name))),
        _ => String::new(),
    };
    let kind = match engine {
        Engine::SqlServer if table.key_clustered => " CLUSTERED",
        Engine::SqlServer => " NONCLUSTERED",
        _ => "",
    };
    format!("{named}PRIMARY KEY{kind} ({columns})")
}

/// Sets, changes or removes the description of a column, whose table is `name`. MySQL has it in the definition.
fn comment(engine: Engine, table: &TableDesign, name: &str, column: &str, old: &str, new: &str) -> String {
    if old == new {
        return String::new();
    }
    match engine {
        Engine::MySql => String::new(),
        Engine::SqlServer => {
            let (action, value) = match (old.is_empty(), new.is_empty()) {
                (true, _) => ("add", Some(new)),
                (_, true) => ("drop", None),
                _ => ("update", Some(new)),
            };
            describe(action, &table.schema, "TABLE", &table.name, Some(column), value)
        }
        _ => format!("COMMENT ON COLUMN {name}.{} IS {};\n", complete::ident(engine, column), quote_text(new)),
    }
}

/// A script that creates the table.
pub fn create(engine: Engine, table: &TableDesign) -> Result<String, String> {
    if let Some(problem) = table.problem() {
        return Err(problem);
    }
    let name = table.full_name(engine);
    let mut lines: Vec<String> = table.columns.iter().map(|c| definition(engine, table, c)).collect();
    if !table.key().is_empty() {
        lines.push(key_constraint(engine, table, true));
    }
    let mut out = format!("CREATE TABLE {name} (\n    {}\n);\n", lines.join(",\n    "));
    for c in &table.columns {
        out += &comment(engine, table, &name, c.name.trim(), "", &c.comment);
    }
    Ok(out)
}

/// A script that turns `old` into `new`; empty when they are the same.
pub fn alter(engine: Engine, old: &TableDesign, new: &TableDesign) -> Result<String, String> {
    if let Some(problem) = new.problem() {
        return Err(problem);
    }
    let name = old.full_name(engine);
    let ident = |name: &str| complete::ident(engine, name.trim());
    let before = |c: &ColumnDesign| old.columns.iter().find(|o| o.original.is_some() && o.original == c.original);
    let not_null = |c: &ColumnDesign| !c.nullable || c.key.is_some();
    let key_columns = |t: &TableDesign| -> Vec<(Option<String>, String)> {
        // A renamed column stays in the key.
        t.key().iter().map(|c| (c.original.clone(), if c.original.is_some() { String::new() } else { c.name.clone() })).collect()
    };
    let key_changed = key_columns(old) != key_columns(new);
    let dropped: Vec<&ColumnDesign> =
        old.columns.iter().filter(|o| !new.columns.iter().any(|c| c.original == o.original)).collect();
    let added: Vec<&ColumnDesign> = new.columns.iter().filter(|c| c.original.is_none()).collect();
    let kept: Vec<(&ColumnDesign, &ColumnDesign)> =
        new.columns.iter().filter_map(|c| Some((before(c)?, c))).filter(|(_, c)| !c.computed).collect();
    let retyped = |o: &ColumnDesign, c: &ColumnDesign| o.ty.trim() != c.ty.trim();
    let redefined = |o: &ColumnDesign, c: &ColumnDesign| o.default.trim() != c.default.trim();
    let renamed: Vec<(&ColumnDesign, &ColumnDesign)> = new
        .columns
        .iter()
        .filter_map(|c| Some((before(c)?, c)))
        .filter(|(o, c)| o.name != c.name.trim())
        .collect();

    let mut out = String::new();
    let mut statement = |text: String| out += &format!("{text};\n");
    let had_key = !old.key().is_empty();
    let has_key = !new.key().is_empty();
    match engine {
        Engine::SqlServer => {
            if let Some((o, _)) = kept.iter().find(|(o, c)| o.automatic != c.automatic) {
                return Err(format!("SQL Server cannot change whether {} is an identity column.", o.name));
            }
            // The key does not let its columns change.
            let blocked = kept.iter().any(|(o, c)| o.key.is_some() && (retyped(o, c) || not_null(o) != not_null(c)));
            let replace_key = key_changed || blocked;
            if had_key && replace_key {
                statement(format!("ALTER TABLE {name} DROP CONSTRAINT {}", ident(&old.key_name)));
            }
            let drop_default = |o: &ColumnDesign| {
                o.default_name.as_ref().map(|d| format!("ALTER TABLE {name} DROP CONSTRAINT {}", ident(d)))
            };
            for o in &dropped {
                drop_default(o).into_iter().for_each(&mut statement);
                statement(format!("ALTER TABLE {name} DROP COLUMN {}", ident(&o.name)));
            }
            for (o, c) in &kept {
                let (retyped, redefined) = (retyped(o, c), redefined(o, c));
                if retyped || redefined {
                    drop_default(o).into_iter().for_each(&mut statement);
                }
                if retyped || not_null(o) != not_null(c) {
                    let extra = if c.extra.is_empty() { String::new() } else { format!(" {}", c.extra) };
                    let null = if not_null(c) { "NOT NULL" } else { "NULL" };
                    statement(format!("ALTER TABLE {name} ALTER COLUMN {} {}{extra} {null}", ident(&o.name), c.ty.trim()));
                }
                if (retyped || redefined) && !c.default.trim().is_empty() {
                    statement(format!(
                        "ALTER TABLE {name} ADD CONSTRAINT {} DEFAULT {} FOR {}",
                        default_name(new, c),
                        c.default.trim(),
                        ident(&o.name)
                    ));
                }
            }
            for c in &added {
                statement(format!("ALTER TABLE {name} ADD {}", definition(engine, new, c)));
            }
            if has_key && replace_key {
                statement(format!("ALTER TABLE {name} ADD {}", key_constraint(engine, new, false)));
            }
            for (o, c) in &renamed {
                let path = quote_text(&format!("{name}.{}", ident(&o.name)));
                statement(format!("EXEC sys.sp_rename N{path}, N{}, N'COLUMN'", quote_text(c.name.trim())));
            }
        }
        Engine::Postgres => {
            let mut parts = Vec::new();
            if had_key && key_changed {
                parts.push(format!("DROP CONSTRAINT {}", ident(&old.key_name)));
            }
            parts.extend(dropped.iter().map(|o| format!("DROP COLUMN {}", ident(&o.name))));
            for (o, c) in &kept {
                let column = format!("ALTER COLUMN {}", ident(&o.name));
                let (default, now) = (o.default.trim(), c.default.trim());
                // An existing default is not converted to another type.
                if !default.is_empty() && (now.is_empty() || retyped(o, c)) {
                    parts.push(format!("{column} DROP DEFAULT"));
                }
                if o.automatic && !c.automatic {
                    parts.push(format!("{column} DROP IDENTITY"));
                }
                if retyped(o, c) {
                    parts.push(format!("{column} TYPE {0} USING {1}::{0}", c.ty.trim(), ident(&o.name)));
                }
                if not_null(o) != not_null(c) {
                    parts.push(format!("{column} {} NOT NULL", if not_null(c) { "SET" } else { "DROP" }));
                }
                if c.automatic && !o.automatic {
                    parts.push(format!("{column} ADD GENERATED BY DEFAULT AS IDENTITY"));
                } else if (default != now || retyped(o, c)) && !now.is_empty() {
                    parts.push(format!("{column} SET DEFAULT {now}"));
                }
            }
            parts.extend(added.iter().map(|c| format!("ADD COLUMN {}", definition(engine, new, c))));
            if has_key && key_changed {
                parts.push(format!("ADD {}", key_constraint(engine, new, false)));
            }
            if !parts.is_empty() {
                statement(format!("ALTER TABLE {name}\n    {}", parts.join(",\n    ")));
            }
            for (o, c) in &renamed {
                statement(format!("ALTER TABLE {name} RENAME COLUMN {} TO {}", ident(&o.name), ident(&c.name)));
            }
        }
        Engine::MySql => {
            let mut parts = Vec::new();
            if had_key && key_changed {
                parts.push("DROP PRIMARY KEY".to_string());
            }
            parts.extend(dropped.iter().map(|o| format!("DROP COLUMN {}", ident(&o.name))));
            for (o, c) in &kept {
                let same = !retyped(o, c) && !redefined(o, c) && not_null(o) == not_null(c) && o.automatic == c.automatic;
                if !same || o.comment != c.comment || o.name != c.name.trim() {
                    parts.push(format!("CHANGE COLUMN {} {}", ident(&o.name), definition(engine, new, c)));
                }
            }
            parts.extend(added.iter().map(|c| format!("ADD COLUMN {}", definition(engine, new, c))));
            if has_key && key_changed {
                parts.push(format!("ADD {}", key_constraint(engine, new, true)));
            }
            // Calculated columns keep their expression this way, which needs version 8.
            let computed = renamed.iter().filter(|(_, c)| c.computed);
            parts.extend(computed.map(|(o, c)| format!("RENAME COLUMN {} TO {}", ident(&o.name), ident(&c.name))));
            if new.name.trim() != old.name {
                parts.push(format!("RENAME TO {}", ident(&new.name)));
            }
            if !parts.is_empty() {
                statement(format!("ALTER TABLE {name}\n    {}", parts.join(",\n    ")));
            }
        }
        Engine::Oracle => {
            if let Some((o, _)) = kept.iter().find(|(o, c)| o.automatic != c.automatic) {
                return Err(format!("Oracle cannot change whether {} is an identity column.", o.name));
            }
            if had_key && key_changed {
                statement(format!("ALTER TABLE {name} DROP PRIMARY KEY"));
            }
            for o in &dropped {
                statement(format!("ALTER TABLE {name} DROP COLUMN {}", ident(&o.name)));
            }
            for (o, c) in &kept {
                let mut change = String::new();
                if retyped(o, c) {
                    change += &format!(" {}", c.ty.trim());
                }
                if redefined(o, c) {
                    // A default cannot be removed, only be NULL.
                    change += &format!(" DEFAULT {}", if c.default.trim().is_empty() { "NULL" } else { c.default.trim() });
                }
                if not_null(o) != not_null(c) {
                    change += if not_null(c) { " NOT NULL" } else { " NULL" };
                }
                if !change.is_empty() {
                    statement(format!("ALTER TABLE {name} MODIFY ({}{change})", ident(&o.name)));
                }
            }
            for c in &added {
                statement(format!("ALTER TABLE {name} ADD ({})", definition(engine, new, c)));
            }
            if has_key && key_changed {
                statement(format!("ALTER TABLE {name} ADD {}", key_constraint(engine, new, false)));
            }
            for (o, c) in &renamed {
                statement(format!("ALTER TABLE {name} RENAME COLUMN {} TO {}", ident(&o.name), ident(&c.name)));
            }
        }
    }
    for (o, c) in kept.iter().copied().chain(added.iter().map(|c| (&NO_COLUMN, *c))) {
        out += &comment(engine, old, &name, c.name.trim(), &o.comment, &c.comment);
    }
    if new.name.trim() != old.name {
        match engine {
            Engine::SqlServer => {
                out += &format!("EXEC sys.sp_rename N{}, N{};\n", quote_text(&name), quote_text(new.name.trim()));
            }
            Engine::MySql => {}
            _ => out += &format!("ALTER TABLE {name} RENAME TO {};\n", ident(&new.name)),
        }
    }
    if engine == Engine::SqlServer && out.lines().count() > 1 {
        // One batch, so that an error undoes everything.
        out = format!("SET XACT_ABORT ON;\nBEGIN TRANSACTION;\n{out}COMMIT;\n");
    }
    Ok(out)
}

static NO_COLUMN: ColumnDesign = ColumnDesign {
    original: None,
    name: String::new(),
    ty: String::new(),
    nullable: true,
    key: None,
    key_descending: false,
    automatic: false,
    default: String::new(),
    comment: String::new(),
    computed: false,
    extra: String::new(),
    default_name: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, ty: &str) -> ColumnDesign {
        ColumnDesign { original: Some(name.into()), name: name.into(), ty: ty.into(), nullable: true, ..Default::default() }
    }

    fn table() -> TableDesign {
        TableDesign {
            schema: "dbo".into(),
            name: "Pet".into(),
            columns: vec![
                ColumnDesign { key: Some(1), nullable: false, ..column("Id", "int") },
                ColumnDesign { default: "('x')".into(), default_name: Some("DF_1".into()), ..column("Nick", "varchar(9)") },
                column("Age", "int"),
            ],
            key_name: "PK_Pet".into(),
            key_clustered: true,
        }
    }

    #[test]
    fn nothing_changed_needs_no_script() {
        for engine in Engine::ALL {
            assert_eq!(alter(engine, &table(), &table()).unwrap(), "");
        }
    }

    #[test]
    fn changes_become_statements() {
        let mut new = table();
        new.columns[1].ty = "varchar(20)".into();
        new.columns[1].name = "Nick Name".into();
        new.columns[2] = ColumnDesign { original: None, comment: "It's".into(), nullable: false, ..column("Kind", "int") };
        assert_eq!(
            alter(Engine::SqlServer, &table(), &new).unwrap(),
            "SET XACT_ABORT ON;\nBEGIN TRANSACTION;\n\
             ALTER TABLE dbo.Pet DROP COLUMN Age;\n\
             ALTER TABLE dbo.Pet DROP CONSTRAINT DF_1;\n\
             ALTER TABLE dbo.Pet ALTER COLUMN Nick varchar(20) NULL;\n\
             ALTER TABLE dbo.Pet ADD CONSTRAINT DF_1 DEFAULT ('x') FOR Nick;\n\
             ALTER TABLE dbo.Pet ADD Kind int NOT NULL;\n\
             EXEC sys.sp_rename N'dbo.Pet.Nick', N'Nick Name', N'COLUMN';\n\
             EXEC sys.sp_addextendedproperty @name = N'MS_Description', @value = N'It''s',\n    \
             @level0type = N'SCHEMA', @level0name = N'dbo', @level1type = N'TABLE', @level1name = N'Pet',\n    \
             @level2type = N'COLUMN', @level2name = N'Kind';\n\
             COMMIT;\n"
        );
        assert_eq!(
            alter(Engine::MySql, &TableDesign { schema: String::new(), ..table() }, &new).unwrap(),
            "ALTER TABLE Pet\n    DROP COLUMN Age,\n    \
             CHANGE COLUMN Nick `Nick Name` varchar(20) NULL DEFAULT ('x'),\n    \
             ADD COLUMN Kind int NOT NULL COMMENT 'It''s';\n"
        );
    }

    #[test]
    fn a_changed_key_is_replaced() {
        let mut new = table();
        new.columns[2].key = Some(2);
        assert_eq!(
            alter(Engine::Postgres, &table(), &new).unwrap(),
            "ALTER TABLE dbo.\"Pet\"\n    DROP CONSTRAINT \"PK_Pet\",\n    ALTER COLUMN \"Age\" SET NOT NULL,\n    \
             ADD CONSTRAINT \"PK_Pet\" PRIMARY KEY (\"Id\", \"Age\");\n"
        );
        // A new name alone leaves the key as it is.
        let mut new = table();
        new.columns[0].name = "PetId".into();
        assert!(!alter(Engine::SqlServer, &table(), &new).unwrap().contains("CONSTRAINT"));
        // SQL Server does not change the type of a column in the key.
        new.columns[0].ty = "bigint".into();
        new.columns[0].key_descending = true;
        assert!(alter(Engine::SqlServer, &table(), &new).unwrap().contains("ADD CONSTRAINT PK_Pet PRIMARY KEY CLUSTERED (Id DESC)"));
    }

    #[test]
    fn incomplete_tables_are_refused() {
        let mut t = table();
        t.columns[2].name = "nick".into();
        assert!(create(Engine::SqlServer, &t).unwrap_err().contains("two columns"));
        t.columns[2] = column("X", " ");
        assert!(create(Engine::SqlServer, &t).unwrap_err().contains("type"));
        assert!(create(Engine::SqlServer, &TableDesign::default()).unwrap_err().contains("name"));
        let mut t = table();
        t.columns[0].automatic = true;
        assert!(alter(Engine::SqlServer, &table(), &t).unwrap_err().contains("identity"));
    }
}
