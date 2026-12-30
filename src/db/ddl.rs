//! Scripts that create or drop existing objects, in an order in which they can run.

use std::collections::{HashMap, HashSet};

use super::{
    ResultSet,
    catalog::{Catalog, DbColumn, DbObject, ObjectKind},
    engine::Engine,
    mssql_ddl, mysql_catalog, oracle_catalog, pg_ddl,
};
use crate::complete;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScriptOptions {
    pub create: bool,
    /// Drops the objects first, if they exist.
    pub drop: bool,
    /// Creates the schemas of the objects if they are missing.
    pub schemas: bool,
}

/// What it takes to create and drop one object. Every text ends its own statements.
#[derive(Debug, Default)]
pub(super) struct Piece {
    pub create: String,
    /// Foreign keys and triggers. They run after all objects exist.
    pub late: String,
    /// Removes what would keep other objects from being dropped: foreign keys, and triggers in PostgreSQL.
    pub release: String,
    /// What `DROP` needs instead of the kind and the name, such as the arguments of a function.
    pub signature: Option<String>,
}

/// A row of metadata. NULL reads as an empty text.
pub(super) struct Row(Vec<Option<String>>);

impl Row {
    pub fn text(&self, column: usize) -> &str {
        self.get(column).unwrap_or_default()
    }

    pub fn get(&self, column: usize) -> Option<&str> {
        self.0.get(column)?.as_deref()
    }

    pub fn is(&self, column: usize) -> bool {
        self.text(column) == "1"
    }

    fn id(&self) -> i64 {
        self.text(0).parse().unwrap_or_default()
    }
}

pub(super) fn rows(set: &ResultSet) -> Vec<Row> {
    let read = |r| Row((0..set.columns.len()).map(|c| set.cell(r, c).map(str::to_string)).collect());
    (0..set.rows()).map(read).collect()
}

/// Rows by the object id in their first column.
pub(super) type ById = HashMap<i64, Vec<Row>>;

/// Servers limit the length of a statement, so many ids are asked for in parts.
const IDS_PER_QUERY: usize = 500;

const UNAVAILABLE: &str = ": the definition is encrypted or not visible to you.\n";

/// Names a missing definition instead of leaving it out silently.
pub(super) fn unavailable(name: &str) -> String {
    format!("-- {name}{UNAVAILABLE}")
}

pub(super) fn is_unavailable(source: &str) -> bool {
    source.starts_with("-- ") && source.lines().next().is_some_and(|line| UNAVAILABLE.trim_end().len() < line.len() && line.ends_with(UNAVAILABLE.trim_end()))
}

impl Catalog {
    pub(super) async fn by_id(
        &self,
        database: &str,
        ids: &[i64],
        sql: impl Fn(&str) -> String,
    ) -> Result<ById, String> {
        let mut found = ById::new();
        for ids in ids.chunks(IDS_PER_QUERY) {
            let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
            for row in rows(&self.fetch(Some(database), sql(&list)).await?) {
                found.entry(row.id()).or_default().push(row);
            }
        }
        Ok(found)
    }

    pub(super) async fn pieces(&self, database: &str, objects: &[DbObject]) -> Result<Vec<Piece>, String> {
        match self.engine {
            Engine::SqlServer => mssql_ddl::pieces(self, database, objects).await,
            Engine::Postgres => pg_ddl::pieces(self, database, objects).await,
            Engine::MySql => self.mysql_pieces(database, objects).await,
            Engine::Oracle => self.oracle_pieces(database, objects).await,
        }
    }

    /// One script for all `objects`, which come in the order that their dependencies need.
    pub async fn script(&self, database: &str, objects: &[DbObject], options: ScriptOptions) -> Result<String, String> {
        let engine = self.engine;
        let pieces = self.pieces(database, objects).await?;
        let order = creation_order(objects, &pieces);
        let guard = options.create || objects.len() > 1;
        let mut out = String::new();
        let mut add = |text: &str| {
            if !text.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        };
        let tables = objects.iter().filter(|o| o.kind == ObjectKind::Table).count();
        let unchecked = engine == Engine::MySql && tables > 1;
        if unchecked {
            add("SET FOREIGN_KEY_CHECKS = 0;\n");
        }
        if options.drop {
            if objects.len() > 1 {
                order.iter().for_each(|&ix| add(&pieces[ix].release));
            }
            let drops = order.iter().rev().map(|&ix| drop_statement(engine, &objects[ix], &pieces[ix], guard));
            add(&drops.collect::<String>());
        }
        if options.create {
            if options.schemas {
                add(&create_schemas(engine, objects));
            }
            let routines = [ObjectKind::Procedure, ObjectKind::TableFunction, ObjectKind::ScalarFunction];
            if engine == Engine::Postgres && objects.len() > 1 && objects.iter().any(|o| routines.contains(&o.kind)) {
                add("SET check_function_bodies = false;\n");
            }
            order.iter().for_each(|&ix| add(&pieces[ix].create));
            order.iter().for_each(|&ix| add(&pieces[ix].late));
        }
        if unchecked {
            add("SET FOREIGN_KEY_CHECKS = 1;\n");
        }
        Ok(out)
    }

