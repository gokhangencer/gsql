//! Completion logic without UI: what the cursor is in, and which names fit there.
//!
//! Works on tokens instead of a full parse, because SQL is mostly incomplete while it is typed.

use std::ops::Range;

use crate::db::{
    Engine,
    catalog::{DbColumn, DbObject, ObjectKind},
};

/// In all engines. Besides being suggested, keywords are quoted when used as a name.
const KEYWORDS: &[&str] = &[
    "ADD", "ALL", "ALTER", "AND", "ANY", "AS", "ASC", "BEGIN", "BETWEEN", "BY", "CASE", "CHECK", "COLUMN", "COMMIT",
    "CONSTRAINT", "CREATE", "CROSS", "CURSOR", "DATABASE", "DECLARE", "DEFAULT", "DELETE", "DESC", "DISTINCT", "DROP",
    "ELSE", "END", "EXCEPT", "EXECUTE", "EXISTS", "FETCH", "FOR", "FOREIGN", "FROM", "FULL", "FUNCTION", "GRANT",
    "GROUP", "HAVING", "IF", "IN", "INDEX", "INNER", "INSERT", "INTERSECT", "INTO", "IS", "JOIN", "KEY", "LEFT",
    "LIKE", "NOT", "NULL", "OFFSET", "ON", "OR", "ORDER", "OUTER", "OVER", "PARTITION", "PRIMARY", "PROCEDURE",
    "REFERENCES", "RETURN", "RETURNS", "REVOKE", "RIGHT", "ROLLBACK", "ROWS", "SCHEMA", "SELECT", "SET", "TABLE",
    "THEN", "TRANSACTION", "TRIGGER", "TRUNCATE", "UNION", "UNIQUE", "UPDATE", "USING", "VALUES", "VIEW", "WHEN",
    "WHERE", "WITH",
];

const TSQL_KEYWORDS: &[&str] = &[
    "APPLY", "BREAK", "CATCH", "CLOSE", "CLUSTERED", "CONTINUE", "DEALLOCATE", "EXEC", "GO", "GOTO", "IDENTITY",
    "MERGE", "NEXT", "NOCOUNT", "NOLOCK", "NONCLUSTERED", "OFF", "OPEN", "OPTION", "OUTPUT", "PERCENT", "PIVOT",
    "PRINT", "RAISERROR", "RECOMPILE", "THROW", "TOP", "TRAN", "TRY", "UNPIVOT", "USE", "WHILE",
];

const PG_KEYWORDS: &[&str] = &[
    "ANALYZE", "ARRAY", "CALL", "CASCADE", "CAST", "COLLATE", "CONCURRENTLY", "CONFLICT", "COPY", "DO", "EXPLAIN",
    "EXTENSION", "FILTER", "GENERATED", "IDENTITY", "ILIKE", "INTERVAL", "ISNULL", "LANGUAGE", "LATERAL", "LIMIT",
    "MATERIALIZED", "MERGE", "NATURAL", "NOTHING", "NOTICE", "NOTNULL", "ONLY", "PERFORM", "PLACING", "RAISE",
    "RECURSIVE", "REINDEX", "REPLACE", "RESTRICT", "RETURNING", "SAVEPOINT", "SEQUENCE", "SHOW", "SIMILAR", "SOME",
    "TEMP", "TRAILING", "TYPE", "USER", "VACUUM", "VARIADIC", "WINDOW",
];

const MYSQL_KEYWORDS: &[&str] = &[
    "ANALYZE", "AUTO_INCREMENT", "CALL", "CASCADE", "CHARACTER", "CHARSET", "COLLATE", "CONVERT", "DELIMITER",
    "DESCRIBE", "DIV", "DUAL", "DUPLICATE", "ENGINE", "EXPLAIN", "FORCE", "IGNORE", "INTERVAL", "KEYS", "KILL",
    "LIMIT", "LOAD", "LOCK", "MOD", "MODIFY", "NATURAL", "OPTIMIZE", "PROCESSLIST", "RECURSIVE", "REGEXP", "RENAME",
    "REPLACE", "RLIKE", "SHOW", "SQL_CALC_FOUND_ROWS", "START", "STATUS", "STRAIGHT_JOIN", "TABLES", "TEMPORARY",
    "UNLOCK", "UNSIGNED", "USAGE", "USE", "WHILE", "WINDOW", "XOR",
];

const ORACLE_KEYWORDS: &[&str] = &[
    "ACCESS", "BODY", "BULK", "CASCADE", "COLLECT", "COMMENT", "COMPRESS", "CONNECT", "CONNECT BY", "DATE", "DUAL",
    "ELSIF", "EXCEPTION", "EXCLUSIVE", "EXEC", "FILE", "FORALL", "IDENTIFIED", "IMMEDIATE", "INCREMENT", "INITIAL",
    "INTEGER", "INTERVAL", "LEVEL", "LOCK", "LONG", "LOOP", "MATERIALIZED", "MAXEXTENTS", "MERGE", "MINUS", "MODE",
    "MODIFY", "NATURAL", "NOAUDIT", "NOCOMPRESS", "NOCOPY", "NOCYCLE", "NOWAIT", "NUMBER", "OF", "ONLINE", "OPTION",
    "PACKAGE", "PCTFREE", "PIPELINED", "PIVOT", "PRAGMA", "PRIOR", "PUBLIC", "PURGE", "RAISE", "RAW", "RENAME",
    "REPLACE", "RESOURCE", "RETURNING", "ROW", "ROWID", "ROWNUM", "SAVEPOINT", "SEQUENCE", "SESSION", "SHARE", "SIZE",
    "SMALLINT", "START", "START WITH", "SUCCESSFUL", "SYNONYM", "SYSDATE", "TO", "TYPE", "UID", "UNPIVOT", "USER",
    "VALIDATE", "VARCHAR", "VARCHAR2", "WHENEVER", "WHILE",
];

