//! Splits PostgreSQL, MySQL and Oracle scripts into single statements the way psql, mysql and SQL*Plus do.

use super::engine::Engine;

#[derive(Debug, PartialEq, Eq)]
pub struct Statement<'a> {
    pub sql: &'a str,
    /// 0-based line offset of the statement inside the script.
    pub line: usize,
}

pub fn split(engine: Engine, script: &str) -> Vec<Statement<'_>> {
    Splitter { engine, script, delimiter: ";", start: 0, counted: (0, 0), statements: Vec::new() }.run()
}

struct Splitter<'a> {
    engine: Engine,
    script: &'a str,
    /// Changed by the mysql client's `DELIMITER` command.
    delimiter: &'a str,
    start: usize,
    /// Position up to which lines are counted, and their number.
    counted: (usize, usize),
    statements: Vec<Statement<'a>>,
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

impl<'a> Splitter<'a> {
    fn run(mut self) -> Vec<Statement<'a>> {
        let script = self.script;
        let bytes = script.as_bytes();
        let mysql = self.engine == Engine::MySql;
        let postgres = self.engine == Engine::Postgres;
        let oracle = self.engine == Engine::Oracle;
        let find = |from: usize, needle: &str| script[from..].find(needle).map(|p| from + p);
        let mut i = 0;
        let mut parens = 0u32;
        // Open BEGIN and CASE blocks of a PostgreSQL routine with an SQL-standard body.
        let mut blocks = 0u32;
        // Whether the current statement has code yet, and its first words.
        let mut code = false;
        let mut words: Vec<&str> = Vec::new();
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            let next = bytes.get(i + 1).copied();
            // MySQL needs white space after `--`; without it, it is two minus signs.
            let dashes = b == b'-'
                && next == Some(b'-')
                && (!mysql || bytes.get(i + 2).is_none_or(|b| b.is_ascii_whitespace()));
            if dashes || (mysql && b == b'#') {
                i = find(i, "\n").unwrap_or(bytes.len());
                continue;
            }
            // `/*!` holds code that MySQL runs, so it counts as part of the statement.
            if b == b'/' && next == Some(b'*') {
                code |= mysql && bytes.get(i + 2) == Some(&b'!');
                i = self.end_of_comment(i);
                continue;
            }
            // A line with only a slash ends any statement, and is the only end of a PL/SQL block.
            if oracle && b == b'/' && self.is_alone_on_line(i) {
                self.push(i, code);
                i += 1;
                self.start = i;
                (code, words) = (false, Vec::new());
                continue;
            }
            if oracle && b == b';' && starts_plsql(&words) {
                i += 1;
                continue;
            }
            if bytes[i..].starts_with(self.delimiter.as_bytes()) && parens == 0 && blocks == 0 {
                self.push(i, code);
                i += self.delimiter.len();
                self.start = i;
                (code, words) = (false, Vec::new());
                continue;
            }
            if b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 {
                let mut end = i;
                // `$` may be part of a name, but `end$$` ends with the delimiter `$$`.
                let delimited = |at: usize| self.delimiter.starts_with('$') && bytes[at..].starts_with(self.delimiter.as_bytes());
                while end < bytes.len() && (is_word(bytes[end]) || bytes[end] == b'$') && !delimited(end) {
                    end += 1;
                }
                let word = &script[i..end];
                if mysql && !code && word.eq_ignore_ascii_case("delimiter") {
                    let line_end = find(i, "\n").unwrap_or(bytes.len());
                    if let Some(new) = script[end..line_end].split_whitespace().next() {
                        self.delimiter = new;
                    }
                    i = line_end;
                    self.start = i;
                    continue;
                }
                code = true;
                if words.len() < 5 {
                    words.push(word);
                }
                if postgres && parens == 0 && creates_routine(&words) {
                    if word.eq_ignore_ascii_case("begin") || (blocks > 0 && word.eq_ignore_ascii_case("case")) {
                        blocks += 1;
                    } else if word.eq_ignore_ascii_case("end") {
                        blocks = blocks.saturating_sub(1);
                    }
                }
                // E'...' is the PostgreSQL string with backslash escapes.
                i = match word {
                    "e" | "E" if postgres && bytes.get(end) == Some(&b'\'') => self.end_of_quote(end, true),
                    "q" | "Q" | "nq" | "nQ" | "Nq" | "NQ" if oracle && bytes.get(end) == Some(&b'\'') => {
                        self.end_of_q_quote(end)
                    }
                    _ => end,
                };
                continue;
            }
            code = true;
            i = match b {
                b'\'' => self.end_of_quote(i, mysql),
                b'"' => self.end_of_quote(i, mysql),
                b'`' if mysql => self.end_of_quote(i, false),
                b'$' if postgres => self.end_of_dollar_quote(i),
                b'(' => {
                    // Elsewhere a missing parenthesis should not swallow the statements after it.
                    parens += u32::from(postgres);
                    i + 1
                }
                b')' => {
                    parens = parens.saturating_sub(1);
                    i + 1
                }
                // `$1` and digits; a `$` inside a number or name does not start a quote.
                b'0'..=b'9' => bytes[i..].iter().position(|b| !is_word(*b)).map_or(bytes.len(), |p| i + p),
                _ => i + 1,
            };
        }
        self.push(bytes.len(), code);
        self.statements
    }

    fn push(&mut self, end: usize, code: bool) {
        if !code {
            return;
        }
        let text = &self.script[self.start..end];
        let sql = text.trim_start();
        let start = end - sql.len();
        let line = self.counted.1 + self.script[self.counted.0..start].matches('\n').count();
        self.counted = (start, line);
        self.statements.push(Statement { sql: sql.trim_end(), line });
    }

    fn end_of_comment(&self, start: usize) -> usize {
        let bytes = self.script.as_bytes();
        let (mut i, mut depth) = (start + 2, 1);
        while i < bytes.len() {
            match (bytes[i], bytes.get(i + 1)) {
                (b'*', Some(b'/')) => {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        return i;
                    }
                }
                // Comments nest in PostgreSQL only.
                (b'/', Some(b'*')) if self.engine == Engine::Postgres => {
                    depth += 1;
                    i += 2;
                }
                _ => i += 1,
            }
        }
        bytes.len()
    }

    /// A doubled quote closes and reopens, which needs no special handling.
    fn end_of_quote(&self, start: usize, escapes: bool) -> usize {
        let bytes = self.script.as_bytes();
        let mut i = start + 1;
        while i < bytes.len() {
            if escapes && bytes[i] == b'\\' {
                i += 2;
            } else if bytes[i] == bytes[start] {
                return i + 1;
            } else {
                i += 1;
            }
        }
        bytes.len()
    }

    /// `q'[it's]'`, where the bracket may be any character.
    fn end_of_q_quote(&self, quote: usize) -> usize {
        let Some(open) = self.script[quote + 1..].chars().next() else { return self.script.len() };
        let close = match open {
            '[' => ']',
            '(' => ')',
            '{' => '}',
            '<' => '>',
            other => other,
        };
        let text = quote + 1 + open.len_utf8();
        let end = format!("{close}'");
        self.script[text..].find(&end).map_or(self.script.len(), |p| text + p + end.len())
    }

    fn is_alone_on_line(&self, at: usize) -> bool {
        let before = self.script[..at].rsplit('\n').next().unwrap_or_default();
        let after = self.script[at + 1..].split('\n').next().unwrap_or_default();
        before.trim().is_empty() && after.trim().is_empty()
    }

    /// `$$...$$` or `$tag$...$tag$`.
    fn end_of_dollar_quote(&self, start: usize) -> usize {
        let bytes = self.script.as_bytes();
        let tag = bytes[start + 1..].iter().position(|b| !is_word(*b)).map_or(bytes.len(), |p| start + 1 + p);
        let starts_with_digit = bytes.get(start + 1).is_some_and(u8::is_ascii_digit);
        if bytes.get(tag) != Some(&b'$') || starts_with_digit {
            return start + 1;
        }
        let quote = &self.script[start..=tag];
        self.script[tag + 1..].find(quote).map_or(bytes.len(), |p| tag + 1 + p + quote.len())
    }
}