    async fn mysql_pieces(&self, database: &str, objects: &[DbObject]) -> Result<Vec<Piece>, String> {
        let mut triggers: HashMap<String, Vec<String>> = HashMap::new();
        if objects.iter().any(|o| o.kind == ObjectKind::Table) {
            for row in rows(&self.fetch(None, mysql_catalog::triggers(database)).await?) {
                triggers.entry(row.text(0).into()).or_default().push(row.text(1).into());
            }
        }
        let mut pieces = Vec::new();
        for object in objects {
            let (sql, column) = mysql_catalog::show_create(database, object);
            let set = self.fetch(None, sql).await?;
            let create = match set.cell(0, column) {
                Some(source) => mysql_catalog::to_create(object, source),
                None => unavailable(&object.name),
            };
            let mut piece = Piece { create, ..Default::default() };
            for name in triggers.get(&*object.name).into_iter().flatten().filter(|_| object.kind == ObjectKind::Table) {
                let set = self.fetch(None, mysql_catalog::show_trigger(database, name)).await?;
                if let Some(source) = set.cell(0, 2) {
                    piece.late += &mysql_catalog::delimited(source);
                }
            }
            pieces.push(piece);
        }
        Ok(pieces)
    }

    async fn oracle_pieces(&self, database: &str, objects: &[DbObject]) -> Result<Vec<Piece>, String> {
        let mut pieces = Vec::new();
        for object in objects {
            pieces.push(if object.kind == ObjectKind::Table {
                oracle_catalog::table(object, &rows(&self.fetch(None, oracle_catalog::table_parts(database, object)).await?))
            } else {
                let set = self.fetch(None, oracle_catalog::definition(database, object)).await?;
                let create = set.cell(0, 0).map(|source| oracle_catalog::to_script(object, source));
                Piece { create: create.unwrap_or_else(|| unavailable(&object.name)), ..Default::default() }
            });
        }
        Ok(pieces)
    }

    /// The parameters of a procedure or function.
    pub async fn parameters(&self, database: &str, object: &DbObject) -> Result<Vec<Parameter>, String> {
        let sql = match self.engine {
            Engine::SqlServer => mssql_ddl::parameters(database, object.id),
            Engine::Postgres => pg_ddl::parameters(object.id),
            Engine::MySql => mysql_catalog::parameters(database, object),
            Engine::Oracle => oracle_catalog::parameters(database, object),
        };
        let read = |row: &Row| Parameter { name: row.text(0).into(), ty: row.text(1).into(), output: row.is(2) };
        Ok(rows(&self.fetch(Some(database), sql).await?).iter().map(read).collect())
    }
}

/// The name as scripts of the database write it.
pub fn script_name(engine: Engine, object: &DbObject) -> String {
    if engine.schema_is_database() {
        complete::ident(engine, &object.name)
    } else {
        complete::full_name(engine, object)
    }
}

fn noun(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Table => "TABLE",
        ObjectKind::View => "VIEW",
        ObjectKind::Procedure => "PROCEDURE",
        ObjectKind::TableFunction | ObjectKind::ScalarFunction => "FUNCTION",
        ObjectKind::Package => "PACKAGE",
        ObjectKind::Synonym => "SYNONYM",
        ObjectKind::Sequence => "SEQUENCE",
        ObjectKind::Type => "TYPE",
    }
}

