//! Which cells of a result are selected. Lines are those on the screen, columns are counted without the row numbers.

use std::ops::{Range, RangeInclusive};

pub type Cell = (usize, usize);

/// Two opposite corners. Extending the selection moves `to`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Block {
    from: Cell,
    to: Cell,
}

impl Block {
    fn lines(&self) -> RangeInclusive<usize> {
        self.from.0.min(self.to.0)..=self.from.0.max(self.to.0)
    }

    fn cols(&self) -> RangeInclusive<usize> {
        self.from.1.min(self.to.1)..=self.from.1.max(self.to.1)
    }
}

#[derive(Default)]
pub struct Selection(Vec<Block>);

impl Selection {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Starts over with a block, or adds one to those there are.
    pub fn start(&mut self, from: Cell, to: Cell, add: bool) {
        if !add {
            self.0.clear();
        }
        self.0.push(Block { from, to });
    }

    /// Moves the free corner of the last block.
    pub fn extend(&mut self, to: Cell) {
        match self.0.last_mut() {
            Some(block) => block.to = to,
            None => self.start(to, to, false),
        }
    }

    /// Like `extend`, up to whole rows or columns, for which the fixed corner has to move to the last one too.
    pub fn extend_lines(&mut self, line: usize, last_col: usize) {
        self.extend((line, 0));
        self.0.last_mut().into_iter().for_each(|block| block.from.1 = last_col);
    }

    pub fn extend_cols(&mut self, col: usize, last_line: usize) {
        self.extend((0, col));
        self.0.last_mut().into_iter().for_each(|block| block.from.0 = last_line);
    }

    /// The corner that moves, which is also the current cell of the table.
    pub fn head(&self) -> Option<Cell> {
        self.0.last().map(|block| block.to)
    }

    /// The current cell was moved by something else, which ends a larger selection.
    pub fn follow(&mut self, cell: Cell) {
        if self.head() != Some(cell) {
            self.start(cell, cell, false);
        }
    }

    pub fn contains(&self, (line, col): Cell) -> bool {
        self.0.iter().any(|block| block.lines().contains(&line) && block.cols().contains(&col))
    }

    /// The only cell, if it is just one.
    pub fn single(&self) -> Option<Cell> {
        let first = self.0.first()?;
        self.0.iter().all(|block| block.from == first.from && block.to == first.from).then_some(first.from)
    }

    /// Lines with selected cells, in order and each only once.
    pub fn lines(&self, count: usize) -> Vec<Range<usize>> {
        merged(self.0.iter().map(Block::lines), count)
    }

    pub fn cols(&self, count: usize) -> Vec<Range<usize>> {
        merged(self.0.iter().map(Block::cols), count)
    }
}

fn merged(ranges: impl Iterator<Item = RangeInclusive<usize>>, count: usize) -> Vec<Range<usize>> {
    let mut ranges: Vec<_> = ranges.map(|r| *r.start()..(*r.end() + 1).min(count)).filter(|r| !r.is_empty()).collect();
    ranges.sort_by_key(|r| r.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// Adds decimal numbers without rounding.
#[derive(Default)]
pub struct Sum {
    digits: i128,
    scale: u32,
}

impl Sum {
    /// `None` for anything that is not a plain decimal number, or too large.
    pub fn add(&mut self, number: &str) -> Option<()> {
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        let digits: i128 = format!("{whole}{fraction}").parse().ok()?;
        let scale = fraction.len() as u32;
        let to = scale.max(self.scale);
        let grow = |digits: i128, by: u32| digits.checked_mul(10i128.checked_pow(by)?);
        self.digits = grow(self.digits, to - self.scale)?.checked_add(grow(digits, to - scale)?)?;
        self.scale = to;
        Some(())
    }
}

impl std::fmt::Display for Sum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let digits = format!("{:0width$}", self.digits.unsigned_abs(), width = self.scale as usize + 1);
        let (whole, fraction) = digits.split_at(digits.len() - self.scale as usize);
        let sign = if self.digits < 0 { "-" } else { "" };
        let point = if fraction.is_empty() { "" } else { "." };
        write!(f, "{sign}{whole}{point}{fraction}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_grow_from_their_fixed_corner() {
        let mut s = Selection::default();
        s.start((5, 2), (5, 2), false);
        assert_eq!(s.single(), Some((5, 2)));
        s.extend((3, 4));
        assert!(s.contains((4, 3)) && s.contains((5, 2)) && !s.contains((6, 3)) && !s.contains((4, 1)));
        assert_eq!((s.single(), s.head()), (None, Some((3, 4))));
        s.extend((7, 0));
        assert!(s.contains((7, 0)) && !s.contains((4, 2)));
        s.extend_lines(6, 9);
        assert_eq!((s.lines(100), s.cols(10)), (vec![5..7], vec![0..10]));
        s.follow((6, 0));
        assert_eq!(s.lines(100), [5..7], "the current cell has not moved");
        s.follow((1, 1));
        assert_eq!(s.single(), Some((1, 1)));
    }

    #[test]
    fn several_blocks_are_merged_and_cut_to_the_result() {
        let mut s = Selection::default();
        s.start((8, 0), (6, 0), false);
        s.start((0, 3), (1, 3), true);
        s.start((2, 3), (2, 3), true);
        assert_eq!((s.lines(8), s.cols(4)), (vec![0..3, 6..8], vec![0..1, 3..4]));
        assert!(!s.contains((0, 0)));
    }

    #[test]
    fn sums_are_exact() {
        let sum = |numbers: &[&str]| {
            let mut sum = Sum::default();
            numbers.iter().try_for_each(|n| sum.add(n)).map(|()| sum.to_string())
        };
        assert_eq!(sum(&["0.1", "0.2", "-1"]).as_deref(), Some("-0.7"));
        assert_eq!(sum(&["1.50", "2"]).as_deref(), Some("3.50"));
        assert_eq!(sum(&["-0.05"]).as_deref(), Some("-0.05"));
        assert_eq!(sum(&["7", "8"]).as_deref(), Some("15"));
        assert_eq!(sum(&["1", "1e5"]), None);
        assert_eq!(sum(&[&"9".repeat(38), &"9".repeat(38)]), None);
    }
}