fn creates_routine(words: &[&str]) -> bool {
    let is = |ix: usize, options: &[&str]| {
        words.get(ix).is_some_and(|w: &&str| options.iter().any(|o| w.eq_ignore_ascii_case(o)))
    };
    let kind = &["function", "procedure"];
    is(0, &["create"]) && (is(1, kind) || (is(1, &["or"]) && is(2, &["replace"]) && is(3, kind)))
}

/// Whether a statement of Oracle holds semicolons of its own.
fn starts_plsql(words: &[&str]) -> bool {
    let is = |word: &str, options: &[&str]| options.iter().any(|o| word.eq_ignore_ascii_case(o));
    let Some((first, rest)) = words.split_first() else { return false };
    if is(first, &["begin", "declare"]) {
        return true;
    }
    if is(first, &["with"]) {
        return rest.first().is_some_and(|w| is(w, &["function", "procedure"]));
    }
    let mut kind = rest.iter().skip_while(|w| is(w, &["or", "replace", "editionable", "noneditionable"]));
    is(first, &["create"])
        && kind.next().is_some_and(|w| is(w, &["function", "procedure", "package", "trigger", "type"]))
}

/// Like the splitter, for a single statement of Oracle.
pub fn is_plsql(sql: &str) -> bool {
    let words = skip_comments(sql).split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty());
    starts_plsql(&words.take(5).collect::<Vec<_>>())
}