const FUNCTIONS: &[&str] = &[
    "ABS", "AVG", "CAST", "COALESCE", "CONCAT", "CONCAT_WS", "COUNT", "DENSE_RANK", "FIRST_VALUE", "FLOOR", "LAG",
    "LAST_VALUE", "LEAD", "LOWER", "LTRIM", "MAX", "MIN", "NTILE", "NULLIF", "RANK", "REPLACE", "REVERSE", "ROUND",
    "ROW_NUMBER", "RTRIM", "SUBSTRING", "SUM", "TRIM", "UPPER",
];

const TSQL_FUNCTIONS: &[&str] = &[
    "CEILING", "CHARINDEX", "CONVERT", "COUNT_BIG", "DATEADD", "DATEDIFF", "DATEFROMPARTS", "DATENAME", "DATEPART",
    "DATETRUNC", "DAY", "DB_NAME", "EOMONTH", "ERROR_MESSAGE", "ERROR_NUMBER", "FORMAT", "GETDATE", "GETUTCDATE",
    "IIF", "ISNULL", "ISNUMERIC", "JSON_QUERY", "JSON_VALUE", "LEN", "MONTH", "NEWID", "OBJECT_ID", "OBJECT_NAME",
    "OPENJSON", "PATINDEX", "REPLICATE", "SCOPE_IDENTITY", "STRING_AGG", "STRING_SPLIT", "STUFF", "SYSDATETIME",
    "TRY_CAST", "TRY_CONVERT", "YEAR",
];

const PG_FUNCTIONS: &[&str] = &[
    "AGE", "ARRAY_AGG", "ARRAY_LENGTH", "BOOL_AND", "BOOL_OR", "CEIL", "CURRENT_DATE", "CURRENT_SCHEMA",
    "CURRENT_TIMESTAMP", "CURRENT_USER", "DATE_PART", "DATE_TRUNC", "EXTRACT", "FORMAT", "GENERATE_SERIES",
    "GEN_RANDOM_UUID", "GREATEST", "INITCAP", "JSONB_AGG", "JSONB_BUILD_OBJECT", "JSON_AGG", "LEAST", "LENGTH",
    "LOCALTIMESTAMP", "LPAD", "MAKE_DATE", "NEXTVAL", "NOW", "PERCENTILE_CONT", "PG_SLEEP", "POSITION", "RANDOM",
    "REGEXP_MATCHES", "REGEXP_REPLACE", "REPEAT", "ROW_TO_JSON", "RPAD", "SPLIT_PART", "STRING_AGG",
    "STRING_TO_ARRAY", "STRPOS", "TO_CHAR", "TO_DATE", "TO_NUMBER", "TO_TIMESTAMP", "UNNEST",
];

const MYSQL_FUNCTIONS: &[&str] = &[
    "CEIL", "CHAR_LENGTH", "CURDATE", "CURRENT_TIMESTAMP", "CURTIME", "DATE", "DATEDIFF", "DATE_ADD", "DATE_FORMAT",
    "DATE_SUB", "DAY", "DAYOFWEEK", "FIELD", "FIND_IN_SET", "FORMAT", "FROM_UNIXTIME", "GREATEST", "GROUP_CONCAT",
    "IFNULL", "INSTR", "JSON_ARRAYAGG", "JSON_EXTRACT", "JSON_OBJECT", "JSON_UNQUOTE", "LAST_DAY", "LAST_INSERT_ID",
    "LEAST", "LENGTH", "LOCATE", "LPAD", "MD5", "MONTH", "NOW", "RAND", "REGEXP_REPLACE", "REPEAT", "RPAD", "SLEEP",
    "STR_TO_DATE", "SUBSTRING_INDEX", "TIMESTAMPDIFF", "UNIX_TIMESTAMP", "UUID", "YEAR",
];

const ORACLE_FUNCTIONS: &[&str] = &[
    "ADD_MONTHS", "CEIL", "CHR", "CURRENT_DATE", "CURRENT_TIMESTAMP", "DECODE", "DUMP", "EMPTY_BLOB", "EMPTY_CLOB",
    "EXTRACT", "GREATEST", "INITCAP", "INSTR", "JSON_OBJECT", "JSON_QUERY", "JSON_TABLE", "JSON_VALUE", "LAST_DAY",
    "LEAST", "LENGTH", "LISTAGG", "LPAD", "MEDIAN", "MOD", "MONTHS_BETWEEN", "NEXT_DAY", "NVL", "NVL2", "RAWTOHEX",
    "REGEXP_COUNT", "REGEXP_LIKE", "REGEXP_REPLACE", "REGEXP_SUBSTR", "RPAD", "SUBSTR", "SYSTIMESTAMP",
    "SYS_CONTEXT", "SYS_GUID", "TO_CHAR", "TO_CLOB", "TO_DATE", "TO_NUMBER", "TO_TIMESTAMP", "TRANSLATE", "TRUNC",
];

