//! Writes the script that makes an object of one database like its counterpart in another one.
//!
//! The script is only text; nothing runs by itself. Between engines, types and simple defaults are translated. What is
//! not, such as views and conditions, stands in the script as a comment.

use std::collections::BTreeSet;

use super::{
    catalog::ObjectKind,
    compare::{
        Comparison, Meaning, Pair, Rules, Status, default_schema, judge_columns, judge_foreign_keys, judge_indexes, meaning,
        pair_checks, pair_columns, pair_foreign_keys, pair_indexes, pair_triggers, plain_default, replace_schema, same_source,
        squeeze,
    },
    ddl::quote_text,
    engine::Engine,
    mysql_catalog,
    structure::{Column, Content, ForeignKey, Index, IndexKind, Object, Rule, Structure, Table},
};
use crate::complete::ident;

/// The database that a script changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

impl Comparison {
    /// The script that makes the object on `change` like the one on the other side. Empty when there is nothing to do.
    pub fn script(&self, pair: &Pair, change: Side) -> String {
        if pair.status == Status::Same {
            return String::new();
        }
        let (source, target, from, to) = match change {
            Side::Right => (&self.left, &self.right, pair.left, pair.right),
            Side::Left => (&self.right, &self.left, pair.right, pair.left),
        };
        let from = from.map(|ix| &source.objects[ix]);
        let to = to.map(|ix| &target.objects[ix]);
        let schemas = source.schema.as_deref().zip(target.schema.as_deref());
        let rules = Rules { left: source.engine, right: target.engine, schemas };
        let sync = Sync { rules, engine: target.engine, source, target, from, to };
        match (from.map(|o| &o.content), to.map(|o| &o.content)) {
            (None, None) => String::new(),
            (None, Some(_)) => sync.drop_object(),
            (Some(Content::Table(want)), Some(Content::Table(have))) => sync.alter_table(want, have),
            (Some(Content::Table(want)), _) => sync.create_table(want),
            (Some(Content::Source(source)), _) => sync.replace_source(source.as_deref()),
        }
    }
}

struct Sync<'a> {
    /// The left one is the model, the right one gets changed.
    rules: Rules<'a>,
    /// The language of the script.
    engine: Engine,
    source: &'a Structure,
    target: &'a Structure,
    from: Option<&'a Object>,
    to: Option<&'a Object>,
}

/// Statements in their order. Comments are among them.
#[derive(Default)]
struct Script(Vec<String>);

impl Script {
    fn add(&mut self, statement: impl Into<String>) {
        self.0.push(statement.into() + ";");
    }

    fn note(&mut self, text: impl AsRef<str>) {
        self.0.extend(text.as_ref().lines().map(|line| format!("-- {line}")));
    }

    /// All or nothing, where the server can undo changes of tables.
    fn finish(self, engine: Engine) -> String {
        let statements = self.0.iter().filter(|s| !s.starts_with("--")).count();
        let body = self.0.iter().map(|s| format!("{s}\n")).collect::<String>();
        match engine {
            Engine::SqlServer if statements > 1 => format!("SET XACT_ABORT ON;\nBEGIN TRANSACTION;\n{body}COMMIT;\n"),
            Engine::Postgres if statements > 1 => format!("BEGIN;\n{body}COMMIT;\n"),
            _ => body,
        }
    }
}

/// Whether the server made up the name of a constraint, so that it says nothing in another database.
fn is_made_up(engine: Engine, name: &str) -> bool {
    match engine {
        Engine::SqlServer => {
            name.rsplit_once("__").is_some_and(|(_, end)| end.len() >= 8 && end.chars().all(|c| c.is_ascii_hexdigit()))
        }
        Engine::Oracle => name.starts_with("SYS_"),
        Engine::MySql => name == "PRIMARY",
        Engine::Postgres => false,
    }
}

fn full_name(engine: Engine, schema: &str, name: &str) -> String {
    if engine.schema_is_database() || schema.is_empty() {
        ident(engine, name)
    } else {
        format!("{}.{}", ident(engine, schema), ident(engine, name))
    }
}

fn constraint(engine: Engine, name: &str) -> String {
    if name.is_empty() { String::new() } else { format!("CONSTRAINT {} ", ident(engine, name)) }
}

fn list(engine: Engine, names: &[String]) -> String {
    names.iter().map(|n| ident(engine, n)).collect::<Vec<_>>().join(", ")
}

