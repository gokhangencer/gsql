//! Reads the structure of a whole database or schema, for the comparison with another one.

use std::collections::HashMap;

use super::{
    catalog::{Catalog, DbObject, ObjectKind},
    ddl::{self, Row, quote_text, rows},
    engine::Engine,
    mssql_catalog::{self, PREFIX, type_name},
    mysql_catalog, oracle_catalog,
};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: String,
    pub nullable: bool,
    /// The server numbers new rows.
    pub automatic: bool,
    /// An expression as SQL writes it; empty for none.
    pub default: String,
    /// The expression of a calculated column; empty for others.
    pub computed: String,
    /// Other attributes, which only the same engine understands.
    pub extra: String,
    /// The default is an object with this name in SQL Server.
    pub default_name: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndexKind {
    Primary,
    UniqueConstraint,
    UniqueIndex,
    #[default]
    Index,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Index {
    pub name: String,
    pub kind: IndexKind,
    /// Names or expressions, and whether they are sorted downwards.
    pub columns: Vec<(String, bool)>,
    pub included: Vec<String>,
    pub filter: String,
    /// The kind of index, where it is not the usual one.
    pub extra: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    /// Empty for the schema of the table itself.
    pub schema: String,
    pub table: String,
    pub referenced: Vec<String>,
    pub on_delete: String,
    pub on_update: String,
}

/// A check constraint or a trigger.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rule {
    pub name: String,
    pub source: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    pub columns: Vec<Column>,
    pub indexes: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
    pub checks: Vec<Rule>,
    pub triggers: Vec<Rule>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    Table(Table),
    /// `None` when it is encrypted or not visible.
    Source(Option<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Object {
    pub schema: String,
    /// With the arguments of a routine where the server allows several of the same name.
    pub name: String,
    pub kind: ObjectKind,
    pub content: Content,
}

#[derive(Clone, Debug, Default)]
pub struct Structure {
    pub engine: Engine,
    /// The only schema that was read, so that objects are known by their name alone.
    pub schema: Option<String>,
    pub objects: Vec<Object>,
}

impl Catalog {
    /// Reads all objects of a database, or those in `schema` only.
    pub async fn structure(&self, database: &str, schema: Option<&str>) -> Result<Structure, String> {
        let engine = self.engine;
        let mut objects = self.objects(database).await?;
        objects.retain(|o| !o.system && schema.is_none_or(|s| *o.schema == *s));
        let (tables, others): (Vec<DbObject>, Vec<DbObject>) = objects.into_iter().partition(|o| o.kind == ObjectKind::Table);

        let mut read: HashMap<(String, String), Table> =
            tables.iter().map(|o| ((o.schema.to_string(), o.name.to_string()), Table::default())).collect();
        if !tables.is_empty() {
            self.tables(database, &mut read).await?;
        }
        let table = |o: &DbObject| Object {
            schema: o.schema.to_string(),
            name: o.name.to_string(),
            kind: o.kind,
            content: Content::Table(read.remove(&(o.schema.to_string(), o.name.to_string())).unwrap_or_default()),
        };
        let mut found: Vec<Object> = tables.iter().map(table).collect();
        found.extend(self.sources(database, &others).await?);
        let schema = if engine.schema_is_database() { Some(database) } else { schema };
        Ok(Structure { engine, schema: schema.map(str::to_string), objects: found })
    }

    async fn tables(&self, database: &str, tables: &mut HashMap<(String, String), Table>) -> Result<(), String> {
        let engine = self.engine;
        let queries = match engine {
            Engine::SqlServer => mssql(database),
            Engine::Postgres => postgres(),
            Engine::MySql => mysql(database),
            Engine::Oracle => oracle(database),
        };
        let fetch = async |sql: String| Ok::<_, String>(rows(&self.fetch(Some(database), sql).await?));
        // Rows of a table follow each other.
        let place = |r: &Row| (r.text(0).to_string(), r.text(1).to_string());
        let same_table = |a: &Row, b: &Row| a.text(0) == b.text(0) && a.text(1) == b.text(1);
        let same_part = |a: &Row, b: &Row| same_table(a, b) && a.text(2) == b.text(2);

        for r in fetch(queries.columns).await? {
            let Some(table) = tables.get_mut(&place(&r)) else { continue };
            let mut c = Column {
                name: r.text(2).into(),
                ty: r.text(3).into(),
                nullable: r.is(4),
                automatic: r.is(5),
                default: r.text(6).trim().into(),
                computed: r.text(7).trim().into(),
                extra: r.text(8).trim().into(),
                default_name: r.text(9).into(),
            };
            c.automatic |= engine == Engine::Oracle && c.default.contains("ISEQ$$");
            if c.automatic || c.default.eq_ignore_ascii_case("null") {
                c.default.clear();
            }
            table.columns.push(c);
        }
        for index in fetch(queries.indexes).await?.chunk_by(same_part) {
            let first = &index[0];
            let Some(table) = tables.get_mut(&place(first)) else { continue };
            table.indexes.push(Index {
                name: first.text(2).into(),
                kind: match first.text(3) {
                    "P" => IndexKind::Primary,
                    "U" => IndexKind::UniqueConstraint,
                    "X" => IndexKind::UniqueIndex,
                    _ => IndexKind::Index,
                },
                columns: index.iter().filter(|r| !r.is(6)).map(|r| (column_name(engine, r.text(4)), r.is(5))).collect(),
                included: index.iter().filter(|r| r.is(6)).map(|r| column_name(engine, r.text(4))).collect(),
                filter: first.text(7).into(),
                extra: first.text(8).into(),
            });
        }
        for key in fetch(queries.foreign_keys).await?.chunk_by(same_part) {
            let first = &key[0];
            let Some(table) = tables.get_mut(&place(first)) else { continue };
            let list = |column: usize| key.iter().map(|r| r.text(column).to_string()).collect();
            table.foreign_keys.push(ForeignKey {
                name: first.text(2).into(),
                schema: if first.text(3) == first.text(0) { String::new() } else { first.text(3).into() },
                table: first.text(4).into(),
                columns: list(5),
                referenced: list(6),
                on_delete: first.text(7).into(),
                on_update: first.text(8).into(),
            });
        }
        // MySQL before 8.0.16 has no check constraints.
        let has_checks = match engine {
            Engine::MySql => !fetch(mysql_catalog::HAS_CHECKS.into()).await?.is_empty(),
            _ => true,
        };
        if has_checks {
            for r in fetch(queries.checks).await? {
                // Oracle keeps NOT NULL as a check.
                let source = r.text(3).trim();
                let is_null_check = source.strip_suffix(" IS NOT NULL").is_some_and(|c| c.starts_with('"') && c[1..].find('"') == Some(c.len() - 2));
                if let Some(table) = tables.get_mut(&place(&r))
                    && !(engine == Engine::Oracle && is_null_check)
                {
                    table.checks.push(Rule { name: r.text(2).into(), source: source.into() });
                }
            }
        }
        // Oracle gives a trigger line by line.
        for trigger in fetch(queries.triggers).await?.chunk_by(same_part) {
            let Some(table) = tables.get_mut(&place(&trigger[0])) else { continue };
            let source: String = trigger.iter().map(|r| r.text(3)).collect();
            table.triggers.push(Rule { name: trigger[0].text(2).into(), source });
        }
        Ok(())
    }

    /// What is not a table is compared by its source.
    async fn sources(&self, database: &str, objects: &[DbObject]) -> Result<Vec<Object>, String> {
        if self.engine == Engine::Oracle {
            return self.oracle_sources(database, objects).await;
        }
        let pieces = self.pieces(database, objects).await?;
        let make = |(o, piece): (&DbObject, &ddl::Piece)| {
            let arguments = piece.signature.as_deref().and_then(|s| s.find('(').map(|at| &s[at..]));
            let routine = matches!(o.kind, ObjectKind::Procedure | ObjectKind::TableFunction | ObjectKind::ScalarFunction);
            let source = format!("{}{}", piece.create, piece.late);
            Object {
                schema: o.schema.to_string(),
                name: format!("{}{}", o.name, arguments.filter(|_| routine).unwrap_or_default()),
                kind: one_function_kind(o.kind),
                content: Content::Source((!ddl::is_unavailable(&source)).then_some(source)),
            }
        };
        Ok(objects.iter().zip(&pieces).map(make).collect())
    }

    /// `DBMS_METADATA` takes long for every object, so the dictionary is read as a whole.
    async fn oracle_sources(&self, schema: &str, objects: &[DbObject]) -> Result<Vec<Object>, String> {
        let mut sources: HashMap<(ObjectKind, String), String> = HashMap::new();
        for sql in oracle_catalog::sources(schema) {
            for r in rows(&self.fetch(None, sql).await?) {
                let kind = match r.text(0) {
                    "VIEW" => ObjectKind::View,
                    "PROCEDURE" => ObjectKind::Procedure,
                    "FUNCTION" => ObjectKind::ScalarFunction,
                    "SEQUENCE" => ObjectKind::Sequence,
                    "SYNONYM" => ObjectKind::Synonym,
                    kind if kind.starts_with("TYPE") => ObjectKind::Type,
                    _ => ObjectKind::Package,
                };
                *sources.entry((kind, r.text(1).into())).or_default() += r.text(2);
            }
        }
        let make = |o: &DbObject| {
            let kind = one_function_kind(o.kind);
            Object {
                schema: o.schema.to_string(),
                name: o.name.to_string(),
                kind,
                content: Content::Source(sources.remove(&(kind, o.name.to_string()))),
            }
        };
        Ok(objects.iter().map(make).collect())
    }
}

/// Only some engines tell apart what a function returns.
fn one_function_kind(kind: ObjectKind) -> ObjectKind {
    if kind == ObjectKind::TableFunction { ObjectKind::ScalarFunction } else { kind }
}

/// Index columns of these come as expressions, in which names are quoted.
fn column_name(engine: Engine, text: &str) -> String {
    let inner = text.strip_prefix('"').and_then(|t| t.strip_suffix('"'));
    match (engine, inner) {
        (Engine::Postgres | Engine::Oracle, Some(name)) if !name.replace("\"\"", "").contains('"') => name.replace("\"\"", "\""),
        _ => text.into(),
    }
}

/// All start with the schema and the table, by which they are ordered.
struct Queries {
    /// name, type, nullable, automatic, default, computed, other attributes
    columns: String,
    /// name, kind, column, descending, included, filter, other attributes
    indexes: String,
    /// name, referenced schema, referenced table, column, referenced column, on delete, on update
    foreign_keys: String,
    /// name, source
    checks: String,
    /// name, source
    triggers: String,
}

fn mssql(database: &str) -> Queries {
    let db = mssql_catalog::quote(database);
    // The table is `o` and its schema `s`.
    let table = |id: &str| {
        format!("JOIN {db}.sys.tables AS o ON o.object_id = {id} AND o.is_ms_shipped = 0 JOIN {db}.sys.schemas AS s ON s.schema_id = o.schema_id")
    };
    Queries {
        columns: format!(
            "{PREFIX}SELECT s.name, o.name, c.name, {ty}, c.is_nullable, c.is_identity, d.definition,
                CASE WHEN cc.definition IS NOT NULL THEN cc.definition + CASE cc.is_persisted WHEN 1 THEN ' PERSISTED' ELSE '' END END,
                CASE WHEN c.collation_name <> CONVERT(sysname, DATABASEPROPERTYEX(N{name}, 'Collation')) THEN 'COLLATE ' + c.collation_name ELSE '' END
                + CASE WHEN CONVERT(varchar(40), i.seed_value) + ',' + CONVERT(varchar(40), i.increment_value) <> '1,1'
                    THEN ' (' + CONVERT(varchar(40), i.seed_value) + ',' + CONVERT(varchar(40), i.increment_value) + ')' ELSE '' END, d.name
             FROM {db}.sys.columns AS c {table}
             JOIN {db}.sys.types AS t ON t.user_type_id = c.user_type_id
             JOIN {db}.sys.schemas AS ts ON ts.schema_id = t.schema_id
             LEFT JOIN {db}.sys.identity_columns AS i ON i.object_id = c.object_id AND i.column_id = c.column_id
             LEFT JOIN {db}.sys.default_constraints AS d ON d.object_id = c.default_object_id
             LEFT JOIN {db}.sys.computed_columns AS cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id
             ORDER BY s.name, o.name, c.column_id",
            ty = type_name("c"),
            name = quote_text(database),
            table = table("c.object_id"),
        ),
        indexes: format!(
            "{PREFIX}SELECT s.name, o.name, i.name,
                CASE WHEN i.is_primary_key = 1 THEN 'P' WHEN i.is_unique_constraint = 1 THEN 'U' WHEN i.is_unique = 1 THEN 'X' ELSE 'I' END,
                c.name, ic.is_descending_key, ic.is_included_column, i.filter_definition,
                CASE WHEN i.type = 1 AND i.is_primary_key = 0 OR i.type = 2 AND i.is_primary_key = 1 OR i.type > 2 THEN i.type_desc END
             FROM {db}.sys.indexes AS i {}
             JOIN {db}.sys.index_columns AS ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
             JOIN {db}.sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
             WHERE i.type > 0 AND i.is_hypothetical = 0
             ORDER BY s.name, o.name, i.is_primary_key DESC, i.name, ic.is_included_column, ic.key_ordinal, ic.index_column_id",
            table("i.object_id")
        ),
        foreign_keys: format!(
            "{PREFIX}SELECT s.name, o.name, f.name, rs.name, rt.name, c.name, rc.name,
                REPLACE(f.delete_referential_action_desc, '_', ' '), REPLACE(f.update_referential_action_desc, '_', ' ')
             FROM {db}.sys.foreign_keys AS f {}
             JOIN {db}.sys.objects AS rt ON rt.object_id = f.referenced_object_id
             JOIN {db}.sys.schemas AS rs ON rs.schema_id = rt.schema_id
             JOIN {db}.sys.foreign_key_columns AS fc ON fc.constraint_object_id = f.object_id
             JOIN {db}.sys.columns AS c ON c.object_id = fc.parent_object_id AND c.column_id = fc.parent_column_id
             JOIN {db}.sys.columns AS rc ON rc.object_id = fc.referenced_object_id AND rc.column_id = fc.referenced_column_id
             ORDER BY s.name, o.name, f.name, fc.constraint_column_id",
            table("f.parent_object_id")
        ),
        checks: format!(
            "{PREFIX}SELECT s.name, o.name, k.name, k.definition FROM {db}.sys.check_constraints AS k {}
             ORDER BY s.name, o.name, k.name",
            table("k.parent_object_id")
        ),
        triggers: format!(
            "{PREFIX}SELECT s.name, o.name, t.name, m.definition
             FROM {db}.sys.triggers AS t {} LEFT JOIN {db}.sys.sql_modules AS m ON m.object_id = t.object_id
             ORDER BY s.name, o.name, t.name",
            table("t.parent_id")
        ),
    }
}

fn postgres() -> Queries {
    // The table is `r` and its schema `n`. Tables of extensions are not asked for afterwards.
    let table = |id: &str| {
        format!(
            "JOIN pg_catalog.pg_class AS r ON r.oid = {id} AND r.relkind IN ('r', 'p', 'f')
             JOIN pg_catalog.pg_namespace AS n ON n.oid = r.relnamespace AND n.nspname NOT IN ('pg_catalog', 'information_schema')"
        )
    };
    let action = |column: &str| {
        format!(
            "CASE k.{column} WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' WHEN 'r' THEN 'RESTRICT'
                ELSE 'NO ACTION' END"
        )
    };
    let column = |id: &str, number: &str| {
        format!("(SELECT a.attname FROM pg_catalog.pg_attribute AS a WHERE a.attrelid = {id} AND a.attnum = {number})")
    };
    Queries {
        // A column with a sequence of its own is the same as an identity column.
        columns: format!(
            "SELECT n.nspname, r.relname, a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod),
                CASE WHEN a.attnotnull THEN 0 ELSE 1 END,
                CASE WHEN a.attidentity <> '' OR EXISTS (
                    SELECT 1 FROM pg_catalog.pg_depend AS o JOIN pg_catalog.pg_class AS q ON q.oid = o.objid AND q.relkind = 'S'
                    WHERE o.classid = 'pg_catalog.pg_class'::regclass AND o.refobjid = a.attrelid AND o.refobjsubid = a.attnum
                        AND o.deptype = 'a' AND pg_catalog.pg_get_expr(d.adbin, d.adrelid) LIKE 'nextval(%'
                ) THEN 1 ELSE 0 END,
                CASE WHEN coalesce(pg_catalog.row_to_json(a)->>'attgenerated', '') = '' THEN pg_catalog.pg_get_expr(d.adbin, d.adrelid) END,
                CASE WHEN coalesce(pg_catalog.row_to_json(a)->>'attgenerated', '') <> '' THEN pg_catalog.pg_get_expr(d.adbin, d.adrelid) END,
                CASE WHEN a.attcollation <> t.typcollation THEN 'COLLATE ' || pg_catalog.quote_ident(co.collname) END
             FROM pg_catalog.pg_attribute AS a {}
             JOIN pg_catalog.pg_type AS t ON t.oid = a.atttypid
             LEFT JOIN pg_catalog.pg_attrdef AS d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             LEFT JOIN pg_catalog.pg_collation AS co ON co.oid = a.attcollation
             WHERE a.attnum > 0 AND NOT a.attisdropped ORDER BY n.nspname, r.relname, a.attnum",
            table("a.attrelid")
        ),
        indexes: format!(
            "SELECT n.nspname, r.relname, x.relname,
                CASE WHEN i.indisprimary THEN 'P' WHEN k.oid IS NOT NULL THEN 'U' WHEN i.indisunique THEN 'X' ELSE 'I' END,
                pg_catalog.pg_get_indexdef(i.indexrelid, g.ix, true),
                CASE WHEN g.ix <= i.indnkeyatts AND i.indoption[g.ix - 1] & 1 = 1 THEN 1 ELSE 0 END,
                CASE WHEN g.ix > i.indnkeyatts THEN 1 ELSE 0 END,
                pg_catalog.pg_get_expr(i.indpred, i.indrelid), CASE WHEN m.amname <> 'btree' THEN m.amname END
             FROM pg_catalog.pg_index AS i {}
             JOIN pg_catalog.pg_class AS x ON x.oid = i.indexrelid
             JOIN pg_catalog.pg_am AS m ON m.oid = x.relam
             LEFT JOIN pg_catalog.pg_constraint AS k ON k.conindid = i.indexrelid AND k.contype = 'u'
             CROSS JOIN LATERAL generate_series(1, i.indnatts::int) AS g (ix)
             ORDER BY n.nspname, r.relname, i.indisprimary DESC, x.relname, g.ix",
            table("i.indrelid")
        ),
        foreign_keys: format!(
            "SELECT n.nspname, r.relname, k.conname, fn.nspname, f.relname, {}, {}, {}, {}
             FROM pg_catalog.pg_constraint AS k {}
             JOIN pg_catalog.pg_class AS f ON f.oid = k.confrelid
             JOIN pg_catalog.pg_namespace AS fn ON fn.oid = f.relnamespace
             CROSS JOIN LATERAL generate_series(1, array_length(k.conkey, 1)) AS g (ix)
             WHERE k.contype = 'f' ORDER BY n.nspname, r.relname, k.conname, g.ix",
            column("k.conrelid", "k.conkey[g.ix]"),
            column("k.confrelid", "k.confkey[g.ix]"),
            action("confdeltype"),
            action("confupdtype"),
            table("k.conrelid")
        ),
        checks: format!(
            "SELECT n.nspname, r.relname, k.conname, pg_catalog.pg_get_constraintdef(k.oid)
             FROM pg_catalog.pg_constraint AS k {} WHERE k.contype IN ('c', 'x') ORDER BY n.nspname, r.relname, k.conname",
            table("k.conrelid")
        ),
        triggers: format!(
            "SELECT n.nspname, r.relname, t.tgname, pg_catalog.pg_get_triggerdef(t.oid)
             FROM pg_catalog.pg_trigger AS t {} WHERE NOT t.tgisinternal ORDER BY n.nspname, r.relname, t.tgname",
            table("t.tgrelid")
        ),
    }
}

fn mysql(database: &str) -> Queries {
    let db = mysql_catalog::literal(database);
    Queries {
        columns: format!(
            "SELECT c.table_schema, c.table_name, c.column_name, c.column_type, IF(c.is_nullable = 'YES', 1, 0),
                IF(c.extra LIKE '%auto_increment%', 1, 0), {},
                CONCAT(c.generation_expression, IF(c.extra LIKE '%STORED%' AND c.generation_expression <> '', ' STORED', '')), {}
             FROM information_schema.columns AS c
             JOIN information_schema.tables AS t ON t.table_schema = c.table_schema AND t.table_name = c.table_name
             WHERE c.table_schema = {db} AND t.table_type = 'BASE TABLE' ORDER BY c.table_name, c.ordinal_position",
            mysql_catalog::DEFAULT,
            mysql_catalog::EXTRA
        ),
        // Newer versions index expressions, but older ones do not have the column for them.
        indexes: format!(
            "SELECT table_schema, table_name, index_name,
                CASE WHEN index_name = 'PRIMARY' THEN 'P' WHEN non_unique = 0 THEN 'X' ELSE 'I' END,
                CONCAT(COALESCE(column_name, '(expression)'), IF(sub_part IS NULL, '', CONCAT('(', sub_part, ')'))),
                IF(collation = 'D', 1, 0), 0, NULL, IF(index_type = 'BTREE', NULL, index_type)
             FROM information_schema.statistics WHERE table_schema = {db}
             ORDER BY table_name, index_name <> 'PRIMARY', index_name, seq_in_index"
        ),
        foreign_keys: format!(
            "SELECT k.table_schema, k.table_name, k.constraint_name, k.referenced_table_schema, k.referenced_table_name,
                k.column_name, k.referenced_column_name, r.delete_rule, r.update_rule
             FROM information_schema.key_column_usage AS k
             JOIN information_schema.referential_constraints AS r ON r.constraint_schema = k.constraint_schema
                AND r.table_name = k.table_name AND r.constraint_name = k.constraint_name
             WHERE k.table_schema = {db} AND k.referenced_table_name IS NOT NULL
             ORDER BY k.table_name, k.constraint_name, k.ordinal_position"
        ),
        checks: format!(
            "SELECT t.table_schema, t.table_name, t.constraint_name, c.check_clause
             FROM information_schema.table_constraints AS t
             JOIN information_schema.check_constraints AS c ON c.constraint_schema = t.constraint_schema
                AND c.constraint_name = t.constraint_name
             WHERE t.table_schema = {db} AND t.constraint_type = 'CHECK' ORDER BY t.table_name, t.constraint_name"
        ),
        triggers: format!(
            "SELECT trigger_schema, event_object_table, trigger_name,
                CONCAT(action_timing, ' ', event_manipulation, CHAR(10), action_statement)
             FROM information_schema.triggers WHERE trigger_schema = {db} ORDER BY event_object_table, trigger_name"
        ),
    }
}

/// Defaults, conditions and expressions are LONG, which no expression can contain.
fn oracle(schema: &str) -> Queries {
    let owner = oracle_catalog::literal(schema);
    Queries {
        columns: format!(
            "SELECT c.owner, c.table_name, c.column_name, {}, CASE c.nullable WHEN 'Y' THEN 1 ELSE 0 END, 0,
                c.data_default, CASE c.virtual_column WHEN 'YES' THEN 'virtual' END, NULL
             FROM all_tab_cols c WHERE c.owner = {owner} AND c.hidden_column = 'NO' ORDER BY c.table_name, c.column_id",
            oracle_catalog::TYPE
        ),
        indexes: format!(
            "SELECT i.table_owner, i.table_name, NVL(k.constraint_name, i.index_name),
                CASE WHEN k.constraint_type IS NOT NULL THEN k.constraint_type WHEN i.uniqueness = 'UNIQUE' THEN 'X' ELSE 'I' END,
                ic.column_name, CASE ic.descend WHEN 'DESC' THEN 1 ELSE 0 END, 0, NULL,
                CASE WHEN i.index_type NOT IN ('NORMAL', 'NORMAL/REV') THEN i.index_type END
             FROM all_indexes i
             JOIN all_ind_columns ic ON ic.index_owner = i.owner AND ic.index_name = i.index_name
             LEFT JOIN all_constraints k ON k.owner = i.table_owner AND k.table_name = i.table_name
                AND k.index_name = i.index_name AND k.constraint_type IN ('P', 'U')
             WHERE i.table_owner = {owner} AND i.index_type != 'LOB'
             ORDER BY i.table_name, CASE k.constraint_type WHEN 'P' THEN 0 ELSE 1 END, 3, ic.column_position"
        ),
        foreign_keys: format!(
            "SELECT k.owner, k.table_name, k.constraint_name, p.owner, p.table_name, c.column_name, pc.column_name, k.delete_rule, NULL
             FROM all_constraints k
             JOIN all_constraints p ON p.owner = k.r_owner AND p.constraint_name = k.r_constraint_name
             JOIN all_cons_columns c ON c.owner = k.owner AND c.constraint_name = k.constraint_name
             JOIN all_cons_columns pc ON pc.owner = p.owner AND pc.constraint_name = p.constraint_name AND pc.position = c.position
             WHERE k.owner = {owner} AND k.constraint_type = 'R' ORDER BY k.table_name, k.constraint_name, c.position"
        ),
        checks: format!(
            "SELECT owner, table_name, constraint_name, search_condition FROM all_constraints
             WHERE owner = {owner} AND constraint_type = 'C' ORDER BY table_name, constraint_name"
        ),
        triggers: format!(
            "SELECT t.table_owner, t.table_name, t.trigger_name, s.text FROM all_triggers t
             JOIN all_source s ON s.owner = t.owner AND s.name = t.trigger_name AND s.type = 'TRIGGER'
             WHERE t.table_owner = {owner} ORDER BY t.table_name, t.trigger_name, s.line"
        ),
    }
}
