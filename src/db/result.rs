//! Compact, append-only result storage. A cell costs its text plus four bytes, with no per-cell
//! allocation, so large results stay far smaller than a `Vec<Vec<String>>`.

use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnMeta {
    pub name: String,
    pub numeric: bool,
}

/// Marks a NULL cell in the high bit of its end offset.
const NULL_BIT: u32 = 1 << 31;
/// Keeps end offsets clear of `NULL_BIT` even when many huge values land in one chunk.
const MAX_CHUNK_TEXT: usize = 1 << 30;

#[derive(Debug, Default)]
pub struct RowChunk {
    text: String,
    ends: Vec<u32>,
    columns: usize,
}

impl RowChunk {
    /// Every chunk but the last of a result set holds exactly this many rows.
    pub const ROWS: usize = 256;

    pub fn new(columns: usize) -> Self {
        Self { text: String::new(), ends: Vec::with_capacity(columns * Self::ROWS), columns }
    }

    /// Appends a cell. `write` returns false for NULL.
    pub fn push(&mut self, write: impl FnOnce(&mut String) -> bool) {
        let start = self.text.len();
        let not_null = write(&mut self.text);
        if self.text.len() > MAX_CHUNK_TEXT {
            self.text.truncate(start);
            self.text.push_str("<value too large to display>");
        }
        let end = self.text.len() as u32;
        self.ends.push(if not_null { end } else { end | NULL_BIT });
    }

    pub fn rows(&self) -> usize {
        self.ends.len().checked_div(self.columns).unwrap_or(0)
    }

    pub fn is_full(&self) -> bool {
        self.rows() >= Self::ROWS
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.text.capacity() + self.ends.capacity() * size_of::<u32>()
    }

    fn shrink(&mut self) {
        self.text.shrink_to_fit();
        self.ends.shrink_to_fit();
    }

    fn cell(&self, row: usize, col: usize) -> Option<&str> {
        let ix = row * self.columns + col;
        let end = *self.ends.get(ix)?;
        if end & NULL_BIT != 0 {
            return None;
        }
        let start = if ix == 0 { 0 } else { self.ends[ix - 1] & !NULL_BIT };
        self.text.get(start as usize..end as usize)
    }
}

/// Clones share the rows.
#[derive(Clone, Debug, Default)]
pub struct ResultSet {
    pub columns: Vec<ColumnMeta>,
    chunks: Vec<Arc<RowChunk>>,
    rows: usize,
    bytes: usize,
    /// Rows received after the memory limit was reached. They are counted but not kept.
    pub dropped: usize,
}

impl ResultSet {
    pub fn new(columns: Vec<ColumnMeta>) -> Self {
        Self { columns, ..Default::default() }
    }

    /// Keeps the chunk unless it would exceed `budget` bytes. Returns the bytes kept.
    pub fn append(&mut self, mut chunk: RowChunk, budget: usize) -> usize {
        chunk.shrink();
        let bytes = chunk.bytes();
        // Once a chunk is dropped every later one must be too, or row indices would shift.
        if self.dropped > 0 || bytes > budget {
            self.dropped += chunk.rows();
            return 0;
        }
        self.rows += chunk.rows();
        self.bytes += bytes;
        self.chunks.push(Arc::new(chunk));
        bytes
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// `None` is SQL NULL.
    pub fn cell(&self, row: usize, col: usize) -> Option<&str> {
        self.chunks.get(row / RowChunk::ROWS)?.cell(row % RowChunk::ROWS, col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(rows: std::ops::Range<usize>) -> RowChunk {
        let mut chunk = RowChunk::new(2);
        for r in rows {
            chunk.push(|t| {
                t.push_str(&r.to_string());
                true
            });
            chunk.push(|_| r % 2 == 0);
        }
        chunk
    }

    #[test]
    fn cells_round_trip_across_chunks() {
        let mut set = ResultSet::new(vec![]);
        set.append(chunk(0..256), usize::MAX);
        set.append(chunk(256..300), usize::MAX);
        assert_eq!(set.rows(), 300);
        for r in 0..300 {
            assert_eq!(set.cell(r, 0), Some(r.to_string().as_str()));
            assert_eq!(set.cell(r, 1), (r % 2 == 0).then_some(""));
        }
        assert_eq!(set.cell(300, 0), None);
    }

    #[test]
    fn over_budget_rows_are_counted_not_kept() {
        let mut set = ResultSet::new(vec![]);
        set.append(chunk(0..256), usize::MAX);
        assert_eq!(set.append(chunk(256..512), 10), 0);
        assert_eq!(set.append(chunk(512..520), usize::MAX), 0);
        assert_eq!((set.rows(), set.dropped), (256, 264));
    }
}
