//! Editing query results, without UI: which table a query reads, and the statements that store a change.
//!
//! Anything that is not clearly one table with a primary key is refused, because a wrong guess would
//! change the wrong data.

use crate::{
    complete::{Kind, Token, tokenize},
    db::{
        Change, Engine,
        catalog::{DbColumn, DbObject, ObjectKind},
        result::ColumnMeta,
    },
};

/// Where a query takes its rows from.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// The table exactly as the query names it, so that an UPDATE means the same one.
    pub table: String,
    /// `[database.][schema.]name` without quotes.
    path: Vec<String>,
    items: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq)]
enum Item {
    /// `*` or `t.*`
    All,
    Column(String),
    Expression,
}

const NOT_ONE_SELECT: &str = "Run a single SELECT on its own to edit its result.";
const NOT_ONE_TABLE: &str = "Only results that come directly from one table can be edited.";

/// Words after the table that start the rest of the statement.
const CLAUSES: &[&str] = &["WHERE", "ORDER", "LIMIT", "OFFSET", "FETCH", "FOR", "OPTION"];
/// What may stand between the table and those words: hints and partitions, mostly followed by parentheses.
const TABLE_OPTIONS: &[&str] = &["WITH", "PARTITION", "USE", "FORCE", "IGNORE", "INDEX", "KEY", "TABLESAMPLE", "SAMPLE"];
/// Combining or grouping rows, or starting another statement.
const NOT_ROWS_OF_TABLE: &[&str] = &[
    "SELECT", "UNION", "INTERSECT", "EXCEPT", "MINUS", "GROUP", "HAVING", "JOIN", "APPLY", "PIVOT", "UNPIVOT", "INTO",
    "INSERT", "UPDATE", "DELETE", "MERGE", "EXEC", "EXECUTE", "DECLARE", "GO",
];
/// Values that look like a column. A column of that name would have to be quoted.
const VALUES: &[&str] = &[
    "NULL", "TRUE", "FALSE", "DEFAULT", "USER", "CURRENT_USER", "SESSION_USER", "SYSTEM_USER", "CURRENT_ROLE",
    "CURRENT_CATALOG", "CURRENT_SCHEMA", "CURRENT_DATE", "CURRENT_TIME", "CURRENT_TIMESTAMP", "LOCALTIME",
    "LOCALTIMESTAMP", "SYSDATE", "SYSTIMESTAMP", "LEVEL", "ROWNUM", "ROWID", "UID",
];

/// Words that make a script more than a query, or a query that changes something.
const ACTIONS: &[&str] = &[
    "ALTER", "BACKUP", "BEGIN", "CALL", "CLOSE", "COMMIT", "CREATE", "DBCC", "DEALLOCATE", "DECLARE", "DELETE", "DENY", "DROP",
    "EXEC", "EXECUTE", "GO", "GOTO", "GRANT", "INSERT", "INTO", "KILL", "MERGE", "OPEN", "OPENQUERY", "PRINT", "RAISERROR", "RESTORE",
    "RETURN", "REVOKE", "ROLLBACK", "SAVE", "SET", "THROW", "TRUNCATE", "UPDATE", "USE", "WAITFOR", "WHILE",
];

/// Functions known to change nothing. Others may, except in SQL Server, and stopping the query would undo that.
const HARMLESS: &[&str] = &[
    "ABS", "AVG", "CAST", "CEIL", "CEILING", "CHAR_LENGTH", "COALESCE", "CONCAT", "CONVERT", "COUNT", "DATE", "DATE_FORMAT",
    "DATE_TRUNC", "DENSE_RANK", "EXTRACT", "FIRST_VALUE", "FLOOR", "GENERATE_SERIES", "GREATEST", "GROUP_CONCAT", "IF",
    "IFNULL", "LAG", "LAST_VALUE", "LEAD", "LEAST", "LEFT", "LENGTH", "LISTAGG", "LOWER", "LTRIM", "MAX", "MIN", "MOD", "MONTH",
    "NOW", "NULLIF", "NVL", "NVL2", "POWER", "RANK", "REPLACE", "RIGHT", "ROUND", "ROW_NUMBER", "RTRIM", "STRING_AGG",
    "SUBSTR", "SUBSTRING", "SUM", "TO_CHAR", "TO_DATE", "TO_NUMBER", "TO_TIMESTAMP", "TRIM", "TRUNC", "UPPER", "YEAR",
];

