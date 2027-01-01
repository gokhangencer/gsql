//! Writes results to CSV and Excel files.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
};

use rust_xlsxwriter::{Format as Style, Workbook};

use crate::db::ResultSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv,
    Excel,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Excel => "xlsx",
        }
    }
}

/// A result as it is shown.
pub struct Table {
    pub set: ResultSet,
    /// Values changed since the query ran, by row and column.
    pub changed: HashMap<(usize, usize), Option<String>>,
    /// The rows to write. Those after the end of `set` were added and are in `changed` only.
    pub rows: Vec<usize>,
}

impl Table {
    fn cell(&self, row: usize, col: usize) -> Option<&str> {
        self.changed.get(&(row, col)).map_or_else(|| self.set.cell(row, col), |value| value.as_deref())
    }
}

/// Rows below the header that fit on an Excel sheet.
const EXCEL_ROWS: usize = (1 << 20) - 1;
const EXCEL_CELL: usize = 32_767;

/// The file is replaced in one step, so a failed export leaves no half of one.
pub fn write(path: &Path, format: Format, table: &Table) -> Result<(), String> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".sqlnook-tmp");
    let temp = path.with_file_name(name);
    let written = match format {
        Format::Csv => csv(&temp, table).map_err(|e| e.to_string()),
        Format::Excel => excel(&temp, table),
    };
    written.and_then(|()| fs::rename(&temp, path).map_err(|e| e.to_string())).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

/// UTF-8 with BOM, without which Excel takes it for the ANSI code page. NULL is an empty field and an
/// empty text is `""`, as PostgreSQL does it.
fn csv(path: &Path, table: &Table) -> std::io::Result<()> {
    let mut out = BufWriter::with_capacity(1 << 16, File::create(path)?);
    out.write_all(b"\xEF\xBB\xBF")?;
    let columns = &table.set.columns;
    for (ix, column) in columns.iter().enumerate() {
        field(&mut out, ix, Some(&column.name))?;
    }
    out.write_all(b"\r\n")?;
    for &row in &table.rows {
        for ix in 0..columns.len() {
            field(&mut out, ix, table.cell(row, ix))?;
        }
        out.write_all(b"\r\n")?;
    }
    out.flush()
}

fn field(out: &mut impl Write, ix: usize, value: Option<&str>) -> std::io::Result<()> {
    if ix > 0 {
        out.write_all(b",")?;
    }
    match value {
        None => Ok(()),
        Some(value) if value.is_empty() || value.contains([',', '"', '\n', '\r']) || value.trim() != value => {
            write!(out, "\"{}\"", value.replace('"', "\"\""))
        }
        Some(value) => out.write_all(value.as_bytes()),
    }
}

fn excel(path: &Path, table: &Table) -> Result<(), String> {
    let (rows, columns) = (table.rows.len(), &table.set.columns);
    if rows > EXCEL_ROWS {
        return Err(format!("An Excel sheet holds {EXCEL_ROWS} rows, the result has {rows}. Export to CSV instead."));
    }
    let error = |e: rust_xlsxwriter::XlsxError| e.to_string();
    let mut book = Workbook::new();
    // Rows go to the disk as they are written instead of staying in memory.
    let sheet = book.add_worksheet_with_constant_memory().map_err(error)?;
    let bold = Style::new().set_bold();
    sheet.set_freeze_panes(1, 0).map_err(error)?;
    for (ix, column) in columns.iter().enumerate() {
        let col = u16::try_from(ix).map_err(|_| "The result has too many columns for Excel.")?;
        let widest = table.rows.iter().take(50).filter_map(|row| table.cell(*row, ix)).map(|v| v.chars().take(60).count());
        let widest = widest.chain([column.name.chars().count(), 6]).max().unwrap_or(6);
        sheet.set_column_width(col, widest as f64 + 2.).map_err(error)?;
        sheet.write_string_with_format(0, col, &column.name, &bold).map_err(error)?;
    }
    for (at, &row) in table.rows.iter().enumerate() {
        for (ix, column) in columns.iter().enumerate() {
            let Some(value) = table.cell(row, ix) else { continue };
            let (line, col) = (at as u32 + 1, ix as u16);
            let number = Some(value).filter(|_| column.numeric).and_then(exact_number);
            let written = match number {
                Some(number) => sheet.write_number(line, col, number),
                None if value.encode_utf16().count() > EXCEL_CELL => {
                    return Err(format!(
                        "Row {}, column {} is longer than an Excel cell allows. Export to CSV instead.",
                        at + 1,
                        column.name
                    ));
                }
                None => sheet.write_string(line, col, value),
            };
            written.map_err(error)?;
        }
    }
    book.save(path).map_err(error)
}