fn keywords(engine: Engine) -> impl Iterator<Item = &'static str> {
    let own = match engine {
        Engine::SqlServer => TSQL_KEYWORDS,
        Engine::Postgres => PG_KEYWORDS,
        Engine::MySql => MYSQL_KEYWORDS,
        Engine::Oracle => ORACLE_KEYWORDS,
    };
    KEYWORDS.iter().chain(own).copied()
}

fn functions(engine: Engine) -> impl Iterator<Item = &'static str> {
    let own = match engine {
        Engine::SqlServer => TSQL_FUNCTIONS,
        Engine::Postgres => PG_FUNCTIONS,
        Engine::MySql => MYSQL_FUNCTIONS,
        Engine::Oracle => ORACLE_FUNCTIONS,
    };
    FUNCTIONS.iter().chain(own).copied()
}

fn is_keyword(engine: Engine, word: &str) -> bool {
    keywords(engine).any(|k| k.eq_ignore_ascii_case(word))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Kind {
    /// Bare word: keyword, name or @variable.
    Word,
    /// `[name]`, `"name"` or `` `name` ``, depending on the engine.
    Quoted,
    Number,
    /// String or comment; `closed` is false when the text ends inside it.
    Opaque { closed: bool },
    Symbol(u8),
}

#[derive(Clone, Debug)]
pub(crate) struct Token<'a> {
    pub kind: Kind,
    pub range: Range<usize>,
    /// Without quotes for quoted names.
    pub text: &'a str,
    pub keyword: bool,
}

impl Token<'_> {
    pub fn is(&self, word: &str) -> bool {
        self.kind == Kind::Word && self.text.eq_ignore_ascii_case(word)
    }
    pub fn is_any(&self, words: &[&str]) -> bool {
        words.iter().any(|w| self.is(w))
    }
    pub fn is_name(&self) -> bool {
        self.kind == Kind::Quoted || (self.kind == Kind::Word && !self.keyword)
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$')
}

fn is_quote(engine: Engine, c: char) -> bool {
    match engine {
        Engine::SqlServer => matches!(c, '[' | '"'),
        Engine::Postgres | Engine::Oracle => c == '"',
        Engine::MySql => c == '`',
    }
}

/// A quoted name being typed at `cursor` ends there, so it does not swallow the code after it.
pub(crate) fn tokenize(engine: Engine, sql: &str, cursor: Option<usize>) -> Vec<Token<'_>> {
    let bytes = sql.as_bytes();
    let mysql = engine == Engine::MySql;
    let mut tokens = Vec::new();
    let mut i = 0;
    // Delimiters are ASCII, so searching bytes never splits a character.
    let find = |from: usize, needle: &str| sql[from..].find(needle).map(|p| from + p);
    while let Some(c) = sql[i..].chars().next() {
        let start = i;
        let (kind, text) = match c {
            c if c.is_whitespace() => {
                i += c.len_utf8();
                continue;
            }
            '-' | '#' if (c == '#' && mysql) || sql[i..].starts_with("--") => {
                i = find(i, "\n").unwrap_or(sql.len());
                (Kind::Opaque { closed: false }, "")
            }
            '/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = find(i + 2, "*/");
                i = end.map_or(sql.len(), |e| e + 2);
                (Kind::Opaque { closed: end.is_some() }, "")
            }
            '\'' | '"' if c == '\'' || mysql => {
                let mut closed = false;
                i += 1;
                while i < bytes.len() {
                    if mysql && bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] != bytes[start] {
                        i += 1;
                    } else if bytes.get(i + 1) == Some(&bytes[start]) {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                }
                // Stays on a character boundary: an escaped character may be longer than a byte.
                i = i.min(bytes.len());
                while !sql.is_char_boundary(i) {
                    i += 1;
                }
                (Kind::Opaque { closed }, "")
            }
            '[' | '"' | '`' if is_quote(engine, c) => {
                // An unfinished name ends with its line so it does not swallow the rest.
                let mut line = find(i, "\n").unwrap_or(sql.len());
                let mut end = find(i + 1, if c == '[' { "]" } else { &sql[start..start + 1] }).filter(|e| *e < line);
                if let Some(cursor) = cursor.filter(|c| start < *c && *c < end.unwrap_or(line)) {
                    (line, end) = (cursor, None);
                }
                i = end.map_or(line, |e| e + 1);
                (Kind::Quoted, &sql[start + 1..end.unwrap_or(line)])
            }
            c if is_word(c) => {
                i = sql[i..].find(|c| !is_word(c)).map_or(sql.len(), |p| i + p);
                (if c.is_ascii_digit() { Kind::Number } else { Kind::Word }, &sql[start..i])
            }
            c => {
                i += c.len_utf8();
                (Kind::Symbol(if c.is_ascii() { c as u8 } else { 0 }), &sql[start..i])
            }
        };
        let keyword = kind == Kind::Word && is_keyword(engine, text);
        tokens.push(Token { kind, range: start..i, text, keyword });
    }
    tokens
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Place {
    Table,
    Procedure,
    /// Right after a table name: an alias or the next clause.
    AfterTable,
    Expression,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableRef {
    /// `[database.][schema.]name`; an omitted schema (`db..t`) is an empty part.
    pub path: Vec<String>,
    pub alias: Option<String>,
}

impl TableRef {
    fn name(&self) -> &str {
        self.alias.as_deref().or(self.path.last().map(String::as_str)).unwrap_or_default()
    }

    /// Finds the object, trying the usual default schema first when none is given.
    pub fn resolve<'a>(&self, objects: &'a [DbObject]) -> Option<&'a DbObject> {
        let (name, qualifiers) = self.path.split_last()?;
        // Another database's objects are not in the list.
        if qualifiers.len() > 1 {
            return None;
        }
        let schema = qualifiers.last().map(String::as_str).filter(|s| !s.is_empty());
        let mut matches = objects.iter().filter(|o| {
            same(&o.name, name) && schema.is_none_or(|s| same(&o.schema, s)) && usable_in_from(o.kind)
        });
        let first = matches.next()?;
        let is_default = |o: &&DbObject| matches!(&*o.schema, "dbo" | "public");
        Some(if is_default(&first) { first } else { matches.find(is_default).unwrap_or(first) })
    }
}