/// Whether the script is one query and nothing else, so that it can be stopped early and run again without harm.
/// When in doubt it is not.
pub fn is_single_query(engine: Engine, sql: &str) -> bool {
    if engine == Engine::MySql && sql.contains("/*!") {
        return false;
    }
    let mut tokens = tokenize(engine, sql, None);
    tokens.retain(|t| !matches!(t.kind, Kind::Opaque { .. }));
    while tokens.last().is_some_and(|t| {
        t.kind == Kind::Symbol(b';')
            || (engine == Engine::SqlServer && t.is("GO"))
            || (engine == Engine::Oracle && t.kind == Kind::Symbol(b'/'))
    }) {
        tokens.pop();
    }
    let with = tokens.first().is_some_and(|t| t.is("WITH"));
    if !with && !tokens.first().is_some_and(|t| t.is("SELECT")) {
        return false;
    }
    // SQL Server needs no semicolon between statements, so a second SELECT has to be part of the first.
    let (mut depth, mut starts) = (0i32, 0);
    for (ix, t) in tokens.iter().enumerate() {
        match t.kind {
            Kind::Symbol(b'(') => {
                let called = ix.checked_sub(1).map(|ix| &tokens[ix]).filter(|t| t.is_name());
                if engine != Engine::SqlServer && called.is_some_and(|t| !t.is_any(HARMLESS)) {
                    return false;
                }
                depth += 1;
            }
            Kind::Symbol(b')') => depth -= 1,
            Kind::Symbol(b';') => return false,
            _ if t.is_any(ACTIONS) || (engine == Engine::SqlServer && t.is("IF")) => return false,
            _ if t.is("SELECT") && depth == 0 => {
                let combined = ix > 0 && tokens[ix - 1].is_any(&["UNION", "ALL", "DISTINCT", "EXCEPT", "INTERSECT", "MINUS"]);
                starts += usize::from(!combined);
            }
            _ => {}
        }
    }
    depth == 0 && starts == 1
}

/// Reads the table and the select list of a query, or says why its result cannot be edited.
pub fn source(engine: Engine, sql: &str) -> Result<Source, &'static str> {
    let is_comment = |t: &Token| {
        matches!(t.kind, Kind::Opaque { .. }) && !sql[t.range.clone()].starts_with(['\'', '"'])
    };
    // MySQL runs the contents of such comments.
    if engine == Engine::MySql && sql.contains("/*!") {
        return Err(NOT_ONE_SELECT);
    }
    let mut tokens = tokenize(engine, sql, None);
    tokens.retain(|t| !is_comment(t));
    while tokens.last().is_some_and(|t| {
        t.kind == Kind::Symbol(b';')
            || (engine == Engine::SqlServer && t.is("GO"))
            || (engine == Engine::Oracle && t.kind == Kind::Symbol(b'/'))
    }) {
        tokens.pop();
    }
    // Only what is outside of parentheses matters below.
    let mut depth = 0i32;
    let mut depths = Vec::with_capacity(tokens.len());
    for t in &tokens {
        if t.kind == Kind::Symbol(b')') {
            depth -= 1;
        }
        depths.push(depth);
        if t.kind == Kind::Symbol(b'(') {
            depth += 1;
        }
    }
    let outer = |ix: &usize| depths[*ix] == 0;
    if depth != 0 || !tokens.first().is_some_and(|t| t.is("SELECT")) || tokens.iter().any(|t| t.kind == Kind::Symbol(b';')) {
        return Err(NOT_ONE_SELECT);
    }

    let from = (1..tokens.len()).filter(outer).find(|ix| tokens[*ix].is("FROM")).ok_or(NOT_ONE_TABLE)?;
    if (1..from).filter(outer).any(|ix| tokens[ix].is("INTO")) {
        return Err(NOT_ONE_SELECT);
    }
    let mut list = 1;
    if tokens[list].is("ALL") {
        list += 1;
    }
    if tokens[list].is_any(&["DISTINCT", "UNIQUE", "DISTINCTROW"]) {
        return Err("The result of DISTINCT cannot be edited.");
    }
    if engine == Engine::SqlServer && tokens[list].is("TOP") {
        list += 1;
        // `TOP 10` or `TOP (10)`
        while list < from && (depths[list] > 0 || matches!(tokens[list].kind, Kind::Symbol(b'(' | b')') | Kind::Number)) {
            list += 1;
        }
        if tokens[list].is("PERCENT") {
            list += 1;
        }
        if tokens[list].is("WITH") {
            list += 2;
        }
    }
    let mut items = Vec::new();
    let mut start = list.min(from);
    for ix in (start..=from).filter(outer) {
        if ix == from || tokens[ix].kind == Kind::Symbol(b',') {
            items.push(item(&tokens[start..ix]));
            start = ix + 1;
        }
    }

    let mut at = from + 1;
    if engine == Engine::Postgres && tokens.get(at).is_some_and(|t| t.is("ONLY")) {
        at += 1;
    }
    let first = at;
    let mut path = Vec::new();
    loop {
        match tokens.get(at) {
            // The keyword lists hold many words that are allowed as a name.
            Some(t) if t.kind == Kind::Quoted || (t.kind == Kind::Word && !t.text.starts_with('@')) => path.push(t.text.to_string()),
            // `db..table` leaves out the schema.
            Some(t) if t.kind == Kind::Symbol(b'.') && !path.is_empty() => {
                path.push(String::new());
                at += 1;
                continue;
            }
            _ => return Err(NOT_ONE_TABLE),
        }
        at += 1;
        if tokens.get(at).is_none_or(|t| t.kind != Kind::Symbol(b'.')) {
            break;
        }
        at += 1;
    }
    let table = sql[tokens[first].range.start..tokens[at - 1].range.end].to_string();
    if tokens.get(at).is_some_and(|t| t.kind == Kind::Symbol(b'(')) {
        return Err(NOT_ONE_TABLE);
    }
    if tokens.get(at).is_some_and(|t| t.is("AS")) {
        at += 1;
    }
    if tokens.get(at).is_some_and(|t| t.is_name()) {
        at += 1;
    }
    while let Some(t) = tokens.get(at).filter(|t| depths[at] > 0 || !t.is_any(CLAUSES)) {
        let inside = depths[at] > 0 || matches!(t.kind, Kind::Symbol(b'(' | b')'));
        if !inside && !t.is_any(TABLE_OPTIONS) {
            return Err(NOT_ONE_TABLE);
        }
        at += 1;
    }
    for ix in (at..tokens.len()).filter(outer) {
        let t = &tokens[ix];
        let locks = ix > 0 && tokens[ix - 1].is("FOR");
        // `FOR XML`, `FOR JSON` and `FOR SYSTEM_TIME` return something else than the current rows.
        if (t.is_any(NOT_ROWS_OF_TABLE) && !locks) || (locks && !t.is_any(&["UPDATE", "SHARE", "NO", "KEY"])) {
            return Err(NOT_ONE_TABLE);
        }
    }
    Ok(Source { table, path, items })
}