/// Excel keeps 15 digits. Longer numbers, such as many ids, stay text rather than being changed.
fn exact_number(text: &str) -> Option<f64> {
    let mantissa = text.split(['e', 'E']).next()?;
    let digits = mantissa.bytes().filter(u8::is_ascii_digit).skip_while(|b| *b == b'0').count();
    text.parse::<f64>().ok().filter(|n| digits <= 15 && n.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ColumnMeta, RowChunk};

    fn table(rows: &[[Option<&str>; 2]]) -> Table {
        let meta = |name: &str, numeric| ColumnMeta { name: name.into(), numeric };
        let mut set = ResultSet::new(vec![meta("no", true), meta("a,b", false)]);
        let mut chunk = RowChunk::new(2);
        for cell in rows.iter().flatten() {
            chunk.push(|out| cell.map(|c| out.push_str(c)).is_some());
        }
        set.append(chunk, usize::MAX);
        let rows = (0..set.rows()).collect();
        Table { set, changed: HashMap::from([((0, 0), Some("9".into()))]), rows }
    }

    #[test]
    fn csv_quotes_only_what_needs_it() {
        let path = std::env::temp_dir().join(format!("sqlnook-test-{}.csv", std::process::id()));
        let table = table(&[[Some("1"), Some("a\"b\nş")], [None, Some("")], [Some("3"), Some(" x")]]);
        write(&path, Format::Csv, &table).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(text, "\u{feff}no,\"a,b\"\r\n9,\"a\"\"b\nş\"\r\n,\"\"\r\n3,\" x\"\r\n");
    }

    #[test]
    fn writes_every_row_of_a_long_result() {
        let mut set = ResultSet::new(vec![ColumnMeta { name: "n".into(), numeric: true }]);
        for first in (0..1000).step_by(RowChunk::ROWS) {
            let mut chunk = RowChunk::new(1);
            for n in first..(first + RowChunk::ROWS).min(1000) {
                chunk.push(|out| {
                    out.push_str(&n.to_string());
                    true
                });
            }
            set.append(chunk, usize::MAX);
        }
        let path = std::env::temp_dir().join(format!("sqlnook-test-long-{}.csv", std::process::id()));
        write(&path, Format::Csv, &Table { set, changed: HashMap::new(), rows: (0..1000).collect() }).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(text.lines().skip(1).map(|l| l.parse::<usize>().unwrap()).eq(0..1000));
    }

    #[test]
    fn excel_keeps_long_numbers_and_refuses_what_does_not_fit() {
        assert_eq!(exact_number("-12.50"), Some(-12.5));
        assert_eq!(exact_number("0.000000000000000001"), Some(1e-18));
        assert_eq!(exact_number("1234567890123456"), None);
        let path = std::env::temp_dir().join(format!("sqlnook-test-{}.xlsx", std::process::id()));
        write(&path, Format::Excel, &table(&[[Some("1"), Some("=1+1")]])).unwrap();
        assert!(fs::read(&path).unwrap().starts_with(b"PK"));
        let long = "x".repeat(EXCEL_CELL + 1);
        assert!(write(&path, Format::Excel, &table(&[[None, Some(&long)]])).unwrap_err().contains("Row 1"));
        assert!(path.exists(), "a failed export keeps the old file");
        fs::remove_file(&path).unwrap();
    }
}
