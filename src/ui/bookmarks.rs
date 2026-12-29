//! Line bookmarks of one editor, shown in its gutter.

use std::{cell::RefCell, ops::Range, rc::Rc};

use gpui::App;
use gpui_component::{
    ActiveTheme as _,
    input::{InputEdit, LineDecoration, LineDecorationProvider},
};

/// Zero-based rows, sorted and unique. Clones share the same rows.
#[derive(Clone, Default)]
pub struct Bookmarks(Rc<RefCell<Vec<usize>>>);

impl Bookmarks {
    pub fn rows(&self) -> Vec<usize> {
        self.0.borrow().clone()
    }

    pub fn set(&self, mut rows: Vec<usize>, line_count: usize) {
        // The file may have become shorter since the bookmarks were saved.
        rows.retain(|r| *r < line_count);
        rows.sort_unstable();
        rows.dedup();
        *self.0.borrow_mut() = rows;
    }

    pub fn toggle(&self, row: usize) {
        let mut rows = self.0.borrow_mut();
        match rows.binary_search(&row) {
            Ok(ix) => drop(rows.remove(ix)),
            Err(ix) => rows.insert(ix, row),
        }
    }

    /// The nearest bookmark in the given direction, wrapping around at the ends.
    pub fn next(&self, row: usize, forward: bool) -> Option<usize> {
        let rows = self.0.borrow();
        if forward {
            rows.iter().find(|r| **r > row).or(rows.first()).copied()
        } else {
            rows.iter().rfind(|r| **r < row).or(rows.last()).copied()
        }
    }

    /// Keeps bookmarks on their lines while the text changes.
    pub fn apply(&self, edit: &InputEdit) {
        let (start, old_end) = (edit.start_position, edit.old_end_position);
        self.shift((start.row, start.column), old_end.row, edit.new_end_position.row);
    }

    fn shift(&self, (start, column): (usize, usize), old_end: usize, new_end: usize) {
        if old_end == new_end {
            return;
        }
        let mut rows = self.0.borrow_mut();
        rows.retain_mut(|row| {
            if *row < start || (*row == start && column > 0) {
                return true;
            }
            if *row >= old_end {
                *row = *row - old_end + new_end;
                return true;
            }
            // Inside the replaced lines: gone unless the new text still has such a line.
            *row < new_end
        });
        rows.dedup();
    }
}

impl LineDecorationProvider for Bookmarks {
    fn line_decorations(&self, visible: Range<usize>, cx: &App) -> Vec<LineDecoration> {
        let color = cx.theme().primary;
        let rows = self.0.borrow();
        let rows = rows.iter().filter(|r| visible.contains(r));
        rows.map(|r| LineDecoration::new(*r).with_gutter_icon("icons/bookmark.svg", color)).collect()
    }

    /// Constant, so the text does not move when the first bookmark is set.
    fn has_gutter_icons(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::Bookmarks;

    fn shifted(start: (usize, usize), old_end: usize, new_end: usize) -> Vec<usize> {
        let b = Bookmarks::default();
        b.set(vec![9, 2, 5, 5, 99], 20);
        b.shift(start, old_end, new_end);
        b.rows()
    }

    #[test]
    fn follows_edits() {
        assert_eq!(shifted((5, 3), 5, 5), [2, 5, 9], "typing in a line");
        assert_eq!(shifted((5, 3), 5, 6), [2, 5, 10], "Enter inside the line");
        assert_eq!(shifted((5, 0), 5, 6), [2, 6, 10], "Enter before the line");
        assert_eq!(shifted((5, 0), 6, 5), [2, 8], "the line deleted");
        assert_eq!(shifted((4, 7), 5, 4), [2, 4, 8], "joined with the line above");
        assert_eq!(shifted((0, 0), 12, 0), Vec::<usize>::new(), "everything deleted");
        assert_eq!(shifted((0, 0), 12, 12), [2, 5, 9], "whole lines rewritten");
    }

    #[test]
    fn navigation_wraps() {
        let b = Bookmarks::default();
        assert_eq!(b.next(0, true), None);
        [5, 2, 9, 5].iter().for_each(|r| b.toggle(*r));
        assert_eq!(b.rows(), [2, 9]);
        assert_eq!([b.next(2, true), b.next(9, true), b.next(9, false), b.next(2, false)], [Some(9), Some(2), Some(2), Some(9)]);
    }
}