fn item(tokens: &[Token]) -> Item {
    let mut at = 0;
    loop {
        let Some(t) = tokens.get(at) else { return Item::Expression };
        if t.kind == Kind::Symbol(b'*') {
            return if at + 1 == tokens.len() { Item::All } else { Item::Expression };
        }
        let quoted = t.kind == Kind::Quoted;
        let word = t.kind == Kind::Word && !t.text.starts_with('@');
        if !quoted && !(word && (at > 0 || !t.is_any(VALUES))) {
            return Item::Expression;
        }
        at += 1;
        if tokens.get(at).is_some_and(|t| t.kind == Kind::Symbol(b'.')) {
            at += 1;
            continue;
        }
        let name = t.text.to_string();
        return match &tokens[at..] {
            [] => Item::Column(name),
            [as_, _] if as_.is("AS") => Item::Column(name),
            [alias] if alias.is_name() => Item::Column(name),
            _ => Item::Expression,
        };
    }
}

impl Source {
    /// The database to look in: the one named in the query, or the current one.
    pub fn database(&self, engine: Engine, current: &str) -> Result<String, &'static str> {
        let (_, qualifiers) = self.path.split_last().ok_or(NOT_ONE_TABLE)?;
        let named = match (engine.schema_is_database(), qualifiers) {
            (_, []) | (false, [_]) => None,
            (true, [database]) | (false, [database, _]) => Some(database),
            _ => return Err("Tables on other servers cannot be edited."),
        };
        let named = named.map(String::as_str).filter(|n| !n.is_empty()).unwrap_or(current);
        // Unquoted names are stored in upper case there, and quoting an upper case name changes nothing.
        Ok(if engine == Engine::Oracle && named != current { named.to_uppercase() } else { named.to_string() })
    }

    /// Finds the table. Unlike for suggestions, there must be no doubt which one it is.
    pub fn resolve<'a>(&self, engine: Engine, objects: &'a [DbObject]) -> Result<&'a DbObject, &'static str> {
        let (name, qualifiers) = self.path.split_last().ok_or(NOT_ONE_TABLE)?;
        let schema = match engine.schema_is_database() {
            true => None,
            false => qualifiers.last().map(String::as_str).filter(|s| !s.is_empty()),
        };
        let candidates: Vec<&DbObject> =
            objects.iter().filter(|o| schema.is_none_or(|s| same(&o.schema, s)) && same(&o.name, name)).collect();
        let exact: Vec<&DbObject> = candidates.iter().filter(|o| *o.name == **name).copied().collect();
        let object = match (candidates.as_slice(), exact.as_slice()) {
            ([], _) => return Err("The table was not found. Temporary tables cannot be edited; a new table needs a metadata refresh (Ctrl+Shift+R)."),
            ([one], _) | (_, [one]) => *one,
            _ => return Err("There are several tables of this name. Write the schema in front of it."),
        };
        match object.kind {
            ObjectKind::Table => Ok(object),
            _ => Err("Only results of tables can be edited, not those of views."),
        }
    }
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// A result that can be edited.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    engine: Engine,
    table: String,
    /// The table's column for each result column that shows one unchanged.
    columns: Vec<Option<DbColumn>>,
    /// The table's columns that together identify a row.
    keys: Vec<DbColumn>,
    /// Why rows that are already there cannot be changed. New ones can be added all the same.
    unidentified: Option<String>,
}

/// A new value for a result column. `None` is NULL.
pub type Edit<'a> = (usize, Option<&'a str>);

impl Target {
    pub fn new(engine: Engine, source: &Source, table: &[DbColumn], shown: &[ColumnMeta]) -> Result<Self, String> {
        let find = |name: &str| -> Option<DbColumn> {
            let mut found = table.iter().filter(|c| same(&c.name, name));
            let first = found.next()?;
            if found.next().is_none() {
                return Some(first.clone());
            }
            table.iter().find(|c| *c.name == *name).cloned()
        };
        let stars = source.items.iter().filter(|i| **i == Item::All).count();
        let others = source.items.len() - stars;
        let starred = shown.len().checked_sub(others).filter(|n| if stars == 0 { *n == 0 } else { *n > 0 });
        let (Some(starred), true) = (starred, stars <= 1) else { return Err(NOT_ONE_TABLE.into()) };
        let mut columns: Vec<Option<DbColumn>> = Vec::with_capacity(shown.len());
        for item in &source.items {
            match item {
                // The server decides which columns `*` stands for, so its names are used.
                Item::All => columns.extend(shown[columns.len()..][..starred].iter().map(|c| find(&c.name))),
                Item::Column(name) => columns.push(find(name)),
                Item::Expression => columns.push(None),
            }
        }
        // A primary key, or else the numbers the server gives. Should those not be unique, saving notices
        // that more than one row was changed and undoes it.
        let mut keys: Vec<DbColumn> = table.iter().filter(|c| c.primary_key).cloned().collect();
        if keys.is_empty() {
            keys.extend(table.iter().find(|c| c.automatic).cloned());
        }
        let shows = |key: &DbColumn| columns.iter().flatten().any(|c| c.name == key.name);
        let unidentified = if keys.is_empty() {
            Some(format!("{} has no primary key, so its rows cannot be told apart. New rows can be added.", source.table))
        } else if let Some(key) = keys.iter().find(|k| class(engine, &k.ty) == Class::Unsupported) {
            Some(format!("Rows cannot be identified by a key of type {}.", key.ty))
        } else {
            let missing = keys.iter().find(|k| !shows(k));
            missing.map(|key| format!("Add the key column {} to the query to change its rows.", key.name))
        };
        Ok(Self { engine, table: source.table.clone(), columns, keys, unidentified })
    }