#[derive(Debug, PartialEq)]
pub struct Scope {
    pub engine: Engine,
    /// Text to replace: the word up to the cursor, plus the closing quote of a quoted name.
    pub range: Range<usize>,
    pub prefix: String,
    /// Names before the last dot, as in `alias.` or `schema.`.
    pub qualifier: Vec<String>,
    pub place: Place,
    pub tables: Vec<TableRef>,
    /// Names that exist only in the script: CTEs and temp tables.
    pub local_tables: Vec<String>,
    pub variables: Vec<String>,
    /// Schemas whose objects are not all loaded. Filled in by the caller.
    pub schemas: Vec<String>,
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase()
}

fn usable_in_from(kind: ObjectKind) -> bool {
    matches!(kind, ObjectKind::Table | ObjectKind::View | ObjectKind::TableFunction | ObjectKind::Synonym)
}

/// Describes the cursor position, or `None` where completion makes no sense.
pub fn analyze(engine: Engine, sql: &str, cursor: usize) -> Option<Scope> {
    let tokens = tokenize(engine, sql, Some(cursor));
    let inside = |t: &&Token| match t.kind {
        Kind::Opaque { closed } => t.range.start < cursor && (cursor < t.range.end || (!closed && cursor == t.range.end)),
        _ => false,
    };
    if tokens.iter().any(|t| inside(&t)) {
        return None;
    }

    // The token being typed, if the cursor touches its end or is inside it.
    let current = tokens.iter().position(|t| {
        t.range.start < cursor && cursor <= t.range.end && matches!(t.kind, Kind::Word | Kind::Quoted | Kind::Number)
    });
    // Right after a finished `[name]` there is nothing to complete.
    let finished = |t: &Token| t.kind == Kind::Quoted && cursor == t.range.end && sql[..cursor].ends_with([']', '"', '`']);
    if current.is_some_and(|ix| tokens[ix].kind == Kind::Number || (finished(&tokens[ix]) && tokens[ix].range.len() > 1)) {
        return None;
    }
    let mut range = current.map_or(cursor, |ix| tokens[ix].range.start)..cursor;
    let prefix = sql[range.clone()].trim_start_matches(['[', '"', '`']).to_string();
    // The editor closes brackets by itself; replace the closing one too.
    let quoted = current.is_some_and(|ix| tokens[ix].kind == Kind::Quoted);
    if quoted && sql[cursor..].starts_with([']', '"', '`']) {
        range.end += 1;
    }

    let mut before = current.unwrap_or_else(|| tokens.partition_point(|t| t.range.end <= cursor));
    let mut qualifier = Vec::new();
    while before > 0 && tokens[before - 1].kind == Kind::Symbol(b'.') {
        before -= 1;
        match before.checked_sub(1).map(|p| &tokens[p]) {
            Some(t) if t.is_name() => {
                qualifier.insert(0, t.text.to_string());
                before -= 1;
            }
            Some(t) if t.kind == Kind::Number => return None,
            _ => qualifier.insert(0, String::new()),
        }
    }

    let place = match before.checked_sub(1).map(|p| &tokens[p]) {
        Some(t) if t.is("AS") => return None,
        Some(t) if t.is_any(TABLE_STARTS) || t.is_any(&["TABLE", "VIEW"]) => Place::Table,
        Some(t) if t.is_any(&["EXEC", "EXECUTE", "CALL", "PROCEDURE", "PROC"]) => Place::Procedure,
        Some(t) if t.kind == Kind::Symbol(b',') && in_from_list(&tokens[..before]) => Place::Table,
        Some(t) if t.is_name() && qualifier.is_empty() && ends_table_name(&tokens[..before]) => {
            // Most likely an alias. Offering `ORDER` for `o` would turn Enter into a mistake.
            if prefix.chars().count() < 2 {
                return None;
            }
            Place::AfterTable
        }
        _ => Place::Expression,
    };

    let statement = statement_around(engine, sql, &tokens, cursor);
    let skip = current.map(|ix| tokens[ix].range.start);
    let mut variables: Vec<String> = Vec::new();
    let mut local_tables: Vec<String> = Vec::new();
    for (ix, t) in tokens.iter().enumerate().filter(|(ix, _)| Some(*ix) != current) {
        let cte = t.is_name()
            && statement.contains(&ix)
            && ix > 0
            && (tokens[ix - 1].is("WITH") || tokens[ix - 1].kind == Kind::Symbol(b','))
            && tokens.get(ix + 1).is_some_and(|t| t.is("AS"))
            && tokens.get(ix + 2).is_some_and(|t| t.kind == Kind::Symbol(b'('));
        let list = match t.kind {
            Kind::Word if t.text.starts_with('@') => &mut variables,
            Kind::Word if t.text.starts_with('#') && t.text.len() > 1 => &mut local_tables,
            _ if cte => &mut local_tables,
            _ => continue,
        };
        if !list.iter().any(|known| same(known, t.text)) {
            list.push(t.text.to_string());
        }
    }
    let tables = table_refs(&tokens[statement], skip);
    Some(Scope { engine, range, prefix, qualifier, place, tables, local_tables, variables, schemas: Vec::new() })
}

