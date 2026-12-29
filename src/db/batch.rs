//! Splits a script on `GO` separators the way SSMS and sqlcmd do.

#[derive(Debug, PartialEq, Eq)]
pub struct Batch<'a> {
    pub sql: &'a str,
    /// 0-based line offset of the batch inside the script.
    pub line: usize,
    pub repeat: u32,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Code,
    /// Inside a quoted region that ends with this byte.
    Quoted(u8),
    /// Block comments nest in T-SQL.
    Comment(u32),
}

pub fn split(script: &str) -> Vec<Batch<'_>> {
    let mut batches = Vec::new();
    let mut state = State::Code;
    let (mut start, mut start_line, mut offset) = (0, 0, 0);

    for (line_no, line) in script.split_inclusive('\n').enumerate() {
        if state == State::Code
            && let Some(repeat) = parse_go(line)
        {
            push(&mut batches, &script[start..offset], start_line, repeat);
            start = offset + line.len();
            start_line = line_no + 1;
        } else {
            state = scan(line.as_bytes(), state);
        }
        offset += line.len();
    }
    push(&mut batches, &script[start..], start_line, 1);
    batches
}

fn push<'a>(batches: &mut Vec<Batch<'a>>, sql: &'a str, line: usize, repeat: u32) {
    if !sql.trim().is_empty() && repeat > 0 {
        batches.push(Batch { sql, line, repeat });
    }
}

/// Returns the repeat count when the line is a batch separator.
fn parse_go(line: &str) -> Option<u32> {
    let line = line.split("--").next()?.trim();
    let rest = line.get(..2).filter(|w| w.eq_ignore_ascii_case("go")).map(|_| &line[2..])?;
    if rest.is_empty() {
        return Some(1);
    }
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    rest.trim().parse().ok()
}

fn scan(line: &[u8], mut state: State) -> State {
    let mut i = 0;
    while i < line.len() {
        let pair = (line[i], line.get(i + 1).copied());
        match state {
            State::Code => match pair {
                (b'-', Some(b'-')) => return State::Code,
                (b'/', Some(b'*')) => {
                    state = State::Comment(1);
                    i += 1;
                }
                (q @ (b'\'' | b'"'), _) => state = State::Quoted(q),
                (b'[', _) => state = State::Quoted(b']'),
                _ => {}
            },
            // A doubled closing quote closes and reopens, or for `]]` must be skipped.
            State::Quoted(end) if pair.0 == end => {
                if pair.1 == Some(end) {
                    i += 1;
                } else {
                    state = State::Code;
                }
            }
            State::Quoted(_) => {}
            State::Comment(depth) => match pair {
                (b'*', Some(b'/')) => {
                    state = if depth == 1 { State::Code } else { State::Comment(depth - 1) };
                    i += 1;
                }
                (b'/', Some(b'*')) => {
                    state = State::Comment(depth + 1);
                    i += 1;
                }
                _ => {}
            },
        }
        i += 1;
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqls(script: &str) -> Vec<(&str, usize, u32)> {
        split(script).into_iter().map(|b| (b.sql.trim(), b.line, b.repeat)).collect()
    }

    #[test]
    fn splits_on_go_and_tracks_lines() {
        assert_eq!(
            sqls("select 1\r\nGO\r\nselect 2\n go 3 -- again\nselect 3"),
            [("select 1", 0, 1), ("select 2", 2, 3), ("select 3", 4, 1)]
        );
    }

    #[test]
    fn ignores_go_inside_strings_comments_and_identifiers() {
        for script in ["select '\nGO\n'", "/* /* x */\nGO\n*/ select 1", "select 1 as [a]]\nGO\n]"] {
            assert_eq!(split(script).len(), 1, "{script}");
        }
        assert_eq!(split("select 1 -- it's\nGO\nselect 2").len(), 2);
        assert_eq!(split("select 'it''s'\nGO\nselect 2").len(), 2);
        assert_eq!(split("GOTO label\ngo_x").len(), 1);
    }

    #[test]
    fn drops_empty_batches() {
        assert!(split("GO\n\nGO\n  ").is_empty());
        assert!(split("").is_empty());
        assert_eq!(sqls("çğ\nGO"), [("çğ", 0, 1)]);
    }
}