    /// Why the rows of the result cannot be changed or deleted.
    pub fn unidentified(&self) -> Option<&str> {
        self.unidentified.as_deref()
    }

    /// Why a cell cannot be edited. New rows have no value yet.
    pub fn refusal(&self, column: usize, value: Option<&str>) -> Option<String> {
        let Some(meta) = self.columns.get(column).and_then(Option::as_ref) else {
            return Some("This column is calculated by the query.".into());
        };
        if self.fills_in(column) {
            return Some(format!("The server fills in {}.", meta.name));
        }
        if class(self.engine, &meta.ty) == Class::Unsupported {
            return Some(format!("Values of type {} cannot be edited here.", meta.ty));
        }
        let placeholder = |v: &str| v == "<value too large to display>" || (v.starts_with('<') && v.contains(" cannot be shown: "));
        value.is_some_and(placeholder).then(|| "This value is not shown completely.".into())
    }

    /// Whether only the server can write the column.
    fn fills_in(&self, column: usize) -> bool {
        // The others accept a number of the user's too.
        self.engine == Engine::SqlServer && self.columns[column].as_ref().is_some_and(|c| c.automatic)
    }

    pub fn nullable(&self, column: usize) -> bool {
        self.columns.get(column).and_then(Option::as_ref).is_some_and(|c| c.nullable)
    }

    /// The result columns that are read again after saving, in the order of `Change::reload`.
    pub fn reloaded(&self) -> impl Iterator<Item = usize> + '_ {
        self.columns.iter().enumerate().filter(|(_, c)| c.is_some()).map(|(ix, _)| ix)
    }

    /// The new values as names and literals.
    fn assignments<'a>(&'a self, edits: &[Edit<'a>]) -> Result<Vec<Assignment<'a>>, String> {
        let mut out: Vec<Assignment> = Vec::new();
        for (ix, value) in edits {
            let c = self.columns.get(*ix).and_then(Option::as_ref).ok_or("This column is calculated by the query.")?;
            // The same column can be in the result twice.
            match out.iter().find(|a| *a.column.name == *c.name) {
                Some(other) if other.value == *value => continue,
                Some(_) => return Err(format!("{} has two different new values.", c.name)),
                None => {}
            }
            let literal = match value {
                Some(value) => literal(self.engine, &c.ty, value).map_err(|e| format!("{}: {e}", c.name))?,
                None => "NULL".into(),
            };
            out.push(Assignment { column: c, value: *value, literal });
        }
        Ok(out)
    }

    /// The condition for one row, from the literal of each key column.
    fn condition(&self, mut key: impl FnMut(&DbColumn) -> Result<String, String>) -> Result<String, String> {
        let parts = self.keys.iter().map(|c| Ok(format!("{} = {}", self.engine.quote(&c.name), key(c)?)));
        Ok(parts.collect::<Result<Vec<_>, String>>()?.join(" AND "))
    }

    /// The condition for a row of the result.
    fn stored_row<'a>(&self, current: impl Fn(usize) -> Option<&'a str>) -> Result<String, String> {
        if let Some(reason) = &self.unidentified {
            return Err(reason.clone());
        }
        self.condition(|key| self.key_literal(key, &current))
    }

    fn key_literal<'a>(&self, key: &DbColumn, current: &impl Fn(usize) -> Option<&'a str>) -> Result<String, String> {
        let ix = self.columns.iter().position(|c| c.as_ref().is_some_and(|c| c.name == key.name));
        let value = ix.and_then(current).ok_or("A key column is NULL.")?;
        literal(self.engine, &key.ty, value)
    }

    fn names(&self) -> String {
        self.columns.iter().flatten().map(|c| self.engine.quote(&c.name)).collect::<Vec<_>>().join(", ")
    }

    fn reload(&self, condition: &str) -> String {
        format!("SELECT {} FROM {} WHERE {condition}", self.names(), self.table)
    }

    /// The statements that change one row. `current` returns the values that are stored now.
    pub fn change<'a>(&'a self, current: impl Fn(usize) -> Option<&'a str>, edits: &[Edit<'a>]) -> Result<Change, String> {
        let new = self.assignments(edits)?;
        let set: Vec<String> =
            new.iter().map(|a| format!("{} = {}", self.engine.quote(&a.column.name), a.literal)).collect();
        let now = self.stored_row(&current)?;
        let then = self.condition(|key| match new.iter().find(|a| a.column.name == key.name) {
            Some(a) if a.value.is_none() => Err("The primary key cannot be NULL.".into()),
            Some(a) => Ok(a.literal.clone()),
            None => self.key_literal(key, &current),
        })?;
        Ok(Change {
            statement: format!("UPDATE {} SET {} WHERE {now}", self.table, set.join(", ")),
            reload: Some(self.reload(&then)),
        })
    }

    pub fn delete<'a>(&self, current: impl Fn(usize) -> Option<&'a str>) -> Result<Change, String> {
        Ok(Change { statement: format!("DELETE FROM {} WHERE {}", self.table, self.stored_row(current)?), reload: None })
    }

    /// Adds a row. Columns without a value get the default of the table.
    pub fn insert<'a>(&'a self, values: &[Edit<'a>]) -> Result<Change, String> {
        let new = self.assignments(values)?;
        let mut statement = format!("INSERT INTO {}", self.table);
        if new.is_empty() {
            statement += match self.engine {
                Engine::SqlServer | Engine::Postgres => " DEFAULT VALUES",
                Engine::MySql => " () VALUES ()",
                Engine::Oracle => return Err("Enter at least one value for the new row.".into()),
            };
        } else {
            let names: Vec<String> = new.iter().map(|a| self.engine.quote(&a.column.name)).collect();
            let values: Vec<&str> = new.iter().map(|a| a.literal.as_str()).collect();
            statement += &format!(" ({}) VALUES ({})", names.join(", "), values.join(", "));
        }
        if self.engine == Engine::Postgres {
            statement += &format!(" RETURNING {}", self.names());
            return Ok(Change { statement, reload: None });
        }
        let key = self.condition(|key| match new.iter().find(|a| a.column.name == key.name) {
            // MySQL takes NULL as a request for the next number.
            Some(a) if a.value.is_some() => Ok(a.literal.clone()),
            _ if key.automatic && self.engine == Engine::SqlServer => Ok(format!("CONVERT({}, SCOPE_IDENTITY())", key.ty)),
            _ if key.automatic => Ok("LAST_INSERT_ID()".into()),
            _ => Err("unknown".into()),
        });
        Ok(Change { statement, reload: key.ok().filter(|key| !key.is_empty()).map(|key| self.reload(&key)) })
    }
}