pub(super) fn quote_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// `guard` keeps a missing object from being an error.
fn drop_statement(engine: Engine, object: &DbObject, piece: &Piece, guard: bool) -> String {
    let name = script_name(engine, object);
    let what = piece.signature.clone().unwrap_or_else(|| format!("{} {name}", noun(object.kind)));
    match engine {
        _ if !guard => format!("DROP {what};\n"),
        Engine::SqlServer => {
            // DROP ... IF EXISTS needs version 2016.
            let id = if object.kind == ObjectKind::Type { "TYPE_ID" } else { "OBJECT_ID" };
            format!("IF {id}(N{}) IS NOT NULL DROP {what};\n", quote_text(&name))
        }
        Engine::Postgres | Engine::MySql => {
            let (noun, name) = pg_ddl::split_signature(&what);
            format!("DROP {noun} IF EXISTS {name};\n")
        }
        Engine::Oracle => {
            let cascade = if object.kind == ObjectKind::Table { " CASCADE CONSTRAINTS" } else { "" };
            format!(
                "BEGIN\n  EXECUTE IMMEDIATE {};\nEXCEPTION WHEN OTHERS THEN\n  \
                 -- It does not exist.\n  IF SQLCODE NOT IN (-942, -1434, -2289, -4043) THEN RAISE; END IF;\nEND;\n/\n",
                quote_text(&format!("DROP {what}{cascade}"))
            )
        }
    }
}

fn create_schemas(engine: Engine, objects: &[DbObject]) -> String {
    let mut schemas: Vec<&str> = objects.iter().map(|o| &*o.schema).collect();
    schemas.sort_unstable();
    schemas.dedup();
    let create = |schema: &&str| {
        let name = complete::ident(engine, schema);
        match engine {
            Engine::SqlServer if *schema != "dbo" => {
                let create = quote_text(&format!("CREATE SCHEMA {name}"));
                format!("IF SCHEMA_ID(N{}) IS NULL EXEC (N{create});\nGO\n", quote_text(schema))
            }
            Engine::Postgres if *schema != "public" => format!("CREATE SCHEMA IF NOT EXISTS {name};\n"),
            _ => String::new(),
        }
    };
    schemas.iter().map(create).collect()
}

/// Indices of the objects, so that each comes after those its source mentions. The servers do not know all
/// dependencies, so the names in the source decide.
fn creation_order(objects: &[DbObject], pieces: &[Piece]) -> Vec<usize> {
    let rank = |kind| match kind {
        ObjectKind::Type => 0,
        ObjectKind::Sequence => 1,
        ObjectKind::Synonym => 2,
        ObjectKind::Table => 3,
        ObjectKind::ScalarFunction | ObjectKind::TableFunction => 4,
        ObjectKind::View => 5,
        ObjectKind::Package => 6,
        ObjectKind::Procedure => 7,
    };
    let mut start: Vec<usize> = (0..objects.len()).collect();
    start.sort_by_key(|&ix| (rank(objects[ix].kind), objects[ix].schema.clone(), objects[ix].name.to_lowercase()));
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for &ix in &start {
        by_name.entry(objects[ix].name.to_lowercase()).or_default().push(ix);
    }
    let needs: Vec<Vec<usize>> = (0..objects.len())
        .map(|ix| {
            let (words, called) = words(&pieces[ix].create);
            let kind = objects[ix].kind;
            let needed = |other: usize, name: &str| {
                let other = objects[other].kind;
                match kind {
                    // A column may have the name of a view, so tables only wait for what they can really use.
                    ObjectKind::Table | ObjectKind::Type => {
                        other == ObjectKind::Type || rank(other) == 4 && called.contains(name)
                    }
                    ObjectKind::Sequence | ObjectKind::Synonym => false,
                    _ => true,
                }
            };
            let mut found: Vec<usize> = words
                .iter()
                .filter_map(|w| by_name.get_key_value(w))
                .flat_map(|(name, all)| all.iter().filter(|&&o| o != ix && needed(o, name)))
                .copied()
                .collect();
            found.sort_unstable();
            found
        })
        .collect();

    let mut order = Vec::with_capacity(objects.len());
    let mut seen = vec![false; objects.len()];
    // Objects on the way down, with the next of their needs to look at.
    let mut path: Vec<(usize, usize)> = Vec::new();
    for root in start {
        if !std::mem::replace(&mut seen[root], true) {
            path.push((root, 0));
        }
        while let Some((ix, next)) = path.last_mut() {
            match needs[*ix].get(*next) {
                Some(&need) => {
                    *next += 1;
                    if !std::mem::replace(&mut seen[need], true) {
                        path.push((need, 0));
                    }
                }
                None => {
                    order.push(*ix);
                    path.pop();
                }
            }
        }
    }
    order
}