const TABLE_STARTS: &[&str] = &["FROM", "JOIN", "APPLY", "UPDATE", "INTO", "MERGE", "USING"];

fn ends_table_name(tokens: &[Token]) -> bool {
    let mut start = tokens.len() - 1;
    while start >= 1 && tokens[start - 1].kind == Kind::Symbol(b'.') {
        start -= 1;
        if start >= 1 && tokens[start - 1].is_name() {
            start -= 1;
        }
    }
    let Some(previous) = start.checked_sub(1) else { return false };
    tokens[previous].is_any(TABLE_STARTS)
        || (tokens[previous].kind == Kind::Symbol(b',') && in_from_list(&tokens[..start]))
}

/// Whether a trailing comma continues a FROM list, judged by the clause it belongs to.
fn in_from_list(tokens: &[Token]) -> bool {
    let mut depth = 0;
    for t in tokens.iter().rev() {
        match t.kind {
            Kind::Symbol(b')') => depth += 1,
            Kind::Symbol(b'(') if depth == 0 => return false,
            Kind::Symbol(b'(') => depth -= 1,
            Kind::Word if depth == 0 && !t.is_any(&["AS", "WITH"]) && t.keyword => {
                return t.is_any(&["FROM", "JOIN", "APPLY"]);
            }
            _ => {}
        }
    }
    false
}

/// Token range between the `;` or `GO` separators around the cursor.
fn statement_around(engine: Engine, sql: &str, tokens: &[Token], cursor: usize) -> Range<usize> {
    let ends = |t: &Token| {
        t.kind == Kind::Symbol(b';')
            || (engine == Engine::SqlServer
                && t.is("GO")
                && sql[..t.range.start].lines().next_back().is_none_or(|l| l.trim().is_empty() || sql[..t.range.start].ends_with('\n')))
    };
    let split = tokens.partition_point(|t| t.range.end <= cursor);
    let start = tokens[..split].iter().rposition(ends).map_or(0, |ix| ix + 1);
    let end = tokens[split..].iter().position(ends).map_or(tokens.len(), |ix| split + ix);
    start..end
}

/// `typing` is the start of the word at the cursor, which is not a table yet.
fn table_refs(tokens: &[Token], typing: Option<usize>) -> Vec<TableRef> {
    let mut refs = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if !tokens[i].is_any(TABLE_STARTS) {
            i += 1;
            continue;
        }
        i += 1;
        loop {
            let mut path = Vec::new();
            while let Some(t) = tokens.get(i).filter(|t| t.is_name() && Some(t.range.start) != typing) {
                path.push(t.text.to_string());
                i += 1;
                while tokens.get(i).is_some_and(|t| t.kind == Kind::Symbol(b'.')) {
                    i += 1;
                    if tokens.get(i).is_some_and(|t| t.kind == Kind::Symbol(b'.')) {
                        path.push(String::new());
                    }
                }
                if tokens[i - 1].kind != Kind::Symbol(b'.') {
                    break;
                }
            }
            if path.is_empty() {
                break;
            }
            if tokens.get(i).is_some_and(|t| t.is("AS")) {
                i += 1;
            }
            let alias = tokens.get(i).filter(|t| t.is_name() && Some(t.range.start) != typing);
            refs.push(TableRef { path, alias: alias.map(|t| t.text.to_string()) });
            i += alias.is_some() as usize;
            if tokens.get(i).is_none_or(|t| t.kind != Kind::Symbol(b',')) {
                break;
            }
            i += 1;
        }
    }
    refs
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SuggestionKind {
    Column,
    Table,
    Procedure,
    Function,
    Schema,
    Variable,
    Keyword,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub label: String,
    pub insert: String,
    pub detail: String,
    pub kind: SuggestionKind,
}

const LIMIT: usize = 100;

/// Tables whose columns are needed to answer `suggest`.
pub fn tables_needed(scope: &Scope) -> Vec<&TableRef> {
    match (scope.place, scope.qualifier.as_slice()) {
        (Place::Expression, []) => scope.tables.iter().collect(),
        (Place::Expression, [name]) => scope.tables.iter().filter(|t| same(t.name(), name)).collect(),
        _ => Vec::new(),
    }
}

/// Schemas that the statement or the cursor refers to.
pub fn schemas_needed(scope: &Scope) -> Vec<&str> {
    let mut needed: Vec<&str> = Vec::new();
    if let [name] = scope.qualifier.as_slice() {
        needed.push(name);
    }
    for table in tables_needed(scope) {
        if let [.., schema, _] = table.path.as_slice() {
            needed.push(schema);
        }
    }
    needed
}

