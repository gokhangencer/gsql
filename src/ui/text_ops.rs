//! Pure text transformations behind the editor shortcuts.

use std::ops::Range;

/// Expands a selection to the whole lines it touches. A selection that ends at the very start of
/// a line does not include that line, matching SSMS.
pub fn line_range(text: &str, selection: Range<usize>) -> Range<usize> {
    let start = text[..selection.start].rfind('\n').map_or(0, |i| i + 1);
    let end = if selection.end > selection.start && text[..selection.end].ends_with('\n') {
        selection.end - 1
    } else {
        text[selection.end..].find('\n').map_or(text.len(), |i| selection.end + i)
    };
    start..end
}

/// `mark` is `--`, or `-- ` for MySQL, where two dashes alone are minus signs.
pub fn comment(lines: &str, mark: &str) -> String {
    map_lines(lines, |line| if line.trim().is_empty() { line.to_string() } else { format!("{mark}{line}") })
}

pub fn uncomment(lines: &str, mark: &str) -> String {
    map_lines(lines, |line| {
        let indent = line.len() - line.trim_start().len();
        match line[indent..].strip_prefix(mark).or(line[indent..].strip_prefix("--")) {
            Some(rest) => format!("{}{rest}", &line[..indent]),
            None => line.to_string(),
        }
    })
}

fn map_lines(lines: &str, f: impl Fn(&str) -> String) -> String {
    lines.split('\n').map(f).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_round_trip() {
        let text = "a\n  b\n\nc";
        assert_eq!(comment(text, "--"), "--a\n--  b\n\n--c");
        for mark in ["--", "-- "] {
            assert_eq!(uncomment(&comment(text, mark), mark), text);
        }
        assert_eq!(uncomment("  -- x", "--"), "   x");
        assert_eq!(uncomment("--x", "-- "), "x");
    }

    #[test]
    fn selects_whole_lines() {
        let text = "one\ntwo\nthree";
        assert_eq!(&text[line_range(text, 5..5)], "two");
        assert_eq!(&text[line_range(text, 1..8)], "one\ntwo");
        assert_eq!(&text[line_range(text, 1..9)], text);
        assert_eq!(line_range("", 0..0), 0..0);
    }
}
