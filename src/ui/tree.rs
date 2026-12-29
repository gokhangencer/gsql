//! Keyboard movement shared by the trees in the side panel.

use gpui::{Keystroke, ScrollStrategy, UniformListScrollHandle};

pub const ROW_HEIGHT: f32 = 24.;

/// What the keyboard needs to know about a row.
#[derive(Clone, Copy)]
pub struct RowState {
    pub depth: usize,
    pub expandable: bool,
    pub open: bool,
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Select(usize),
    /// Open or close the row.
    Toggle(usize),
    /// Enter on a row.
    Activate(usize),
    /// Back to the editor.
    Leave,
}

/// Rows that fit on the screen, for Page Up and Page Down.
pub fn page(scroll: &UniformListScrollHandle) -> usize {
    let height = scroll.0.borrow().last_item_size.map_or(0., |size| f32::from(size.item.height));
    ((height / ROW_HEIGHT) as usize).saturating_sub(1).max(1)
}

pub fn reveal(scroll: &UniformListScrollHandle, ix: usize) {
    scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
}

/// The effect of a key, or `None` when the key means nothing here. Without a selection every movement
/// starts at the first row.
pub fn step(
    key: &Keystroke,
    selected: Option<usize>,
    count: usize,
    page: usize,
    row: impl Fn(usize) -> RowState,
) -> Option<Step> {
    if key.modifiers.modified() {
        return None;
    }
    if key.key == "escape" {
        return Some(Step::Leave);
    }
    let last = count.checked_sub(1)?;
    let moves = matches!(key.key.as_str(), "up" | "down" | "pageup" | "pagedown" | "left" | "right");
    let Some(at) = selected.filter(|at| *at <= last) else {
        return match key.key.as_str() {
            "end" => Some(Step::Select(last)),
            "home" => Some(Step::Select(0)),
            _ => moves.then_some(Step::Select(0)),
        };
    };
    let current = row(at);
    Some(match key.key.as_str() {
        "up" => Step::Select(at.saturating_sub(1)),
        "down" => Step::Select((at + 1).min(last)),
        "pageup" => Step::Select(at.saturating_sub(page)),
        "pagedown" => Step::Select((at + page).min(last)),
        "home" => Step::Select(0),
        "end" => Step::Select(last),
        "right" if current.expandable && !current.open => Step::Toggle(at),
        // Into the row, if it has any contents.
        "right" if at < last && row(at + 1).depth > current.depth => Step::Select(at + 1),
        "left" if current.expandable && current.open => Step::Toggle(at),
        "left" => Step::Select((0..at).rev().find(|ix| row(*ix).depth < current.depth).unwrap_or(at)),
        "space" if current.expandable => Step::Toggle(at),
        "enter" => Step::Activate(at),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_move_open_and_close() {
        // server > (closed db, open db > folder), server
        let rows = [(0, true, true), (1, true, false), (1, true, true), (2, false, false), (0, true, false)];
        let press = |key: &'static str, at: Option<usize>| {
            step(&Keystroke::parse(key).unwrap(), at, rows.len(), 3, |ix| {
                let (depth, expandable, open) = rows[ix];
                RowState { depth, expandable, open }
            })
        };
        assert_eq!(press("down", None), Some(Step::Select(0)));
        assert_eq!(press("down", Some(0)), Some(Step::Select(1)));
        assert_eq!(press("down", Some(4)), Some(Step::Select(4)));
        assert_eq!(press("up", Some(0)), Some(Step::Select(0)));
        assert_eq!(press("pagedown", Some(0)), Some(Step::Select(3)));
        assert_eq!(press("end", None), Some(Step::Select(4)));
        assert_eq!(press("right", Some(1)), Some(Step::Toggle(1)));
        assert_eq!(press("right", Some(2)), Some(Step::Select(3)));
        assert_eq!(press("right", Some(3)), None);
        assert_eq!(press("left", Some(3)), Some(Step::Select(2)));
        assert_eq!(press("left", Some(2)), Some(Step::Toggle(2)));
        assert_eq!(press("left", Some(1)), Some(Step::Select(0)));
        assert_eq!(press("enter", Some(3)), Some(Step::Activate(3)));
        assert_eq!(press("enter", None), None);
        assert_eq!(press("ctrl-down", Some(1)), None);
        assert_eq!(press("escape", None), Some(Step::Leave));
    }
}