/// Best matches first. `columns` holds what is known about `tables_needed`.
pub fn suggest(scope: &Scope, objects: &[DbObject], columns: &[(&TableRef, &[DbColumn])]) -> Vec<Suggestion> {
    let engine = scope.engine;
    let ident = |name: &str| ident(engine, name);
    let query = scope.prefix.to_lowercase();
    let mut found: Vec<(u8, Suggestion)> = Vec::new();
    // Rank: match quality first, then how likely the kind is at this place.
    let mut add = |weight: u8, label: &str, insert: String, detail: String, kind: SuggestionKind| {
        let name = label.to_lowercase();
        let quality = if name.starts_with(&query) {
            0
        } else if kind != SuggestionKind::Keyword && query.chars().count() > 1 && name.contains(&query) {
            1
        } else {
            return;
        };
        found.push((quality * 10 + weight, Suggestion { label: label.into(), insert, detail, kind }));
    };
    let object_kind = |kind| match kind {
        ObjectKind::Procedure | ObjectKind::Package => SuggestionKind::Procedure,
        ObjectKind::TableFunction | ObjectKind::ScalarFunction => SuggestionKind::Function,
        _ => SuggestionKind::Table,
    };
    let fits = |kind: ObjectKind| match scope.place {
        Place::Table => usable_in_from(kind),
        Place::Procedure => matches!(kind, ObjectKind::Procedure | ObjectKind::Package),
        // Scalar functions must be schema-qualified, as in `dbo.fn(...)`.
        Place::Expression => kind == ObjectKind::ScalarFunction,
        Place::AfterTable => false,
    };

    let lower = scope.prefix.starts_with(char::is_lowercase);
    let cased = |word: &str| if lower { word.to_lowercase() } else { word.to_string() };
    match scope.qualifier.as_slice() {
        [] if scope.place == Place::AfterTable => {
            for k in keywords(engine) {
                add(0, k, cased(k), String::new(), SuggestionKind::Keyword);
            }
        }
        [] => {
            if scope.place == Place::Expression {
                for (table, columns) in columns {
                    for c in *columns {
                        let detail = format!("{} · {}", c.ty, table.name());
                        add(0, &c.name, ident(&c.name), detail, SuggestionKind::Column);
                    }
                }
                for t in &scope.tables {
                    add(1, t.name(), ident(t.name()), t.path.join("."), SuggestionKind::Table);
                }
                for v in &scope.variables {
                    add(1, v, v.clone(), String::new(), SuggestionKind::Variable);
                }
                for k in keywords(engine) {
                    add(2, k, cased(k), String::new(), SuggestionKind::Keyword);
                }
                for f in functions(engine) {
                    add(3, f, cased(f), "function".into(), SuggestionKind::Keyword);
                }
            } else {
                for t in &scope.local_tables {
                    add(0, t, ident(t), "script".into(), SuggestionKind::Table);
                }
                for s in &scope.schemas {
                    add(3, s, ident(s), "schema".into(), SuggestionKind::Schema);
                }
                let mut previous = "";
                for o in objects {
                    if *o.schema != *previous {
                        previous = &o.schema;
                        add(3, previous, ident(previous), "schema".into(), SuggestionKind::Schema);
                    }
                }
            }
            // There are hundreds of system objects, so they are offered only after their schema.
            for o in objects.iter().filter(|o| fits(o.kind) && !o.system) {
                let insert = if engine.hides_schema(&o.schema) { ident(&o.name) } else { full_name(engine, o) };
                add(2, &o.name, insert, o.schema.to_string(), object_kind(o.kind));
            }
        }
        [name] => {
            for (_, columns) in columns {
                for c in *columns {
                    add(0, &c.name, ident(&c.name), c.ty.to_string(), SuggestionKind::Column);
                }
            }
            for o in objects.iter().filter(|o| fits(o.kind) && same(&o.schema, name)) {
                add(1, &o.name, ident(&o.name), String::new(), object_kind(o.kind));
            }
        }
        _ => {}
    }

    // Stable, so columns keep their table order and objects stay alphabetical.
    found.sort_by_key(|(rank, _)| *rank);
    // A finished word must not turn the next Enter into "accept completion".
    if found.iter().any(|(_, s)| same(&s.label, &scope.prefix) && same(&s.insert, &scope.prefix)) {
        return Vec::new();
    }
    let mut suggestions: Vec<Suggestion> = Vec::new();
    for (_, s) in found {
        if !suggestions.iter().any(|known| known.insert == s.insert) {
            suggestions.push(s);
        }
        if suggestions.len() == LIMIT {
            break;
        }
    }
    suggestions
}

/// Quotes a name only when it needs it.
pub fn ident(engine: Engine, name: &str) -> String {
    let allowed = |c: char| match engine {
        Engine::SqlServer => is_word(c),
        // Unquoted names are folded to lower case.
        Engine::Postgres => is_word(c) && !c.is_uppercase() && !matches!(c, '@' | '#'),
        Engine::MySql => is_word(c) && !matches!(c, '@' | '#'),
        // Unquoted names are folded to upper case.
        Engine::Oracle => is_word(c) && !c.is_lowercase() && c != '@',
    };
    let plain = name.starts_with(|c: char| !c.is_numeric() && c != '$')
        && name.chars().all(allowed)
        && !is_keyword(engine, name);
    if plain { name.to_string() } else { engine.quote(name) }
}

/// The name with its schema, usable from anywhere in the database.
pub fn full_name(engine: Engine, object: &DbObject) -> String {
    format!("{}.{}", ident(engine, &object.schema), ident(engine, &object.name))
}

/// Whether running this may have made loaded metadata out of date. Temp tables do not count.
pub fn changes_schema(engine: Engine, sql: &str) -> bool {
    let tokens = tokenize(engine, sql, None);
    tokens.iter().enumerate().any(|(ix, t)| {
        t.is("sp_rename")
            || (t.is_any(&["CREATE", "ALTER", "DROP"])
                && !tokens[ix + 1..].iter().take(4).any(|t| t.text.starts_with('#')))
            // SELECT ... INTO creates a table; INSERT INTO does not.
            || (t.is("INTO")
                && !tokens[ix - ix.min(1)].is_any(&["INSERT", "MERGE"])
                && tokens.get(ix + 1).is_some_and(|t| t.is_name() && !t.text.starts_with(['#', '@'])))
    })
}