struct Assignment<'a> {
    column: &'a DbColumn,
    value: Option<&'a str>,
    literal: String,
}

/// How a value is written in SQL.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Class {
    Number,
    Text,
    /// Text in the national character set.
    National,
    /// Raw bytes shown as `0x…`.
    Bytes,
    Boolean,
    /// With the function that reads it, so that no language or date format setting matters.
    Time,
    Unsupported,
}

fn class(engine: Engine, ty: &str) -> Class {
    let ty = ty.to_lowercase();
    let base = ty.split(['(', ' ']).next().unwrap_or_default();
    match engine {
        Engine::SqlServer => match base {
            "tinyint" | "smallint" | "int" | "bigint" | "decimal" | "numeric" | "money" | "smallmoney" | "float"
            | "real" => Class::Number,
            "bit" => Class::Boolean,
            "char" | "varchar" | "text" | "nchar" | "nvarchar" | "ntext" | "sysname" | "xml" | "uniqueidentifier"
            | "json" => Class::Text,
            "binary" | "varbinary" | "image" => Class::Bytes,
            "date" | "time" | "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" => Class::Time,
            // Among them types defined by users, which may hide a date.
            _ => Class::Unsupported,
        },
        // Quoted text takes the type of the column there, in the format it was shown in.
        Engine::Postgres => Class::Text,
        Engine::MySql => match base {
            "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "decimal" | "numeric" | "float"
            | "double" | "year" | "bit" => Class::Number,
            "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => Class::Bytes,
            "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set" | "json" | "date"
            | "datetime" | "timestamp" | "time" | "uuid" | "inet4" | "inet6" => Class::Text,
            _ => Class::Unsupported,
        },
        Engine::Oracle => match base {
            "number" | "float" | "binary_float" | "binary_double" => Class::Number,
            "varchar2" | "varchar" | "char" | "clob" => Class::Text,
            "nvarchar2" | "nchar" | "nclob" => Class::National,
            "date" => Class::Time,
            _ if base.starts_with("timestamp") && !ty.contains("local") => Class::Time,
            _ => Class::Unsupported,
        },
    }
}