/// The type with the closest meaning; `None` when there is none.
pub(super) fn translated(engine: Engine, meaning: &Meaning) -> Option<String> {
    use Engine::{MySql, Oracle, Postgres, SqlServer};
    use Meaning::*;
    let fixed = |ty: &str| Some(ty.to_string());
    match meaning {
        Integer(digits, signed) => match engine {
            Oracle => Some(format!("NUMBER({digits})")),
            MySql => {
                let ty = match digits {
                    ..=3 => "tinyint",
                    4..=5 => "smallint",
                    6..=7 => "mediumint",
                    8..=10 => "int",
                    _ => "bigint",
                };
                Some(format!("{ty}{}", if *signed { "" } else { " unsigned" }))
            }
            // These have no unsigned ones, so the next larger type takes the values.
            _ => fixed(match (digits, signed) {
                (..=3, false) if engine == SqlServer => "tinyint",
                (..=4, _) | (5, true) => "smallint",
                (..=7, _) | (..=10, true) => "int",
                (..=10, false) | (_, true) => "bigint",
                _ => "decimal(20, 0)",
            }),
        },
        Decimal(None) => fixed(match engine {
            SqlServer | MySql => "decimal(38, 10)",
            Postgres => "numeric",
            Oracle => "NUMBER",
        }),
        Decimal(Some((digits, scale))) => Some(match engine {
            Oracle => format!("NUMBER({}, {scale})", digits.min(&38)),
            Postgres => format!("numeric({digits}, {scale})"),
            _ => format!("decimal({}, {scale})", digits.min(if engine == MySql { &65 } else { &38 })),
        }),
        Float(bits) => fixed(match (engine, *bits > 32) {
            (SqlServer | Postgres, false) => "real",
            (SqlServer, true) => "float",
            (Postgres, true) => "double precision",
            (MySql, false) => "float",
            (MySql, true) => "double",
            (Oracle, false) => "BINARY_FLOAT",
            (Oracle, true) => "BINARY_DOUBLE",
        }),
        Bool => fixed(match engine {
            SqlServer => "bit",
            Postgres => "boolean",
            MySql => "tinyint(1)",
            Oracle => "NUMBER(1)",
        }),
        Text(length, filled) => Some(match (engine, length) {
            (SqlServer, Some(n @ ..=4000)) => format!("{}({n})", if *filled { "nchar" } else { "nvarchar" }),
            (SqlServer, _) => "nvarchar(max)".into(),
            (Postgres, Some(n)) => format!("{}({n})", if *filled { "character" } else { "character varying" }),
            (Postgres, None) => "text".into(),
            (MySql, Some(n @ ..=255)) if *filled => format!("char({n})"),
            (MySql, Some(n @ ..=16_000)) => format!("varchar({n})"),
            (MySql, _) => "longtext".into(),
            (Oracle, Some(n @ ..=2000)) if *filled => format!("CHAR({n} CHAR)"),
            (Oracle, Some(n @ ..=4000)) => format!("VARCHAR2({n} CHAR)"),
            (Oracle, _) => "CLOB".into(),
        }),
        Binary(length, filled) => Some(match (engine, length) {
            (SqlServer, Some(n @ ..=8000)) => format!("{}({n})", if *filled { "binary" } else { "varbinary" }),
            (SqlServer, _) => "varbinary(max)".into(),
            (Postgres, _) => "bytea".into(),
            (MySql, Some(n @ ..=255)) if *filled => format!("binary({n})"),
            (MySql, Some(n @ ..=65_000)) => format!("varbinary({n})"),
            (MySql, _) => "longblob".into(),
            (Oracle, Some(n @ ..=2000)) => format!("RAW({n})"),
            (Oracle, _) => "BLOB".into(),
        }),
        Date => fixed(if engine == Oracle { "DATE" } else { "date" }),
        Time => (engine != Oracle).then(|| "time".into()),
        DateTime => fixed(match engine {
            SqlServer => "datetime2(0)",
            Postgres => "timestamp(0) without time zone",
            MySql => "datetime",
            Oracle => "DATE",
        }),
        Timestamp { precision, zone } => Some(match (engine, zone) {
            (SqlServer, false) => format!("datetime2({})", precision.min(&7)),
            (SqlServer, true) => format!("datetimeoffset({})", precision.min(&7)),
            (Postgres, _) => {
                format!("timestamp({}) {} time zone", precision.min(&6), if *zone { "with" } else { "without" })
            }
            // Its timestamp is stored in UTC.
            (MySql, _) => format!("{}({})", if *zone { "timestamp" } else { "datetime" }, precision.min(&6)),
            (Oracle, _) => format!("TIMESTAMP({}){}", precision.min(&9), if *zone { " WITH TIME ZONE" } else { "" }),
        }),
        Uuid => fixed(match engine {
            SqlServer => "uniqueidentifier",
            Postgres => "uuid",
            MySql => "char(36)",
            Oracle => "RAW(16)",
        }),
        Json => fixed(match engine {
            SqlServer => "nvarchar(max)",
            Postgres => "jsonb",
            MySql => "json",
            Oracle => "CLOB",
        }),
        Xml => fixed(match engine {
            SqlServer | Postgres => "xml",
            MySql => "longtext",
            Oracle => "XMLTYPE",
        }),
        Choice => translated(engine, &Text(Some(255), false)),
        Other(_) => None,
    }
}

/// Collation and numbering, which are one text in the structure of SQL Server.
fn collation_and_seed(c: &Column) -> (&str, &str) {
    match c.extra.rfind('(').filter(|_| c.automatic && c.extra.ends_with(')')) {
        Some(at) => (c.extra[..at].trim(), &c.extra[at..]),
        None => (&c.extra, "(1,1)"),
    }
}