/// The statement without the comments before it.
pub fn skip_comments(sql: &str) -> &str {
    let mut rest = sql.trim_start();
    loop {
        let after = if rest.starts_with("--") {
            rest.split_once('\n')
        } else if rest.starts_with("/*") {
            rest.split_once("*/")
        } else {
            return rest;
        };
        rest = after.map_or("", |(_, after)| after.trim_start());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg(script: &str) -> Vec<(&str, usize)> {
        split(Engine::Postgres, script).into_iter().map(|s| (s.sql, s.line)).collect()
    }

    fn my(script: &str) -> Vec<(&str, usize)> {
        split(Engine::MySql, script).into_iter().map(|s| (s.sql, s.line)).collect()
    }

    #[test]
    fn splits_and_tracks_lines() {
        assert_eq!(pg("select 1;\r\n\nselect\n2 ;; ;\nselect 3"), [("select 1", 0), ("select\n2", 2), ("select 3", 4)]);
        assert_eq!(pg("  -- only a comment\n;/* x */"), []);
        assert_eq!(pg("-- note\nselect 1"), [("-- note\nselect 1", 0)]);
        assert_eq!(my("select 'ç;ğ'; select 2"), [("select 'ç;ğ'", 0), ("select 2", 0)]);
    }

    #[test]
    fn respects_postgres_quoting() {
        for one in [
            "select ';'';'",
            r"select E'a\';b'",
            r#"select ";""#,
            "do $$ begin; end; $$",
            "do $a$ x; $$ ; $a$",
            "select 1 /* ; /* ; */ ; */",
            "create rule r as on insert to t do (select 1; select 2)",
            "create function f() returns int begin atomic select case when true then 1 end; select 2; end",
            "create or replace procedure p() begin atomic select 1; end",
        ] {
            assert_eq!(pg(one).len(), 1, "{one}");
        }
        assert_eq!(pg(r"select 'a\'; select 2").len(), 2, "plain strings have no escapes");
        assert_eq!(pg("begin; select 1; end; select 2").len(), 4);
        assert_eq!(pg("prepare q as select $1; execute q(1)").len(), 2);
        assert_eq!(pg("select a$b$ from t; select 1").len(), 2);
    }

    #[test]
    fn respects_mysql_quoting() {
        for one in [r"select 'a\';b'", "select `;`", r#"select ";""#, "select 1 # ;", "select 1 -- ;", "/*!40101 SET a=1 */"] {
            assert_eq!(my(one).len(), 1, "{one}");
        }
        assert_eq!(my("select 1--1; select 2").len(), 2);
        assert_eq!(my("select (1; select 2").len(), 2);
    }

    #[test]
    fn follows_oracle_rules() {
        let ora = |script| split(Engine::Oracle, script).into_iter().map(|s| (s.sql, s.line)).collect::<Vec<_>>();
        assert_eq!(ora("select 1 from dual;\nselect 4\n/\n2 from dual"), [
            ("select 1 from dual", 0),
            ("select 4", 1),
            ("2 from dual", 3)
        ]);
        assert_eq!(ora("begin\n  a; b;\nend;\n/\nselect 1 from dual"), [
            ("begin\n  a; b;\nend;", 0),
            ("select 1 from dual", 4)
        ]);
        for one in [
            "declare x int; begin null; end;",
            "/* a; */ create or replace noneditionable package p as x int; end;\n/\n",
            "create type body t as member function f return int is begin return 1; end; end;",
            "select q'[it's; ]' from dual",
            "select nq'!it's;!' from dual",
            "select ';' from dual -- ;",
            "select 6 / 2 from dual",
        ] {
            assert_eq!(ora(one).len(), 1, "{one}");
        }
        assert_eq!(ora("create table t (a int); create index i on t (a);").len(), 2);
        assert!(is_plsql("-- x\ncreate or replace trigger t before") && !is_plsql("create table t"));
        assert_eq!(skip_comments("/* a */ -- b\n x"), "x");
        assert_eq!(skip_comments("-- only"), "");
    }

    #[test]
    fn follows_the_delimiter_command() {
        let script = "select 0;\nDELIMITER $$\ncreate procedure p() begin select 1; select 2; end$$\nDELIMITER ;\nselect 3;";
        assert_eq!(
            my(script),
            [("select 0", 0), ("create procedure p() begin select 1; select 2; end", 2), ("select 3", 4)]
        );
    }

    #[test]
    fn survives_unfinished_input() {
        for script in ["'", "\"", "/*", "$$", "$", "$a", "E'\\", "`", "delimiter", "--", "é'\\", "ş$ğ$", "q'", "q'ş", "/", "/* /"] {
            split(Engine::Postgres, script);
            split(Engine::MySql, script);
            split(Engine::Oracle, script);
            skip_comments(script);
        }
    }
}