fn literal(engine: Engine, ty: &str, value: &str) -> Result<String, String> {
    if value.contains('\0') {
        return Err("The value contains a NUL character.".into());
    }
    let quoted = |value: &str| format!("'{}'", value.replace('\'', "''"));
    let trimmed = value.trim();
    Ok(match class(engine, ty) {
        Class::Number if is_number(trimmed) => trimmed.to_string(),
        Class::Number => return Err(format!("\"{trimmed}\" is not a number. Write decimals with a point.")),
        Class::Boolean => match trimmed.to_lowercase().as_str() {
            "1" | "true" => "1".into(),
            "0" | "false" => "0".into(),
            _ => return Err(format!("\"{trimmed}\" is not 0 or 1.")),
        },
        Class::Bytes => {
            let digits = trimmed.strip_prefix("0x").or(trimmed.strip_prefix("0X"));
            match digits.filter(|d| d.len() % 2 == 0 && d.bytes().all(|b| b.is_ascii_hexdigit())) {
                // MySQL takes a lone 0x for a name.
                Some("") if engine == Engine::MySql => "''".into(),
                Some(digits) => format!("0x{digits}"),
                None => return Err("Write bytes as 0x followed by pairs of hexadecimal digits.".into()),
            }
        }
        Class::Text => match engine {
            // Other characters would be lost without the N, and with it an index on varchar is not used.
            Engine::SqlServer if !value.is_ascii() => format!("N{}", quoted(value)),
            // Backslashes mean different things depending on server settings, except in these forms.
            Engine::Postgres if value.contains('\\') => format!("E{}", quoted(&value.replace('\\', "\\\\"))),
            Engine::MySql if value.contains('\\') => {
                let hex: String = value.bytes().map(|b| format!("{b:02X}")).collect();
                format!("CONVERT(0x{hex} USING utf8mb4)")
            }
            _ => quoted(value),
        },
        Class::National => format!("N{}", quoted(value)),
        Class::Time if engine == Engine::SqlServer => format!("CONVERT({ty}, {}, 121)", quoted(trimmed)),
        Class::Time => {
            let ty = ty.to_lowercase();
            if ty.contains("time zone") {
                format!("TO_TIMESTAMP_TZ({}, 'YYYY-MM-DD HH24:MI:SS.FF TZH:TZM')", quoted(trimmed))
            } else if ty.starts_with("timestamp") {
                format!("TO_TIMESTAMP({}, 'YYYY-MM-DD HH24:MI:SS.FF')", quoted(trimmed))
            } else {
                format!("TO_DATE({}, 'YYYY-MM-DD HH24:MI:SS')", quoted(trimmed))
            }
        }
        Class::Unsupported => return Err(format!("Values of type {ty} cannot be edited here.")),
    })
}