impl Sync<'_> {
    fn crosses(&self) -> bool {
        self.rules.left != self.rules.right
    }

    /// A new name in the upper or lower case that is usual for the engine, which spares the quotes.
    fn fold(&self, name: &str) -> String {
        match self.engine {
            Engine::Oracle if self.crosses() => name.to_uppercase(),
            Engine::Postgres if self.crosses() => name.to_lowercase(),
            _ => name.into(),
        }
    }

    /// The schema of the target that stands for one of the source.
    fn schema(&self, schema: &str) -> String {
        if let Some(from) = self.from.filter(|o| o.schema == schema) {
            if let Some(to) = self.to {
                return to.schema.clone();
            }
            if let Some(only) = &self.target.schema {
                return only.clone();
            }
            debug_assert_eq!(from.schema, schema);
        }
        if self.crosses() && (schema == default_schema(self.source.engine) || self.source.engine.schema_is_database()) {
            return default_schema(self.engine).into();
        }
        self.fold(schema)
    }

    fn column(&self, have: Option<&Table>, name: &str) -> String {
        let known = have.and_then(|t| t.columns.iter().find(|c| self.rules.same_name(&c.name, name)));
        known.map_or_else(|| self.fold(name), |c| c.name.clone())
    }

    fn target_table(&self, schema: &str, name: &str) -> Option<&Object> {
        let tables = || self.target.objects.iter().filter(|o| o.kind == ObjectKind::Table && self.rules.same_name(&o.name, name));
        tables().find(|o| self.rules.same_name(&o.schema, schema)).or_else(|| tables().next().filter(|_| self.crosses()))
    }

    /// Schema and name of the object that the script is about, as the target has or gets them.
    fn place(&self) -> (String, String) {
        match (self.to, self.from) {
            (Some(o), _) => (o.schema.clone(), o.name.clone()),
            (None, Some(o)) => (self.schema(&o.schema), self.fold(&o.name)),
            (None, None) => Default::default(),
        }
    }

    fn create_schema(&self, schema: &str) -> String {
        let is_there = schema == default_schema(self.engine) || self.target.objects.iter().any(|o| o.schema == schema);
        let name = ident(self.engine, schema);
        match self.engine {
            _ if is_there || self.target.schema.is_some() => String::new(),
            Engine::SqlServer => format!(
                "IF SCHEMA_ID(N{}) IS NULL EXEC (N{});\nGO\n",
                quote_text(schema),
                quote_text(&format!("CREATE SCHEMA {name}"))
            ),
            Engine::Postgres => format!("CREATE SCHEMA IF NOT EXISTS {name};\n"),
            _ => String::new(),
        }
    }

    /// The name of a constraint or an index in the target; empty for one that the server shall make up.
    fn part_name(&self, name: &str) -> String {
        if is_made_up(self.source.engine, name) {
            return String::new();
        }
        let table = self.place().1;
        // Others only want them to be unique within a table.
        let is_shared = self.crosses() && matches!(self.engine, Engine::Postgres | Engine::Oracle);
        if is_shared && !name.to_lowercase().contains(&table.to_lowercase()) {
            return self.fold(&format!("{table}_{name}"));
        }
        self.fold(name)
    }

    /// The index with the names of the target.
    fn local_index(&self, have: Option<&Table>, index: &Index) -> Index {
        Index {
            name: self.part_name(&index.name),
            columns: index.columns.iter().map(|(name, down)| (self.column(have, name), *down)).collect(),
            included: match self.crosses() && !matches!(self.engine, Engine::SqlServer | Engine::Postgres) {
                true => Vec::new(),
                false => index.included.iter().map(|name| self.column(have, name)).collect(),
            },
            extra: if self.crosses() { String::new() } else { index.extra.clone() },
            ..index.clone()
        }
    }

    fn local_key(&self, have: Option<&Table>, key: &ForeignKey) -> ForeignKey {
        let own = self.from.map_or("", |o| &o.schema);
        let schema = self.schema(if key.schema.is_empty() { own } else { &key.schema });
        let other = self.target_table(&schema, &key.table);
        let referenced = match other.map(|o| &o.content) {
            Some(Content::Table(t)) => Some(t),
            _ => None,
        };
        ForeignKey {
            name: self.part_name(&key.name),
            columns: key.columns.iter().map(|name| self.column(have, name)).collect(),
            schema: other.map_or(schema, |o| o.schema.clone()),
            table: other.map_or_else(|| self.fold(&key.table), |o| o.name.clone()),
            referenced: key.referenced.iter().map(|name| self.column(referenced, name)).collect(),
            ..key.clone()
        }
    }

    /// The type in the language of the target.
    fn column_type(&self, c: &Column, script: &mut Script) -> String {
        if !self.crosses() {
            return c.ty.clone();
        }
        let known = translated(self.engine, &meaning(self.source.engine, &c.ty));
        known.unwrap_or_else(|| {
            script.note(format!("{}: there is no type here like {}. Choose one.", c.name, c.ty));
            c.ty.clone()
        })
    }

    /// The default in the language of the target; `ty` is its type.
    fn default(&self, c: &Column, ty: &str, script: &mut Script) -> String {
        if !self.crosses() || c.default.is_empty() {
            return c.default.clone();
        }
        let value = plain_default(&c.default);
        let meaning = meaning(self.engine, ty);
        let precision = if let Meaning::Timestamp { precision, .. } = meaning { precision } else { 0 };
        let is_number = value.parse::<f64>().is_ok();
        let text = match (value.as_str(), self.engine) {
            ("now", Engine::SqlServer) => "sysdatetime()".into(),
            ("now", Engine::Postgres) => "now()".into(),
            ("now", Engine::MySql) if meaning == Meaning::Date => "(CURRENT_DATE)".into(),
            ("now", Engine::MySql) if precision > 0 => format!("CURRENT_TIMESTAMP({precision})"),
            ("now", Engine::MySql) => "CURRENT_TIMESTAMP".into(),
            ("now", Engine::Oracle) => if ty == "DATE" { "SYSDATE" } else { "SYSTIMESTAMP" }.into(),
            ("uuid", Engine::SqlServer) => "newid()".into(),
            ("uuid", Engine::Postgres) => "gen_random_uuid()".into(),
            ("uuid", Engine::MySql) => "(uuid())".into(),
            ("uuid", Engine::Oracle) => "SYS_GUID()".into(),
            _ if is_number && self.engine == Engine::Postgres && meaning == Meaning::Bool => {
                if value.parse() == Ok(0.) { "false" } else { "true" }.into()
            }
            _ if is_number && matches!(meaning, Meaning::Text(..)) => format!("'{value}'"),
            _ if is_number || value.starts_with('\'') => value.clone(),
            _ => {
                script.note(format!("{}: the default is not translated: {}", c.name, c.default));
                return String::new();
            }
        };
        let is_large = matches!(meaning, Meaning::Text(None, _) | Meaning::Binary(None, _) | Meaning::Json);
        if self.engine == Engine::MySql && is_large && !text.starts_with('(') { format!("({text})") } else { text }
    }

    /// A column as `CREATE TABLE` and `ADD` write it.
    fn definition(&self, have: Option<&Table>, c: &Column, script: &mut Script) -> String {
        let engine = self.engine;
        let name = ident(engine, &self.column(have, &c.name));
        let null = if c.nullable { "NULL" } else { "NOT NULL" };
        let is_computed = !c.computed.is_empty();
        if is_computed && !self.crosses() {
            return match engine {
                Engine::SqlServer => format!("{name} AS {}", c.computed),
                Engine::Postgres => format!("{name} {} GENERATED ALWAYS AS ({}) STORED", c.ty, c.computed),
                Engine::MySql => {
                    let (expression, stored) = match c.computed.strip_suffix(" STORED") {
                        Some(expression) => (expression, "STORED"),
                        None => (&*c.computed, "VIRTUAL"),
                    };
                    format!("{name} {} GENERATED ALWAYS AS ({}) {stored} {null}", c.ty, unescaped(expression))
                }
                Engine::Oracle => format!("{name} {} GENERATED ALWAYS AS ({}) VIRTUAL", c.ty, c.default),
            };
        }
        if is_computed {
            script.note(format!("{}: calculated on the other side, which is not translated: {}", c.name, c.computed));
        }
        let ty = self.column_type(c, script);
        let default = if is_computed { String::new() } else { self.default(c, &ty, script) };
        let mut parts = vec![name, ty];
        let extra = if self.crosses() { "" } else { &c.extra };
        match engine {
            Engine::SqlServer => {
                let (collation, seed) = if self.crosses() { ("", "(1,1)") } else { collation_and_seed(c) };
                parts.push(collation.into());
                if c.automatic {
                    parts.push(format!("IDENTITY{seed}"));
                }
                parts.push(null.into());
                if !default.is_empty() {
                    parts.push(format!("{}DEFAULT {default}", constraint(engine, &self.default_name(c))));
                }
            }
            Engine::Postgres | Engine::Oracle => {
                parts.push(extra.into());
                if c.automatic {
                    parts.push("GENERATED BY DEFAULT AS IDENTITY".into());
                } else if !default.is_empty() {
                    parts.push(format!("DEFAULT {default}"));
                }
                if !c.nullable {
                    parts.push(null.into());
                }
            }
            Engine::MySql => {
                parts.push(null.into());
                if c.automatic {
                    parts.push("AUTO_INCREMENT".into());
                } else if !default.is_empty() {
                    parts.push(format!("DEFAULT {default}"));
                }
                parts.push(extra.into());
            }
        }
        parts.retain(|part| !part.is_empty());
        parts.join(" ")
    }

    fn default_name(&self, c: &Column) -> String {
        if self.crosses() || is_made_up(Engine::SqlServer, &c.default_name) { String::new() } else { c.default_name.clone() }
    }

    fn create_table(&self, want: &Table) -> String {
        let (engine, (schema, name)) = (self.engine, self.place());
        let full = full_name(engine, &schema, &name);
        let mut script = Script::default();
        let mut lines: Vec<String> = want.columns.iter().map(|c| self.definition(None, c, &mut script)).collect();
        let (mut later, mut indexes) = (Script::default(), Vec::new());
        for index in &want.indexes {
            let local = self.local_index(None, index);
            // MySQL wants the key of a column that it numbers at once.
            if index.kind == IndexKind::Primary || engine == Engine::MySql && self.is_simple(index, &local, &mut later) {
                lines.push(inline_index(engine, want.columns.iter().map(|c| self.column(None, &c.name)), &local));
            } else if engine != Engine::MySql {
                indexes.push((index, local));
            }
        }
        script.add(format!("CREATE TABLE {full} (\n    {}\n)", lines.join(",\n    ")));
        script.0.append(&mut later.0);
        for (index, local) in indexes {
            self.add_index(&full, want, index, &local, &mut script);
        }
        for check in &want.checks {
            self.add_check(&full, check, &mut script);
        }
        for key in &want.foreign_keys {
            self.add_key(&full, &self.local_key(None, key), &mut script);
        }
        let mut out = self.create_schema(&schema) + &script.finish(engine);
        for trigger in &want.triggers {
            out += &self.create_trigger(&schema, &full, trigger, false);
        }
        out
    }

    /// Whether the index can be written in this engine. Says so in the script when not.
    fn is_simple(&self, index: &Index, local: &Index, script: &mut Script) -> bool {
        let shown = if local.name.is_empty() { "An index" } else { &local.name };
        let is_strange = |name: &str| name == "(expression)" || name.starts_with("SYS_NC");
        let problem = if self.crosses() && !index.filter.is_empty() {
            format!("is only for a part of the rows, which is not translated: {}", index.filter)
        } else if index.columns.iter().any(|(name, _)| is_strange(name) || self.crosses() && name.contains('(')) {
            "is on an expression, which is not in this script.".into()
        } else if matches!(index.extra.as_str(), "XML" | "SPATIAL") && self.engine == Engine::SqlServer {
            "is an XML or spatial index, which is not in this script.".into()
        } else {
            return true;
        };
        script.note(format!("{shown} {problem}"));
        false
    }

    fn add_index(&self, full: &str, columns_of: &Table, index: &Index, local: &Index, script: &mut Script) {
        if self.is_simple(index, local, script) {
            let columns = columns_of.columns.iter().map(|c| self.column(None, &c.name));
            script.add(index_statement(self.engine, full, columns, local));
        }
    }

    fn add_check(&self, full: &str, check: &Rule, script: &mut Script) {
        if self.crosses() {
            return script.note(format!("The check {} is not translated: {}", check.name, check.source));
        }
        let name = constraint(self.engine, &self.part_name(&check.name));
        let source = check_source(self.engine, check);
        script.add(format!("ALTER TABLE {full} ADD {name}{source}"));
    }

    /// `key` has the names of the target.
    fn add_key(&self, full: &str, key: &ForeignKey, script: &mut Script) {
        let engine = self.engine;
        let is_itself = self.place() == (key.schema.clone(), key.table.clone());
        if !is_itself && self.target_table(&key.schema, &key.table).is_none() {
            script.note(format!("Needs the table {}, which is not there yet.", full_name(engine, &key.schema, &key.table)));
        }
        script.add(key_statement(engine, full, key));
    }

    fn create_trigger(&self, schema: &str, full: &str, trigger: &Rule, exists: bool) -> String {
        if self.crosses() {
            return format!("-- The trigger {} is not translated.\n", trigger.name);
        }
        let (engine, name) = (self.engine, &trigger.name);
        if trigger.source.trim().is_empty() {
            return format!("-- The trigger {name} is encrypted or not visible to you.\n");
        }
        let source = self.moved(&trigger.source);
        let source = source.trim();
        let drop = if exists { drop_trigger(engine, schema, full, name) } else { String::new() };
        match engine {
            Engine::SqlServer => format!("GO\n{}\nGO\n", if exists { or_alter(source) } else { source.into() }),
            Engine::Postgres => format!("{drop}{source};\n"),
            Engine::MySql => {
                let (event, body) = source.split_once('\n').unwrap_or((source, ""));
                let create = format!("CREATE TRIGGER {} {event} ON {full} FOR EACH ROW\n{body}", ident(engine, name));
                drop + &mysql_catalog::delimited(&create)
            }
            Engine::Oracle => format!("CREATE OR REPLACE {source}\n/\n"),
        }
    }

    /// A source in which the names of the schema of the object are those of the target.
    fn moved(&self, source: &str) -> String {
        let Some(from) = self.from else { return source.into() };
        let schema = self.schema(&from.schema);
        if schema == from.schema {
            return source.into();
        }
        let with = if self.engine.schema_is_database() { String::new() } else { format!("{}.", ident(self.engine, &schema)) };
        source.lines().map(|line| replace_schema(line, &from.schema, &with) + "\n").collect()
    }

    /// Foreign keys of other tables to this one.
    fn incoming(&self) -> Vec<(&Object, &ForeignKey)> {
        let Some(to) = self.to else { return Vec::new() };
        let mut found = Vec::new();
        for o in self.target.objects.iter().filter(|o| !std::ptr::eq(*o, to)) {
            let Content::Table(table) = &o.content else { continue };
            let points_here = |k: &&ForeignKey| k.table == to.name && (if k.schema.is_empty() { &o.schema } else { &k.schema }) == &to.schema;
            found.extend(table.foreign_keys.iter().filter(points_here).map(|k| (o, k)));
        }
        found
    }

    fn alter_table(&self, want: &Table, have: &Table) -> String {
        let (engine, (schema, name)) = (self.engine, self.place());
        let full = full_name(engine, &schema, &name);
        let (rules, some) = (self.rules, Some(have));
        let id = |name: &str| ident(engine, name);
        let differs = |verdicts: &[super::compare::Verdict]| verdicts.iter().any(|v| v.is_difference());

        let mut added = Vec::new();
        let mut dropped: Vec<&Column> = Vec::new();
        // The column as it shall be and as it is, whether its type and whether its value changes.
        let mut changed = Vec::new();
        for (w, h) in pair_columns(rules, &want.columns, &have.columns) {
            match (w.map(|ix| &want.columns[ix]), h.map(|ix| &have.columns[ix])) {
                (Some(w), None) => added.push(w),
                (None, Some(h)) => dropped.push(h),
                (Some(w), Some(h)) => {
                    let verdicts = judge_columns(rules, w, h);
                    if !differs(&verdicts) {
                        continue;
                    }
                    if w.computed != h.computed && !self.crosses() {
                        dropped.push(h);
                        added.push(w);
                        continue;
                    }
                    let same_collation = engine != Engine::SqlServer || collation_and_seed(w).0 == collation_and_seed(h).0;
                    let retyped = verdicts[1].is_difference() || verdicts[4].is_difference() && !same_collation;
                    let extra = verdicts[4].is_difference() && engine != Engine::SqlServer;
                    changed.push((w, h, retyped || extra, verdicts[2].is_difference(), verdicts[3].is_difference()));
                }
                (None, None) => {}
            }
        }
        // Calculated ones need the others.
        added.sort_by_key(|c| !c.computed.is_empty());
        dropped.sort_by_key(|c| c.computed.is_empty());

        // What depends on a column has to go while its type changes.
        let locks = matches!(engine, Engine::SqlServer | Engine::MySql);
        let touched: BTreeSet<&str> =
            changed.iter().filter(|(_, _, retyped, null, _)| locks && (*retyped || *null)).map(|(_, h, ..)| h.name.as_str()).collect();
        let touches = |names: &[String]| names.iter().any(|n| touched.contains(n.as_str()));

        let (mut old_indexes, mut new_indexes) = (Vec::new(), Vec::new());
        for (w, h) in pair_indexes(rules, &want.indexes, &have.indexes) {
            let (w, h) = (w.map(|ix| &want.indexes[ix]), h.map(|ix| &have.indexes[ix]));
            let same = w.zip(h).is_some_and(|(w, h)| !differs(&judge_indexes(rules, w, h)));
            if same {
                let h = h.expect("both");
                let columns: Vec<String> = h.columns.iter().map(|c| c.0.clone()).chain(h.included.iter().cloned()).collect();
                if engine == Engine::SqlServer && touches(&columns) {
                    old_indexes.push(h);
                    new_indexes.push((h, h.clone()));
                }
                continue;
            }
            // MySQL makes one for every foreign key.
            let is_for_key = |i: &Index, t: &Table, e: Engine| {
                self.crosses() && e == Engine::MySql && i.kind == IndexKind::Index
                    && t.foreign_keys.iter().any(|k| rules.same_names(&k.columns, i.columns.iter().map(|c| &c.0)))
            };
            old_indexes.extend(h.filter(|i| !is_for_key(i, have, self.engine)));
            new_indexes.extend(w.filter(|i| !is_for_key(i, want, self.source.engine)).map(|i| (i, self.local_index(some, i))));
        }

        let (mut old_keys, mut new_keys) = (Vec::new(), Vec::new());
        for (w, h) in pair_foreign_keys(rules, &want.foreign_keys, &have.foreign_keys) {
            let (w, h) = (w.map(|ix| &want.foreign_keys[ix]), h.map(|ix| &have.foreign_keys[ix]));
            let own = |k: &ForeignKey| ForeignKey {
                schema: if k.schema.is_empty() { schema.clone() } else { k.schema.clone() },
                ..k.clone()
            };
            if let Some((w, h)) = w.zip(h).filter(|(w, h)| !differs(&judge_foreign_keys(rules, w, h))) {
                let _ = w;
                let is_itself = h.table == name && touches(&h.referenced);
                if touches(&h.columns) || is_itself {
                    old_keys.push((full.clone(), h));
                    new_keys.push((full.clone(), own(h)));
                }
                continue;
            }
            old_keys.extend(h.map(|h| (full.clone(), h)));
            new_keys.extend(w.map(|w| (full.clone(), self.local_key(some, w))));
        }
        let goes = |k: &ForeignKey| {
            old_indexes.iter().any(|i| i.kind != IndexKind::Index && i.columns.iter().map(|c| &c.0).eq(&k.referenced))
        };
        let incoming: Vec<_> = self.incoming().into_iter().filter(|(_, k)| goes(k) || touches(&k.referenced)).collect();
        for (o, key) in incoming {
            let table = full_name(engine, &o.schema, &o.name);
            let schema = if key.schema.is_empty() { o.schema.clone() } else { key.schema.clone() };
            old_keys.push((table.clone(), key));
            new_keys.push((table, ForeignKey { schema, ..key.clone() }));
        }

        let (mut old_checks, mut new_checks) = (Vec::new(), Vec::new());
        if !self.crosses() {
            for (w, h) in pair_checks(rules, &want.checks, &have.checks) {
                let (w, h) = (w.map(|ix| &want.checks[ix]), h.map(|ix| &have.checks[ix]));
                let same = w.zip(h).is_some_and(|(w, h)| squeeze(&w.source) == squeeze(&h.source));
                let is_locked = || {
                    let source = h.map_or("", |h| &h.source);
                    engine == Engine::SqlServer && touched.iter().any(|name| source.contains(&engine.quote(name)))
                };
                if !same || is_locked() {
                    old_checks.extend(h);
                    new_checks.extend(w);
                }
            }
        }

        let mut script = Script::default();
        for (table, key) in &old_keys {
            let what = if engine == Engine::MySql { "FOREIGN KEY" } else { "CONSTRAINT" };
            script.add(format!("ALTER TABLE {table} DROP {what} {}", id(&key.name)));
        }
        for check in &old_checks {
            script.add(format!("ALTER TABLE {full} DROP CONSTRAINT {}", id(&check.name)));
        }
        // MySQL gets one statement, since a numbered column and its key depend on each other.
        let mut parts: Vec<String> = Vec::new();
        for index in &old_indexes {
            match (engine, index.kind) {
                (Engine::MySql, IndexKind::Primary) => parts.push("DROP PRIMARY KEY".into()),
                (Engine::MySql, _) => parts.push(format!("DROP INDEX {}", id(&index.name))),
                (_, IndexKind::Primary | IndexKind::UniqueConstraint) => {
                    script.add(format!("ALTER TABLE {full} DROP CONSTRAINT {}", id(&index.name)));
                }
                (Engine::SqlServer, _) => script.add(format!("DROP INDEX {} ON {full}", id(&index.name))),
                _ => script.add(format!("DROP INDEX {}", full_name(engine, &schema, &index.name))),
            }
        }
        let drop_default = |c: &Column, script: &mut Script| {
            if engine == Engine::SqlServer && !c.default_name.is_empty() {
                script.add(format!("ALTER TABLE {full} DROP CONSTRAINT {}", id(&c.default_name)));
            }
        };
        let drop_column = |c: &Column, parts: &mut Vec<String>, script: &mut Script| {
            if c.computed.is_empty() {
                script.note(format!("Deletes the column {} with its data.", c.name));
            }
            drop_default(c, script);
            match engine {
                Engine::MySql => parts.push(format!("DROP COLUMN {}", id(&c.name))),
                _ => script.add(format!("ALTER TABLE {full} DROP COLUMN {}", id(&c.name))),
            }
        };
        // A table cannot be without columns in between, but a calculated one makes place for its successor.
        for c in dropped.iter().filter(|h| added.iter().any(|w| rules.same_name(&w.name, &h.name)) || !h.computed.is_empty()) {
            drop_column(c, &mut parts, &mut script);
        }
        let is_plain = |h: &&&Column| !added.iter().any(|w| rules.same_name(&w.name, &h.name)) && h.computed.is_empty();
        let last: Vec<&Column> = dropped.iter().filter(is_plain).copied().collect();
        if engine == Engine::MySql {
            for c in &last {
                drop_column(c, &mut parts, &mut script);
            }
        }

        for (w, h, retyped, null, value) in changed {
            let column = id(&h.name);
            if w.automatic != h.automatic && matches!(engine, Engine::SqlServer | Engine::Oracle) {
                script.note(format!("{}: whether the server numbers it cannot be changed; the table has to be made anew.", h.name));
            }
            if null && !w.nullable {
                script.note(format!("Fails while {} is empty in a row.", h.name));
            }
            if engine == Engine::MySql {
                parts.push(format!("MODIFY COLUMN {}", self.definition(some, w, &mut script)));
                continue;
            }
            let ty = self.column_type(w, &mut script);
            let default = if w.automatic { String::new() } else { self.default(w, &ty, &mut script) };
            let has_default = !h.default.is_empty() && !h.automatic;
            let extra = if self.crosses() { "" } else { &w.extra };
            match engine {
                Engine::SqlServer => {
                    if has_default && (retyped || null || value) {
                        drop_default(h, &mut script);
                    }
                    if retyped || null {
                        let collation = if self.crosses() { "" } else { collation_and_seed(w).0 };
                        let collation = if collation.is_empty() { String::new() } else { format!(" {collation}") };
                        // What only the other engine calls differently stays.
                        let ty = if retyped { &ty } else { &h.ty };
                        let null = if w.nullable { "NULL" } else { "NOT NULL" };
                        script.add(format!("ALTER TABLE {full} ALTER COLUMN {column} {ty}{collation} {null}"));
                    }
                    let default = if value { default } else { h.default.clone() };
                    if !default.is_empty() && !w.automatic {
                        let name = if value { self.default_name(w) } else { h.default_name.clone() };
                        script.add(format!("ALTER TABLE {full} ADD {}DEFAULT {default} FOR {column}", constraint(engine, &name)));
                    }
                }
                Engine::Postgres => {
                    let mut alter = |what: String| script.add(format!("ALTER TABLE {full} ALTER COLUMN {column} {what}"));
                    if has_default && (retyped || value) {
                        alter("DROP DEFAULT".into());
                    }
                    if h.automatic && !w.automatic {
                        // It may be numbered by a sequence, which is a default.
                        alter("DROP IDENTITY IF EXISTS".into());
                        alter("DROP DEFAULT".into());
                    }
                    if retyped {
                        let collation = if extra.is_empty() { String::new() } else { format!(" {extra}") };
                        alter(format!("TYPE {ty}{collation} USING {column}::{ty}"));
                    }
                    if null {
                        alter(format!("{} NOT NULL", if w.nullable { "DROP" } else { "SET" }));
                    }
                    if w.automatic && !h.automatic {
                        alter("ADD GENERATED BY DEFAULT AS IDENTITY".into());
                    } else if (retyped || value) && !w.automatic {
                        let default = if value { default } else { h.default.clone() };
                        if !default.is_empty() {
                            alter(format!("SET DEFAULT {default}"));
                        }
                    }
                }
                _ => {
                    let mut change = String::new();
                    if retyped {
                        change += &format!(" {ty}");
                    }
                    if value && w.automatic == h.automatic {
                        // A default cannot be removed, only be NULL.
                        change += &format!(" DEFAULT {}", if default.is_empty() { "NULL" } else { &default });
                    }
                    if null {
                        change += if w.nullable { " NULL" } else { " NOT NULL" };
                    }
                    if !change.is_empty() {
                        script.add(format!("ALTER TABLE {full} MODIFY ({column}{change})"));
                    }
                }
            }
        }
        for c in added {
            let definition = self.definition(some, c, &mut script);
            if !c.nullable && c.default.is_empty() && !c.automatic && c.computed.is_empty() && engine != Engine::MySql {
                script.note(format!("Fails if the table has rows, since {} has no default.", c.name));
            }
            match engine {
                Engine::MySql => parts.push(format!("ADD COLUMN {definition}")),
                Engine::Oracle => script.add(format!("ALTER TABLE {full} ADD ({definition})")),
                Engine::SqlServer => script.add(format!("ALTER TABLE {full} ADD {definition}")),
                Engine::Postgres => script.add(format!("ALTER TABLE {full} ADD COLUMN {definition}")),
            }
        }
        if engine != Engine::MySql {
            for c in &last {
                drop_column(c, &mut parts, &mut script);
            }
        }
        // New ones may be on new columns.
        let columns = || have.columns.iter().map(|c| c.name.clone()).chain(want.columns.iter().map(|c| self.column(some, &c.name)));
        for (index, local) in &new_indexes {
            if !self.is_simple(index, local, &mut script) {
                continue;
            }
            match engine {
                Engine::MySql => parts.push(format!("ADD {}", inline_index(engine, columns(), local))),
                _ => script.add(index_statement(engine, &full, columns(), local)),
            }
        }
        if !parts.is_empty() {
            script.add(format!("ALTER TABLE {full}\n    {}", parts.join(",\n    ")));
        }
        for check in new_checks {
            self.add_check(&full, check, &mut script);
        }
        for (table, key) in &new_keys {
            self.add_key(table, key, &mut script);
        }

        let mut triggers = String::new();
        for (w, h) in pair_triggers(rules, &want.triggers, &have.triggers) {
            match (w.map(|ix| &want.triggers[ix]), h.map(|ix| &have.triggers[ix])) {
                (Some(w), Some(h)) if self.crosses() || same_source(rules, &w.source, &h.source) => {}
                (Some(w), h) => triggers += &self.create_trigger(&schema, &full, w, h.is_some()),
                (None, Some(h)) => triggers += &drop_trigger(engine, &schema, &full, &h.name),
                (None, None) => {}
            }
        }
        script.finish(engine) + &triggers
    }

    fn drop_object(&self) -> String {
        let Some(o) = self.to else { return String::new() };
        let engine = self.engine;
        if o.kind != ObjectKind::Table {
            return format!("DROP {};\n", self.described(o));
        }
        let mut script = Script::default();
        script.note("Deletes the table with all its rows.");
        for (other, key) in self.incoming() {
            let what = if engine == Engine::MySql { "FOREIGN KEY" } else { "CONSTRAINT" };
            script.add(format!("ALTER TABLE {} DROP {what} {}", full_name(engine, &other.schema, &other.name), ident(engine, &key.name)));
        }
        script.add(format!("DROP TABLE {}", full_name(engine, &o.schema, &o.name)));
        script.finish(engine)
    }

    /// Kind and name for `DROP`.
    fn described(&self, o: &Object) -> String {
        let source = match &o.content {
            Content::Source(Some(source)) => source.to_uppercase(),
            _ => String::new(),
        };
        let noun = match o.kind {
            ObjectKind::Table => "TABLE",
            ObjectKind::View if source.contains("CREATE MATERIALIZED VIEW") => "MATERIALIZED VIEW",
            ObjectKind::View => "VIEW",
            ObjectKind::Procedure => "PROCEDURE",
            ObjectKind::TableFunction | ObjectKind::ScalarFunction => "FUNCTION",
            ObjectKind::Package => "PACKAGE",
            ObjectKind::Synonym => "SYNONYM",
            ObjectKind::Sequence => "SEQUENCE",
            ObjectKind::Type if source.starts_with("CREATE DOMAIN") => "DOMAIN",
            ObjectKind::Type => "TYPE",
        };
        // PostgreSQL tells routines apart by their arguments.
        let (name, arguments) = match o.name.find('(').filter(|_| self.engine == Engine::Postgres) {
            Some(at) => o.name.split_at(at),
            None => (o.name.as_str(), ""),
        };
        format!("{noun} {}{arguments}", full_name(self.engine, &o.schema, name))
    }

    /// Creates what is not a table, in place of the one that is there.
    fn replace_source(&self, source: Option<&str>) -> String {
        let Some(from) = self.from else { return String::new() };
        let engine = self.engine;
        if self.crosses() {
            let (l, r) = (self.source.engine.label(), engine.label());
            return format!("-- {} is not translated from {l} to {r}.\n", from.name);
        }
        let Some(source) = source else {
            return format!("-- The definition of {} is encrypted or not visible to you.\n", from.name);
        };
        let source = self.moved(source);
        let source = source.trim();
        let drop = self.to.map(|o| format!("DROP {};\n", self.described(o))).unwrap_or_default();
        let schema = self.create_schema(&self.place().0);
        let is_code = matches!(
            from.kind,
            ObjectKind::View | ObjectKind::Procedure | ObjectKind::ScalarFunction | ObjectKind::TableFunction
        );
        let body = match engine {
            Engine::SqlServer if is_code && self.to.is_some() => or_alter(source) + "\n",
            Engine::SqlServer if self.to.is_some() => format!("{drop}GO\n{source}\n"),
            Engine::Postgres if is_code && from.kind != ObjectKind::View => format!("{source}\n"),
            Engine::Oracle => {
                let name = ident(engine, &from.name);
                match from.kind {
                    ObjectKind::View => format!("CREATE OR REPLACE VIEW {name} AS\n{};\n", source.trim_end_matches(';')),
                    ObjectKind::Synonym => format!("CREATE OR REPLACE SYNONYM {name} {source};\n"),
                    ObjectKind::Sequence => format!("{drop}CREATE SEQUENCE {name} {source};\n"),
                    _ => oracle_units(source),
                }
            }
            // Its columns could not be changed otherwise.
            _ => format!("{drop}{source}\n"),
        };
        schema + &body
    }
}