/// The names in a source in lower case, and those of them followed by a parenthesis.
fn words(source: &str) -> (HashSet<String>, HashSet<String>) {
    let (mut words, mut called) = (HashSet::new(), HashSet::new());
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '@');
    let mut rest = source;
    while let Some(first) = rest.chars().next() {
        let closing = match first {
            '[' => Some(']'),
            '"' | '`' => Some(first),
            _ => None,
        };
        let quoted = closing.and_then(|c| rest[1..].find(c).map(|end| (&rest[1..=end], end + 2)));
        let (word, length) = match quoted {
            Some((word, length)) if word.len() <= 256 && !word.contains('\n') => (word, length),
            _ if is_word(first) => {
                let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
                (&rest[..end], end)
            }
            _ => {
                rest = &rest[first.len_utf8()..];
                continue;
            }
        };
        rest = &rest[length..];
        let word = word.to_lowercase();
        if rest.trim_start().starts_with('(') {
            called.insert(word.clone());
        }
        words.insert(word);
    }
    (words, called)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Parameter {
    /// Empty where the server allows parameters without a name.
    pub name: String,
    pub ty: String,
    pub output: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Template {
    Select,
    Insert,
    Update,
    Delete,
}

/// Stands for a value to fill in. No engine accepts it, so an unfinished script changes nothing.
fn blank(name: &str, ty: &str) -> String {
    format!("<{name}, {ty}>")
}

/// A statement for `table`, a name that is ready to use.
pub fn template(engine: Engine, table: &str, columns: &[DbColumn], template: Template) -> String {
    let name = |c: &DbColumn| complete::ident(engine, &c.name);
    let list = |lines: Vec<String>| lines.join(",\n    ");
    let keys: Vec<String> = columns
        .iter()
        .filter(|c| c.primary_key)
        .map(|c| format!("{} = {}", name(c), blank(&c.name, &c.ty)))
        .collect();
    let condition = if keys.is_empty() { "<condition>".into() } else { keys.join("\n  AND ") };
    let writable = || columns.iter().filter(|c| !c.automatic);
    match template {
        Template::Select => format!("SELECT\n    {}\nFROM {table};\n", list(columns.iter().map(name).collect())),
        Template::Insert => format!(
            "INSERT INTO {table} (\n    {}\n) VALUES (\n    {}\n);\n",
            list(writable().map(name).collect()),
            list(writable().map(|c| blank(&c.name, &c.ty)).collect())
        ),
        Template::Update => format!(
            "UPDATE {table}\nSET {}\nWHERE {condition};\n",
            list(writable().filter(|c| !c.primary_key).map(|c| format!("{} = {}", name(c), blank(&c.name, &c.ty))).collect())
        ),
        Template::Delete => format!("DELETE FROM {table}\nWHERE {condition};\n"),
    }
}

/// A statement that runs a procedure or function.
pub fn call(engine: Engine, object: &DbObject, parameters: &[Parameter]) -> String {
    let name = script_name(engine, object);
    let procedure = object.kind == ObjectKind::Procedure;
    let argument = |p: &Parameter| {
        let label = if p.name.is_empty() { "value" } else { &p.name };
        let value = blank(label, &if p.output { format!("{} OUTPUT", p.ty) } else { p.ty.clone() });
        match engine {
            Engine::SqlServer if procedure && p.output => format!("{0} = {0} OUTPUT", p.name),
            Engine::SqlServer if procedure => format!("{} = {value}", p.name),
            Engine::MySql if p.output => format!("@{}", complete::ident(engine, &p.name)),
            Engine::Postgres if p.output => "NULL".into(),
            Engine::Oracle if procedure => format!("{} => {value}", complete::ident(engine, &p.name)),
            _ => value,
        }
    };
    let arguments: Vec<String> = parameters.iter().map(argument).collect();
    let listed = if arguments.is_empty() { String::new() } else { format!("\n    {}\n", arguments.join(",\n    ")) };
    match engine {
        Engine::SqlServer if procedure => {
            let outputs: Vec<&Parameter> = parameters.iter().filter(|p| p.output).collect();
            let declare: String = outputs.iter().map(|p| format!("DECLARE {} {};\n", p.name, p.ty)).collect();
            let show = outputs.iter().map(|p| format!("{0} AS {1}", p.name, engine.quote(&p.name))).collect::<Vec<_>>();
            let show = if show.is_empty() { String::new() } else { format!("SELECT {};\n", show.join(", ")) };
            format!("{declare}EXEC {name}{};\n{show}", listed.trim_end())
        }
        Engine::Oracle if procedure => format!("BEGIN\n  {name}{};\nEND;\n/\n", if listed.is_empty() { listed } else { format!("({listed})") }),
        _ if procedure => format!("CALL {name}({listed});\n"),
        _ if object.kind == ObjectKind::TableFunction => format!("SELECT *\nFROM {name}({listed});\n"),
        Engine::Oracle if listed.is_empty() => format!("SELECT {name} FROM DUAL;\n"),
        Engine::Oracle => format!("SELECT {name}({listed}) FROM DUAL;\n"),
        _ => format!("SELECT {name}({listed});\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(name: &str, kind: ObjectKind) -> DbObject {
        DbObject { schema: "dbo".into(), name: name.into(), kind, id: 1, system: false }
    }

    #[test]
    fn objects_come_after_those_they_use() {
        let made = [
            ("Total", ObjectKind::View, "CREATE VIEW Total AS SELECT * FROM [Zero Stock], Item"),
            ("Zero Stock", ObjectKind::View, "CREATE VIEW [Zero Stock] AS SELECT dbo.Tax(1) x FROM Item"),
            // A column with the name of a view, a default with a function and a type.
            ("Item", ObjectKind::Table, "CREATE TABLE Item (Total int, Rate int DEFAULT dbo.Tax (2), c Code)"),
            ("Tax", ObjectKind::ScalarFunction, "CREATE FUNCTION Tax(@x int) RETURNS int AS BEGIN RETURN @x END"),
            ("A", ObjectKind::Procedure, "CREATE PROC A AS EXEC B"),
            ("B", ObjectKind::Procedure, "CREATE PROC B AS EXEC A"),
            ("Code", ObjectKind::Type, "CREATE TYPE Code FROM int"),
        ];
        let objects: Vec<_> = made.iter().map(|(name, kind, _)| object(name, *kind)).collect();
        let pieces: Vec<_> = made.iter().map(|m| Piece { create: m.2.into(), ..Default::default() }).collect();
        let order: Vec<_> = creation_order(&objects, &pieces).into_iter().map(|ix| made[ix].0).collect();
        assert_eq!(order, ["Code", "Tax", "Item", "Zero Stock", "Total", "B", "A"]);
    }

    #[test]
    fn templates_leave_values_open() {
        let column = |name: &str, key, automatic| DbColumn {
            name: name.into(), ty: "int".into(), nullable: false, primary_key: key, automatic,
        };
        let columns = [column("Id", true, true), column("Order", false, false), column("N", false, false)];
        let make = |t| template(Engine::SqlServer, "dbo.T", &columns, t);
        assert_eq!(make(Template::Select), "SELECT\n    Id,\n    [Order],\n    N\nFROM dbo.T;\n");
        assert_eq!(make(Template::Insert), "INSERT INTO dbo.T (\n    [Order],\n    N\n) VALUES (\n    <Order, int>,\n    <N, int>\n);\n");
        assert_eq!(make(Template::Update), "UPDATE dbo.T\nSET [Order] = <Order, int>,\n    N = <N, int>\nWHERE Id = <Id, int>;\n");
        assert_eq!(make(Template::Delete), "DELETE FROM dbo.T\nWHERE Id = <Id, int>;\n");
    }

    #[test]
    fn calls_name_their_parameters() {
        let parameter = |name: &str, output| Parameter { name: name.into(), ty: "int".into(), output };
        let p = object("P", ObjectKind::Procedure);
        assert_eq!(call(Engine::SqlServer, &p, &[]), "EXEC dbo.P;\n");
        assert_eq!(
            call(Engine::SqlServer, &p, &[parameter("@a", false), parameter("@b", true)]),
            "DECLARE @b int;\nEXEC dbo.P\n    @a = <@a, int>,\n    @b = @b OUTPUT;\nSELECT @b AS [@b];\n"
        );
        assert_eq!(call(Engine::MySql, &p, &[parameter("b", true)]), "CALL P(\n    @b\n);\n");
        assert_eq!(call(Engine::Oracle, &p, &[]), "BEGIN\n  P;\nEND;\n/\n");
        let f = object("F", ObjectKind::TableFunction);
        assert_eq!(call(Engine::Postgres, &f, &[parameter("", false)]), "SELECT *\nFROM dbo.\"F\"(\n    <value, int>\n);\n");
    }

    #[test]
    fn drops_only_what_exists() {
        let t = object("T", ObjectKind::Table);
        let drop = |engine, guard| drop_statement(engine, &t, &Piece::default(), guard);
        assert_eq!(drop(Engine::SqlServer, false), "DROP TABLE dbo.T;\n");
        assert_eq!(drop(Engine::SqlServer, true), "IF OBJECT_ID(N'dbo.T') IS NOT NULL DROP TABLE dbo.T;\n");
        assert_eq!(drop(Engine::MySql, true), "DROP TABLE IF EXISTS T;\n");
        assert!(drop(Engine::Oracle, true).contains("'DROP TABLE T CASCADE CONSTRAINTS'"));
    }
}