/// Turns a stored `CREATE` definition of SQL Server into one that can be edited and run again.
pub fn to_alter(definition: &str) -> String {
    let tokens = tokenize(Engine::SqlServer, definition, None);
    let create = tokens.iter().position(|t| t.is("CREATE"));
    match create.map(|ix| (&tokens[ix], tokens.get(ix + 1))) {
        Some((t, next)) if !next.is_some_and(|n| n.is("OR")) => {
            format!("{}ALTER{}", &definition[..t.range.start], &definition[t.range.end..])
        }
        _ => definition.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `|` marks the cursor.
    fn scope(sql: &str) -> Option<Scope> {
        scope_in(Engine::SqlServer, sql)
    }

    fn scope_in(engine: Engine, sql: &str) -> Option<Scope> {
        let cursor = sql.find('|').unwrap();
        analyze(engine, &sql.replacen('|', "", 1), cursor)
    }

    fn tables(sql: &str) -> Vec<(String, Option<String>)> {
        scope(sql).unwrap().tables.into_iter().map(|t| (t.path.join("."), t.alias)).collect()
    }

    fn objects() -> Vec<DbObject> {
        let object = |schema: &str, name: &str, kind, id| DbObject { schema: schema.into(), name: name.into(), kind, id, system: schema == "sys" };
        vec![
            object("dbo", "Customer", ObjectKind::Table, 1),
            object("dbo", "GetOrders", ObjectKind::Procedure, 2),
            object("dbo", "Order Lines", ObjectKind::Table, 3),
            object("dbo", "Orders", ObjectKind::Table, 4),
            object("sales", "Orders", ObjectKind::View, 5),
            object("sys", "orders_view", ObjectKind::View, 6),
        ]
    }

    fn labels(sql: &str) -> Vec<String> {
        let scope = scope(sql).unwrap();
        let column = |name: &str| DbColumn { name: name.into(), ty: "int".into(), nullable: false, primary_key: false, automatic: false };
        let columns = [column("Id"), column("OrderDate")];
        let known: Vec<_> = tables_needed(&scope).into_iter().map(|t| (t, &columns[..])).collect();
        suggest(&scope, &objects(), &known).into_iter().map(|s| s.insert).collect()
    }

    #[test]
    fn finds_the_place() {
        let place = |sql| scope(sql).map(|s| s.place);
        assert_eq!(place("select * from |"), Some(Place::Table));
        assert_eq!(place("select * from a x, b|"), Some(Place::Table));
        assert_eq!(place("select * from a with (nolock), |"), Some(Place::Table));
        assert_eq!(place("select a, |"), Some(Place::Expression));
        assert_eq!(place("select f(a, |) from t"), Some(Place::Expression));
        assert_eq!(place("exec dbo.|"), Some(Place::Procedure));
        for silent in ["select 'a|'", "select 'open |", "-- note|", "/* x| */", "select 1|", "select a as |", "select 1.|", "select [a]|"] {
            assert_eq!(place(silent), None, "{silent}");
        }
        assert_eq!(place("select 'a'|"), Some(Place::Expression));
        assert_eq!(place("-- it's\nselect |"), Some(Place::Expression));
    }

    #[test]
    fn finds_tables_and_aliases_of_the_statement() {
        let pair = |t: &str, a: Option<&str>| (t.to_string(), a.map(str::to_string));
        assert_eq!(
            tables("select |  from dbo.Orders as o join [Order Lines] l on l.x = o.x, db..T where 1=1"),
            [pair("dbo.Orders", Some("o")), pair("Order Lines", Some("l"))]
        );
        assert_eq!(tables("select | from a, db..T t"), [pair("a", None), pair("db..T", Some("t"))]);
        assert_eq!(tables("select * from old; select | from new\nGO\nselect * from later"), [pair("new", None)]);
        assert_eq!(tables("select * from t where |"), [pair("t", None)]);
        assert_eq!(tables("select * from Ord|"), []);
    }

    #[test]
    fn finds_script_local_names() {
        let s = scope("with recent as (select 1 x) select @top, * from #tmp join |").unwrap();
        assert_eq!(s.local_tables, ["recent", "#tmp"]);
        assert_eq!(s.variables, ["@top"]);
    }

    #[test]
    fn suggests_what_fits() {
        assert_eq!(labels("select * from Ord|"), ["[Order Lines]", "Orders"].map(|n| format!("dbo.{n}")).into_iter().chain(["sales.Orders".into()]).collect::<Vec<_>>());
        assert_eq!(labels("select * from sales.|"), ["Orders"]);
        assert_eq!(labels("select * from sys.|"), ["orders_view"]);
        assert_eq!(labels("select * from sy|"), ["sys"]);
        assert_eq!(labels("exec Get|"), ["dbo.GetOrders"]);
        assert_eq!(labels("select o.| from Orders o"), ["Id", "OrderDate"]);
        assert_eq!(labels("select o.date| from Orders o"), ["OrderDate"]);
        assert_eq!(labels("select o.[Ord| from Orders o"), ["OrderDate"]);
        assert_eq!(labels("select o.[Ord|] from Orders o"), ["OrderDate"]);
        assert_eq!(scope("select [Ord|] from t").unwrap().range, 7..12);
        assert_eq!(labels("select x.| from Orders o"), Vec::<String>::new());
        assert_eq!(labels("sel|"), ["select"]);
        assert_eq!(labels("SEL|"), ["SELECT"]);
        assert_eq!(labels("select * from t where ord|")[0], "OrderDate");
        assert_eq!(labels("select * from t ord|"), ["order"]);
        assert_eq!(scope("select * from dbo.t o|"), None, "probably an alias");
        assert_eq!(scope("select * from a, dbo.t o|"), None, "probably an alias");
    }

    #[test]
    fn finished_words_offer_nothing() {
        for done in ["go|", "select * from t order|", "select Id| from Orders"] {
            assert_eq!(labels(done), Vec::<String>::new(), "{done}");
        }
    }

    #[test]
    fn resolves_schemas() {
        let objects = objects();
        let id = |sql: &str| scope(sql).unwrap().tables[0].resolve(&objects).map(|o| o.id);
        assert_eq!(id("select | from orders"), Some(4));
        assert_eq!(id("select | from sales.orders"), Some(5));
        assert_eq!(id("select | from other.dbo.orders"), None);
        assert_eq!(id("select | from GetOrders"), None);
    }

    #[test]
    fn recognizes_schema_changes() {
        for sql in ["create table t (a int)", "drop view v", "select 1 a into t2", "exec sp_rename 'a', 'b'"] {
            assert!(changes_schema(Engine::SqlServer, sql), "{sql}");
        }
        for sql in ["create table #t (a int)", "drop table if exists #t", "select 'drop table t'", "insert into t values (1)", "select 1 a into #t"] {
            assert!(!changes_schema(Engine::SqlServer, sql), "{sql}");
        }
    }

    #[test]
    fn definition_becomes_alter() {
        assert_eq!(to_alter("-- CREATE\nCREATE  VIEW v AS SELECT 1"), "-- CREATE\nALTER  VIEW v AS SELECT 1");
        assert_eq!(to_alter("create or alter proc p as"), "create or alter proc p as");
    }

    #[test]
    fn survives_any_cursor_position() {
        let sql = "select [a b].x, 'ş''', \"q\" from dbo..[t] ü /* ğ */ -- İ\nwhere @p = 1.5;\ngo\n[";
        for cursor in (0..=sql.len()).filter(|i| sql.is_char_boundary(*i)) {
            for engine in Engine::ALL {
                if let Some(scope) = analyze(engine, sql, cursor) {
                    suggest(&scope, &objects(), &[]);
                }
            }
        }
    }

    #[test]
    fn quotes_oracle_names() {
        for (name, quoted) in [("EMP_1$", "EMP_1$"), ("emp", "\"emp\""), ("Emp", "\"Emp\""), ("LEVEL", "\"LEVEL\""), ("A B", "\"A B\"")] {
            assert_eq!(ident(Engine::Oracle, name), quoted);
        }
    }

    #[test]
    fn follows_postgres_rules() {
        let object = |schema: &str, name: &str, kind, id| {
            DbObject { schema: schema.into(), name: name.into(), kind, id, system: false }
        };
        let objects = [
            object("public", "Orders", ObjectKind::Table, 1),
            object("public", "order_lines", ObjectKind::Table, 2),
            object("sales", "orders", ObjectKind::Table, 3),
            object("public", "order_sync", ObjectKind::Procedure, 4),
        ];
        let inserts = |sql: &str| -> Vec<String> {
            let scope = scope_in(Engine::Postgres, sql).unwrap();
            suggest(&scope, &objects, &[]).into_iter().map(|s| s.insert).collect()
        };
        assert_eq!(inserts("select * from ord|"), ["\"Orders\"", "order_lines", "sales.orders"]);
        assert_eq!(inserts("select * from sales.|"), ["orders"]);
        assert_eq!(inserts("call ord|"), ["order_sync"]);
        assert!(inserts("select * from t lim|").contains(&"limit".to_string()));
        assert_eq!(scope_in(Engine::Postgres, "select a[1|").map(|s| s.place), None, "a subscript is not a name");
        assert_eq!(scope_in(Engine::Postgres, "select a[|").unwrap().prefix, "");
        assert_eq!(ident(Engine::Postgres, "user"), "\"user\"");
    }

    #[test]
    fn follows_mysql_rules() {
        let object = |name: &str, id| {
            DbObject { schema: "shop".into(), name: name.into(), kind: ObjectKind::Table, id, system: false }
        };
        let objects = [object("Orders", 1), object("order lines", 2)];
        let inserts = |sql: &str| -> Vec<String> {
            let scope = scope_in(Engine::MySql, sql).unwrap();
            suggest(&scope, &objects, &[]).into_iter().map(|s| s.insert).collect()
        };
        assert_eq!(inserts("select * from ord|"), ["Orders", "`order lines`"]);
        assert_eq!(inserts("select * from `ord|`"), ["Orders", "`order lines`"]);
        assert_eq!(inserts("select * from shop.|"), ["Orders", "`order lines`"]);
        for silent in ["select \"a|", "select 1 # a|", "select 'it\\'s |"] {
            assert_eq!(scope_in(Engine::MySql, silent), None, "{silent}");
        }
        assert_eq!(scope_in(Engine::MySql, "select | from shop.orders").unwrap().tables[0].resolve(&objects).unwrap().id, 1);
    }
}