/// A package or type and its body come as one text.
fn oracle_units(source: &str) -> String {
    let mut out = String::new();
    for (ix, line) in source.lines().enumerate() {
        let start = line.trim_start().to_uppercase();
        let is_body = start.starts_with("PACKAGE BODY") || start.starts_with("TYPE BODY");
        if ix > 0 && is_body {
            out += "/\n";
        }
        if ix == 0 || is_body {
            out += "CREATE OR REPLACE ";
        }
        out += line;
        out.push('\n');
    }
    out + "/\n"
}

/// MySQL shows quotes in expressions with a backslash.
fn unescaped(expression: &str) -> String {
    expression.replace("\\'", "'")
}

fn check_source(engine: Engine, check: &Rule) -> String {
    match engine {
        Engine::Postgres => check.source.clone(),
        Engine::MySql => format!("CHECK ({})", unescaped(&check.source)),
        _ => format!("CHECK ({})", squeeze_ends(&check.source)),
    }
}

/// Without the parentheses that SQL Server puts around it.
fn squeeze_ends(source: &str) -> &str {
    super::compare::strip_parentheses(source)
}

fn key_statement(engine: Engine, full: &str, key: &ForeignKey) -> String {
    let action = |event: &str, action: &str| match (engine, action) {
        (_, "" | "NO ACTION") => String::new(),
        (Engine::SqlServer | Engine::Oracle, "RESTRICT") => String::new(),
        _ => format!(" ON {event} {action}"),
    };
    let on_update = if engine == Engine::Oracle { String::new() } else { action("UPDATE", &key.on_update) };
    format!(
        "ALTER TABLE {full} ADD {}FOREIGN KEY ({}) REFERENCES {} ({}){}{on_update}",
        constraint(engine, &key.name),
        list(engine, &key.columns),
        full_name(engine, &key.schema, &key.table),
        list(engine, &key.referenced),
        action("DELETE", &key.on_delete),
    )
}