/// `-12`, `1.5`, `.5` or `1e-3`. Nothing else may get into a statement without quotes.
fn is_number(text: &str) -> bool {
    let text = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent.strip_prefix(['-', '+']).unwrap_or(exponent))),
        None => (text, None),
    };
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    digits(whole) && digits(fraction) && !(whole.is_empty() && fraction.is_empty())
        && exponent.is_none_or(|e| !e.is_empty() && digits(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(engine: Engine, sql: &str) -> Option<String> {
        source(engine, sql).ok().map(|s| s.table)
    }

    #[test]
    fn only_a_lone_query_may_be_stopped_early() {
        let single = |sql| is_single_query(Engine::SqlServer, sql);
        for sql in [
            "select * from t",
            "-- all\nSELECT * FROM t WHERE a = 'delete; x' ORDER BY 1 OFFSET 5 ROWS FETCH NEXT 5 ROWS ONLY;\nGO\n",
            "SELECT [set], (SELECT MAX(b) FROM u) FROM t UNION ALL SELECT 1, 2",
            "WITH a AS (SELECT 1 x), b AS (SELECT 2 y) SELECT * FROM a, b",
        ] {
            assert!(single(sql), "{sql}");
        }
        for sql in [
            "",
            "SELECT 1 SELECT 2",
            "SELECT 1; SELECT 2",
            "SELECT * INTO #t FROM u",
            "SELECT 1 UPDATE t SET a = 1",
            "WITH a AS (SELECT 1 x) SELECT * FROM f(1) DELETE t",
            "WITH a AS (SELECT 1 x) DELETE a",
            "WITH a AS (SELECT 1 x) SELECT * FROM f(1) SELECT 2",
            "SELECT 1\nGO\nSELECT 2",
            "EXEC p",
            "UPDATE t SET a = 1",
        ] {
            assert!(!single(sql), "{sql}");
        }
        assert!(!is_single_query(Engine::Postgres, "select * from t for update"));
        assert!(!is_single_query(Engine::Postgres, "with d as (delete from t returning *) select * from d"));
        // The function may store something.
        assert!(!is_single_query(Engine::Postgres, "select archive(id) from t"));
        assert!(single("select dbo.price(id) from t"));
        assert!(is_single_query(Engine::Oracle, "select upper(a), count(*) from t where b in (1, 2) group by a"));
        assert!(is_single_query(Engine::MySql, "select if(a, 1, 2) from t limit 3"));
    }

    #[test]
    fn finds_the_only_table() {
        use Engine::*;
        for (engine, sql, expected) in [
            (SqlServer, "select * from Pet", "Pet"),
            (SqlServer, "-- all\nSELECT TOP (10) * FROM [my db]..[Pet] p WITH (NOLOCK) WHERE x IN (SELECT y FROM z) ORDER BY 1;\nGO", "[my db]..[Pet]"),
            (SqlServer, "select top 5 percent with ties a, b from dbo.Pet order by a", "dbo.Pet"),
            (Postgres, "select a from only public.\"Pet\" limit 5 for update", "public.\"Pet\""),
            (MySql, "select * from `a`.`pet` use index (x) where a = ';' limit 3", "`a`.`pet`"),
            (Oracle, "select t.*, rowid from HR.EMP t where rownum <= 10 fetch first 5 rows only;\n/", "HR.EMP"),
            (SqlServer, "select extract(day from d), a from t", "t"),
        ] {
            assert_eq!(table(engine, sql).as_deref(), Some(expected), "{sql}");
        }
    }

    #[test]
    fn refuses_everything_else() {
        for sql in [
            "",
            "select 1",
            "update t set a = 1",
            "select * from a, b",
            "select * from a join b on 1 = 1",
            "select * from a b join c on 1 = 1",
            "select * from a cross apply f(a.x)",
            "select * from (select * from a) t",
            "select * from f(1)",
            "select * from a union select * from b",
            "select * from a where x = 1 union all select * from b",
            "select a, count(*) from t group by a",
            "select distinct a from t",
            "with x as (select 1 a) select * from x",
            "select * from a; select * from b",
            "select * from a select * from b",
            "select * into b from a",
            "select * from a for json auto",
            "select * from a for system_time all",
            "select * from a pivot (max(x) for y in ([1])) p",
            "select * from a where (x = 1",
        ] {
            assert_eq!(table(Engine::SqlServer, sql), None, "{sql}");
        }
        assert_eq!(table(Engine::Oracle, "select * from a as of timestamp sysdate"), None);
        assert_eq!(table(Engine::Oracle, "select * from a minus select * from b"), None);
        assert_eq!(table(Engine::MySql, "select * from a /*! join b */"), None);
    }

    fn column(name: &str, ty: &str, primary_key: bool) -> DbColumn {
        DbColumn { name: name.into(), ty: ty.into(), nullable: !primary_key, primary_key, automatic: false }
    }

    fn target(engine: Engine, sql: &str, shown: &[&str]) -> Result<Target, String> {
        let columns = [column("Id", "int", true), column("Name", "nvarchar(20)", false), column("Born", "datetime", false)];
        let shown: Vec<ColumnMeta> = shown.iter().map(|n| ColumnMeta { name: n.to_string(), numeric: false }).collect();
        Target::new(engine, &source(engine, sql)?, &columns, &shown)
    }

    #[test]
    fn maps_result_columns_by_position() {
        let mapped = |sql: &str, shown: &[&str]| -> Vec<Option<String>> {
            let t = target(Engine::SqlServer, sql, shown).unwrap();
            t.columns.iter().map(|c| c.as_ref().map(|c| c.name.to_string())).collect()
        };
        let some = |names: &[&str]| names.iter().map(|n| (!n.is_empty()).then(|| n.to_string())).collect::<Vec<_>>();
        assert_eq!(mapped("select * from t", &["Id", "Name", "Born"]), some(&["Id", "Name", "Born"]));
        // The alias is what the result shows, the column is what an UPDATE needs.
        assert_eq!(mapped("select Name as Id, id Name, p.born from t p", &["Id", "Name", "born"]), some(&["Name", "Id", "Born"]));
        assert_eq!(
            mapped("select upper(Name) Name, t.*, 1 as Id, Name + 'x', @v from t", &["Name", "Id", "Name", "Born", "Id", "", ""]),
            some(&["", "Id", "Name", "Born", "", "", ""])
        );
        assert_eq!(mapped("select Id, Name = 'x', null, name 'n' from t", &["Id", "Name", "", "n"]), some(&["Id", "", "", ""]));
        let unidentified = |sql: &str, shown: &[&str]| target(Engine::SqlServer, sql, shown).unwrap().unidentified.unwrap();
        assert!(unidentified("select Name from t", &["Name"]).contains("Id"));
        assert!(unidentified("select Id * 2 as Id from t", &["Id"]).contains("Id"));
        let refused = |sql: &str, shown: &[&str]| target(Engine::SqlServer, sql, shown).unwrap_err();
        refused("select *, * from t", &["Id", "Name", "Born", "Id", "Name", "Born"]);
        refused("select Id from t", &["Id", "Name"]);
    }

    #[test]
    fn writes_the_statements() {
        let t = target(Engine::SqlServer, "select * from dbo.Pet", &["Id", "Name", "Born"]).unwrap();
        let row = [Some("7"), Some("a"), None];
        let change = t.change(|ix| row[ix], &[(1, Some("O'Neil ş")), (2, Some("2024-01-02"))]).unwrap();
        assert_eq!(change.statement, "UPDATE dbo.Pet SET [Name] = N'O''Neil ş', [Born] = CONVERT(datetime, '2024-01-02', 121) WHERE [Id] = 7");
        assert_eq!(change.reload.as_deref(), Some("SELECT [Id], [Name], [Born] FROM dbo.Pet WHERE [Id] = 7"));
        let moved = t.change(|ix| row[ix], &[(0, Some("8")), (1, None)]).unwrap();
        assert_eq!(moved.statement, "UPDATE dbo.Pet SET [Id] = 8, [Name] = NULL WHERE [Id] = 7");
        assert!(moved.reload.unwrap().ends_with("WHERE [Id] = 8"));
        assert!(t.change(|ix| row[ix], &[(0, Some("1 OR 1=1"))]).is_err());
    }

    #[test]
    fn adds_and_deletes_rows() {
        let numbered = |engine, sql: &str, shown: &[&str]| {
            let id = DbColumn { automatic: true, ..column("Id", "bigint", false) };
            let shown: Vec<ColumnMeta> = shown.iter().map(|n| ColumnMeta { name: n.to_string(), numeric: false }).collect();
            Target::new(engine, &source(engine, sql).unwrap(), &[id, column("Name", "varchar(9)", false)], &shown).unwrap()
        };
        // An identity column identifies rows without being a primary key.
        let t = numbered(Engine::SqlServer, "select * from T", &["Id", "Name"]);
        assert!(t.refusal(0, None).unwrap().contains("fills in"));
        let row = t.insert(&[(1, Some("x"))]).unwrap();
        assert_eq!(row.statement, "INSERT INTO T ([Name]) VALUES ('x')");
        assert_eq!(row.reload.unwrap(), "SELECT [Id], [Name] FROM T WHERE [Id] = CONVERT(bigint, SCOPE_IDENTITY())");
        assert_eq!(t.insert(&[]).unwrap().statement, "INSERT INTO T DEFAULT VALUES");
        assert_eq!(t.delete(|_| Some("5")).unwrap(), Change { statement: "DELETE FROM T WHERE [Id] = 5".into(), reload: None });
        assert!(t.delete(|_| None).is_err());
        let t = numbered(Engine::MySql, "select * from T", &["Id", "Name"]);
        assert!(t.insert(&[(0, None)]).unwrap().reload.unwrap().ends_with("= LAST_INSERT_ID()"));
        assert!(t.insert(&[(0, Some("7"))]).unwrap().reload.unwrap().ends_with("= 7"));
        assert_eq!(t.refusal(0, None), None);
        let t = numbered(Engine::Postgres, "select Name from T", &["Name"]);
        assert_eq!(t.insert(&[(0, None)]).unwrap().statement, "INSERT INTO T (\"Name\") VALUES (NULL) RETURNING \"Name\"");
        assert!(t.delete(|_| Some("5")).unwrap_err().contains("Id"), "the key is not in the result");
        // Without any key rows can still be added.
        let t = Target::new(Engine::SqlServer, &source(Engine::SqlServer, "select * from T").unwrap(),
            &[column("Name", "varchar(9)", false)], &[ColumnMeta { name: "Name".into(), numeric: false }]).unwrap();
        assert_eq!(t.insert(&[(0, Some("a"))]).unwrap().reload, None);
        assert!(t.change(|_| Some("a"), &[(0, Some("b"))]).is_err() && t.delete(|_| Some("a")).is_err());
    }

    #[test]
    fn writes_values_for_each_engine() {
        let ok = |engine, ty, value| literal(engine, ty, value).unwrap();
        assert_eq!(ok(Engine::Postgres, "text", r"a\'b"), r"E'a\\''b'");
        assert_eq!(ok(Engine::MySql, "varchar(5)", r"\"), "CONVERT(0x5C USING utf8mb4)");
        assert_eq!(ok(Engine::MySql, "int unsigned", " 5 "), "5");
        assert_eq!(ok(Engine::MySql, "blob", "0x00ff"), "0x00ff");
        assert_eq!(ok(Engine::Oracle, "DATE", "2024-01-02"), "TO_DATE('2024-01-02', 'YYYY-MM-DD HH24:MI:SS')");
        assert!(ok(Engine::Oracle, "TIMESTAMP(6) WITH TIME ZONE", "x").starts_with("TO_TIMESTAMP_TZ("));
        assert_eq!(ok(Engine::Oracle, "NVARCHAR2(5)", "a"), "N'a'");
        assert_eq!(ok(Engine::SqlServer, "bit", "TRUE"), "1");
        for (engine, ty, value) in [
            (Engine::SqlServer, "int", "1;drop table x"),
            (Engine::SqlServer, "decimal(9,2)", "1,5"),
            (Engine::SqlServer, "varbinary(5)", "0xZZ"),
            (Engine::SqlServer, "timestamp", "0x00"),
            (Engine::SqlServer, "MyDate", "2024-01-02"),
            (Engine::Oracle, "TIMESTAMP(6) WITH LOCAL TIME ZONE", "2024-01-02"),
            (Engine::Oracle, "BLOB", "00"),
        ] {
            assert!(literal(engine, ty, value).is_err(), "{ty} {value}");
        }
        for (text, valid) in [("-1.5e+3", true), (".5", true), ("5.", true), (".", false), ("", false), ("1e", false), ("--1", false), ("nan", false)] {
            assert_eq!(is_number(text), valid, "{text}");
        }
    }

    #[test]
    fn refuses_a_doubtful_table() {
        let object = |schema: &str, name: &str, kind| DbObject { schema: schema.into(), name: name.into(), kind, id: 1, system: false };
        let objects = [
            object("dbo", "Pet", ObjectKind::Table),
            object("old", "Pet", ObjectKind::Table),
            object("dbo", "V", ObjectKind::View),
        ];
        let find = |sql: &str| source(Engine::SqlServer, sql).unwrap().resolve(Engine::SqlServer, &objects).map(|o| o.schema.to_string());
        assert!(find("select * from pet").is_err());
        assert_eq!(find("select * from old.pet").as_deref(), Ok("old"));
        assert!(find("select * from v").is_err() && find("select * from #t").is_err());
        let database = |engine, sql: &str| source(engine, sql).unwrap().database(engine, "cur");
        assert_eq!(database(Engine::SqlServer, "select * from a..t").as_deref(), Ok("a"));
        assert_eq!(database(Engine::SqlServer, "select * from a.t").as_deref(), Ok("cur"));
        assert_eq!(database(Engine::Oracle, "select * from hr.t").as_deref(), Ok("HR"));
        assert!(database(Engine::SqlServer, "select * from srv.a.b.t").is_err());
    }
}