fn index_columns(engine: Engine, columns: impl Iterator<Item = String>, index: &Index) -> String {
    let known: Vec<String> = columns.collect();
    let write = |(name, down): &(String, bool)| {
        let is_column = known.contains(name);
        // The first characters of a column in MySQL.
        let start = name.rsplit_once('(').filter(|(column, _)| engine == Engine::MySql && known.iter().any(|k| k == column));
        let text = match start {
            _ if is_column => ident(engine, name),
            Some((column, length)) => format!("{}({length}", ident(engine, column)),
            None => format!("({name})"),
        };
        text + if *down { " DESC" } else { "" }
    };
    index.columns.iter().map(write).collect::<Vec<_>>().join(", ")
}

/// A key or an index within `CREATE TABLE`, or behind `ADD`.
fn inline_index(engine: Engine, columns: impl Iterator<Item = String>, index: &Index) -> String {
    let columns = index_columns(engine, columns, index);
    let name = ident(engine, &index.name);
    match (engine, index.kind) {
        (Engine::MySql, IndexKind::Primary) => format!("PRIMARY KEY ({columns})"),
        (Engine::MySql, IndexKind::Index) if matches!(index.extra.as_str(), "FULLTEXT" | "SPATIAL") => {
            format!("{} INDEX {name} ({columns})", index.extra)
        }
        (Engine::MySql, IndexKind::Index) => format!("INDEX {name} ({columns})"),
        (Engine::MySql, _) => {
            let name = if index.name.is_empty() { String::new() } else { format!("{name} ") };
            format!("UNIQUE INDEX {name}({columns})")
        }
        (_, kind) => {
            let what = if kind == IndexKind::Primary { "PRIMARY KEY" } else { "UNIQUE" };
            let extra = if engine == Engine::SqlServer && !index.extra.is_empty() { format!(" {}", index.extra) } else { String::new() };
            format!("{}{what}{extra} ({columns})", constraint(engine, &index.name))
        }
    }
}

fn index_statement(engine: Engine, full: &str, columns: impl Iterator<Item = String>, index: &Index) -> String {
    if matches!(index.kind, IndexKind::Primary | IndexKind::UniqueConstraint) {
        return format!("ALTER TABLE {full} ADD {}", inline_index(engine, columns, index));
    }
    let name = ident(engine, &index.name);
    let unique = if index.kind == IndexKind::UniqueIndex { "UNIQUE " } else { "" };
    let filter = if index.filter.is_empty() { String::new() } else { format!(" WHERE {}", index.filter) };
    let (mut kind, mut method) = (String::new(), String::new());
    match engine {
        Engine::SqlServer if index.extra.contains("COLUMNSTORE") => {
            let names = if index.extra.starts_with("CLUSTERED") { String::new() } else { format!(" ({})", list(engine, &index.included)) };
            return format!("CREATE {} INDEX {name} ON {full}{names}{filter}", index.extra);
        }
        Engine::SqlServer if !index.extra.is_empty() => kind = format!("{} ", index.extra),
        Engine::Oracle if index.extra == "BITMAP" => kind = "BITMAP ".into(),
        Engine::Postgres if !index.extra.is_empty() => method = format!("USING {} ", index.extra),
        _ => {}
    }
    let included = if index.included.is_empty() { String::new() } else { format!(" INCLUDE ({})", list(engine, &index.included)) };
    format!("CREATE {unique}{kind}INDEX {name} ON {full} {method}({}){included}{filter}", index_columns(engine, columns, index))
}

fn drop_trigger(engine: Engine, schema: &str, full: &str, name: &str) -> String {
    match engine {
        Engine::Postgres => format!("DROP TRIGGER {} ON {full};\n", ident(engine, name)),
        _ => format!("DROP TRIGGER {};\n", full_name(engine, schema, name)),
    }
}

/// `CREATE OR ALTER` for the first `CREATE`, which keeps the permissions of the object. Needs SQL Server 2016 SP1.
fn or_alter(source: &str) -> String {
    let mut at = 0;
    loop {
        let rest = &source[at..];
        let trimmed = rest.trim_start();
        at += rest.len() - trimmed.len();
        let line = trimmed.find('\n').map_or(trimmed.len(), |end| end + 1);
        let word = trimmed.split_whitespace().next().unwrap_or_default().to_uppercase();
        if trimmed.starts_with("/*") {
            at += trimmed.find("*/").map_or(trimmed.len(), |end| end + 2);
        } else if trimmed.starts_with("--") || word == "SET" || word == "GO" {
            at += line;
        } else {
            let is_plain = word == "CREATE" && !trimmed[6..].trim_start().to_uppercase().starts_with("OR ");
            return if is_plain { format!("{}CREATE OR ALTER{}", &source[..at], &trimmed[6..]) } else { source.into() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::compare::compare_types;

    #[test]
    fn translated_types_mean_the_same() {
        let types = [
            (Engine::SqlServer, "tinyint,smallint,int,bigint,decimal(18,2),money,real,float,bit,char(3),nvarchar(50),varchar(max),\
             varbinary(20),binary(16),varbinary(max),date,time(7),datetime,datetime2(7),datetimeoffset(7),uniqueidentifier,xml"),
            (Engine::Postgres, "smallint,integer,bigint,numeric(18\u{1},2),numeric,real,double precision,boolean,character(3),\
             character varying(50),text,bytea,date,timestamp without time zone,timestamp with time zone,uuid,jsonb"),
            (Engine::MySql, "tinyint(1),tinyint unsigned,int,int unsigned,bigint,decimal(18\u{1},2),float,double,char(3),varchar(50),\
             longtext,varbinary(20),longblob,date,datetime,timestamp,json"),
            (Engine::Oracle, "NUMBER(10),NUMBER(18\u{1},2),NUMBER,NUMBER(1),BINARY_FLOAT,BINARY_DOUBLE,VARCHAR2(50 CHAR),CLOB,RAW(16),BLOB,\
             DATE,TIMESTAMP(6),TIMESTAMP(6) WITH TIME ZONE,CHAR(3)"),
        ];
        for (from, all) in types {
            // Commas within a type are not between two.
            let mut depth = 0;
            let split = all.split(|c: char| {
                depth += i32::from(c == '(') - i32::from(c == ')');
                c == ',' && depth == 0
            });
            for ty in split.map(|t| t.trim().replace('\u{1}', "")) {
                let meant = meaning(from, &ty);
                for to in [Engine::SqlServer, Engine::Postgres, Engine::MySql, Engine::Oracle] {
                    let Some(other) = translated(to, &meant) else {
                        assert!(ty.starts_with("time") && to == Engine::Oracle, "{ty} in {to:?}");
                        continue;
                    };
                    let verdict = compare_types(Rules { left: from, right: to, schemas: None }, &ty, &other);
                    assert!(!verdict.is_difference(), "{from:?} {ty} is not {to:?} {other}");
                }
            }
        }
    }

    fn table(schema: &str, name: &str, columns: &[(&str, &str)]) -> Object {
        let column = |(name, ty): &(&str, &str)| Column { name: (*name).into(), ty: (*ty).into(), nullable: true, ..Default::default() };
        let table = Table { columns: columns.iter().map(column).collect(), ..Default::default() };
        Object { schema: schema.into(), name: name.into(), kind: ObjectKind::Table, content: Content::Table(table) }
    }

    #[test]
    fn a_table_is_changed_step_by_step_and_translated() {
        let mut left = Structure { engine: Engine::SqlServer, schema: None, objects: vec![table("dbo", "Pet", &[("Id", "int"), ("Name", "nvarchar(50)")])] };
        let Content::Table(t) = &mut left.objects[0].content else { unreachable!() };
        t.columns[0].nullable = false;
        t.indexes.push(Index { name: "PK__Pet__3214EC07DF19CC97".into(), kind: IndexKind::Primary, columns: vec![("Id".into(), false)], ..Default::default() });
        t.checks.push(Rule { name: "CK".into(), source: "([Id]>(0))".into() });
        let empty = |engine, schema: Option<&str>| Structure { engine, schema: schema.map(Into::into), objects: Vec::new() };

        let c = Comparison::new(left.clone(), empty(Engine::Oracle, Some("APP")));
        assert_eq!(
            c.script(&c.pairs[0], Side::Right),
            "CREATE TABLE PET (\n    ID NUMBER(10) NOT NULL,\n    NAME VARCHAR2(50 CHAR),\n    PRIMARY KEY (ID)\n);\n\
             -- The check CK is not translated: ([Id]>(0))\n"
        );
        assert_eq!(c.script(&c.pairs[0], Side::Left), "-- Deletes the table with all its rows.\nDROP TABLE dbo.Pet;\n");

        let mut right = left.clone();
        let Content::Table(t) = &mut right.objects[0].content else { unreachable!() };
        t.columns[0].ty = "bigint".into();
        t.columns[1].name = "Old".into();
        let c = Comparison::new(left, right);
        assert_eq!(
            c.script(&c.pairs[0], Side::Right),
            "SET XACT_ABORT ON;\nBEGIN TRANSACTION;\n\
             ALTER TABLE dbo.Pet DROP CONSTRAINT CK;\n\
             ALTER TABLE dbo.Pet DROP CONSTRAINT PK__Pet__3214EC07DF19CC97;\n\
             ALTER TABLE dbo.Pet ALTER COLUMN Id int NOT NULL;\n\
             ALTER TABLE dbo.Pet ADD Name nvarchar(50) NULL;\n\
             -- Deletes the column Old with its data.\n\
             ALTER TABLE dbo.Pet DROP COLUMN Old;\n\
             ALTER TABLE dbo.Pet ADD CONSTRAINT PK__Pet__3214EC07DF19CC97 PRIMARY KEY (Id);\n\
             ALTER TABLE dbo.Pet ADD CONSTRAINT CK CHECK ([Id]>(0));\n\
             COMMIT;\n"
        );
    }

    #[test]
    fn sources_are_altered_in_place() {
        assert_eq!(
            or_alter("SET ANSI_NULLS OFF;\nGO\n-- CREATE it\n/* CREATE */ create view v AS SELECT 1"),
            "SET ANSI_NULLS OFF;\nGO\n-- CREATE it\n/* CREATE */ CREATE OR ALTER view v AS SELECT 1"
        );
        assert_eq!(or_alter("CREATE OR ALTER VIEW v"), "CREATE OR ALTER VIEW v");
        assert_eq!(
            oracle_units("PACKAGE p AS\nEND;\nPACKAGE BODY p AS\nEND;"),
            "CREATE OR REPLACE PACKAGE p AS\nEND;\n/\nCREATE OR REPLACE PACKAGE BODY p AS\nEND;\n/\n"
        );
    }
}
