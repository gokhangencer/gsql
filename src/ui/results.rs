//! Result grid. Only visible cells are turned into UI elements.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    input::{Escape, Input, InputState},
    menu::{PopupMenu, PopupMenuItem},
    table::{Column, TableDelegate, TableState},
};

use super::QueryTab;
use crate::db::ResultSet;

/// The cell that is being typed in. Columns are counted without the row numbers here.
pub struct CellEditor {
    pub row: usize,
    pub col: usize,
    pub input: Entity<InputState>,
    pub _subscription: Subscription,
}

pub struct ResultGrid {
    pub set: ResultSet,
    /// Changes that are not saved yet, by row and column.
    pub edits: BTreeMap<(usize, usize), Option<String>>,
    /// What saving changed in the database since the query ran.
    pub saved: HashMap<(usize, usize), Option<String>>,
    pub editor: Option<CellEditor>,
    /// Rows added below those of the query, saved or not.
    pub added: usize,
    /// Added rows that are not saved yet.
    pub new: BTreeSet<usize>,
    /// Rows to delete when saving.
    pub deleted: BTreeSet<usize>,
    /// Rows that are not shown any more. All other row numbers stay as they are.
    pub gone: BTreeSet<usize>,
    /// Saved rows whose other values are not known.
    pub incomplete: BTreeSet<usize>,
    tab: WeakEntity<QueryTab>,
}

/// Longest text drawn in a cell. Copying always uses the full value.
const MAX_CELL_CHARS: usize = 200;

impl ResultGrid {
    pub fn new(set: ResultSet, tab: WeakEntity<QueryTab>) -> Self {
        Self { set, edits: BTreeMap::new(), saved: HashMap::new(), editor: None, added: 0, new: BTreeSet::new(), deleted: BTreeSet::new(), gone: BTreeSet::new(), incomplete: BTreeSet::new(), tab }
    }

    /// Rows on the screen.
    pub fn shown_rows(&self) -> usize {
        self.set.rows() + self.added - self.gone.len()
    }

    /// The row behind a line of the screen. Everything here except the table itself counts rows that way.
    pub fn row_at(&self, line: usize) -> usize {
        let mut row = line;
        for gone in &self.gone {
            if *gone > row {
                break;
            }
            row += 1;
        }
        row
    }

    pub fn line_of(&self, row: usize) -> usize {
        row - self.gone.range(..row).count()
    }

    pub fn add_row(&mut self) -> usize {
        let row = self.set.rows() + self.added;
        self.added += 1;
        self.new.insert(row);
        row
    }

    fn drop_edits(&mut self, row: usize) {
        self.edits.retain(|(r, _), _| *r != row);
    }

    /// Marks a row for deletion or takes the mark back. A new row just disappears.
    pub fn toggle_deleted(&mut self, row: usize) {
        if self.new.remove(&row) {
            self.drop_edits(row);
            self.gone.insert(row);
        } else if !self.deleted.remove(&row) {
            self.drop_edits(row);
            self.deleted.insert(row);
        }
    }

    pub fn discard(&mut self) {
        self.editor = None;
        self.edits.clear();
        self.deleted.clear();
        self.gone.append(&mut self.new);
    }

    pub fn has_changes(&self) -> bool {
        self.change_count() > 0 || self.editor.is_some()
    }

    pub fn change_count(&self) -> usize {
        let cells = self.edits.keys().filter(|(row, _)| !self.new.contains(row)).count();
        cells + self.new.len() + self.deleted.len()
    }

    /// The value in the database, as far as known. `None` is NULL.
    pub fn stored(&self, row: usize, col: usize) -> Option<&str> {
        self.saved.get(&(row, col)).map_or_else(|| self.set.cell(row, col), |value| value.as_deref())
    }

    /// The value shown.
    pub fn value(&self, row: usize, col: usize) -> Option<&str> {
        self.edits.get(&(row, col)).map_or_else(|| self.stored(row, col), |value| value.as_deref())
    }

    /// Typing the old value again takes the change back.
    pub fn set_value(&mut self, row: usize, col: usize, value: Option<String>) {
        // In a new row, NULL is something else than no value, which means the default.
        if self.stored(row, col) == value.as_deref() && !self.new.contains(&row) {
            self.edits.remove(&(row, col));
        } else {
            self.edits.insert((row, col), value);
        }
    }

    /// Tab-separated text that pastes into Excel as cells.
    fn tsv(&self, lines: std::ops::Range<usize>, headers: bool) -> String {
        let set = &self.set;
        let columns = set.columns.len();
        let mut out = String::new();
        if headers {
            push_line(&mut out, set.columns.iter().map(|c| c.name.as_str()));
        }
        for row in lines.map(|line| self.row_at(line)) {
            push_line(&mut out, (0..columns).map(|c| self.value(row, c).unwrap_or("NULL")));
        }
        out
    }
}

fn push_line<'a>(out: &mut String, cells: impl Iterator<Item = &'a str>) {
    for (ix, cell) in cells.enumerate() {
        if ix > 0 {
            out.push('\t');
        }
        if cell.contains(['\t', '\n', '\r', '"']) {
            out.push('"');
            out.push_str(&cell.replace('"', "\"\""));
            out.push('"');
        } else {
            out.push_str(cell);
        }
    }
    out.push_str("\r\n");
}

/// First line of the value, shortened for display.
pub fn preview(value: &str) -> String {
    let line = value.lines().next().unwrap_or_default();
    match line.char_indices().nth(MAX_CELL_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None if line.len() < value.len() => format!("{line} ↵"),
        None => line.to_string(),
    }
}

fn copy(cx: &mut App, text: String) {
    cx.write_to_clipboard(ClipboardItem::new_string(text));
}

pub fn copy_selected_cell(table: &TableState<ResultGrid>, cx: &mut App) {
    if let Some((row, col)) = table.selected_cell().filter(|(_, col)| *col > 0) {
        let row = table.delegate().row_at(row);
        let text = table.delegate().value(row, col - 1).unwrap_or("NULL").to_string();
        copy(cx, text);
    }
}

impl TableDelegate for ResultGrid {
    fn columns_count(&self, _: &App) -> usize {
        self.set.columns.len() + 1
    }

    fn rows_count(&self, _: &App) -> usize {
        self.shown_rows()
    }

    fn column(&self, col: usize, _: &App) -> Column {
        if col == 0 {
            return Column::new("#", "").width(px(56.)).text_right().fixed_left().resizable(false).selectable(false);
        }
        let set = &self.set;
        let meta = &set.columns[col - 1];
        // Sized from the header and a sample of rows, like the SSMS grid.
        let widest = (0..set.rows().min(50))
            .filter_map(|row| set.cell(row, col - 1))
            .map(|v| v.chars().take(60).count())
            .chain([meta.name.chars().count() + 1, 4])
            .max()
            .unwrap_or(4);
        let name = if meta.name.is_empty() { "(No column name)".to_string() } else { meta.name.clone() };
        let column = Column::new(col.to_string(), name).width(px((widest as f32 * 7.6 + 20.).clamp(56., 420.)));
        if meta.numeric { column.text_right() } else { column }
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let line = row;
        let row = self.row_at(line);
        let (new, deleted) = (self.new.contains(&row), self.deleted.contains(&row));
        let cell = div().w_full().truncate();
        if col == 0 {
            let theme = cx.theme();
            let (color, label) = match (new, deleted) {
                (true, _) => (theme.success, "+".to_string()),
                (_, true) => (theme.danger, "−".to_string()),
                _ => (theme.muted_foreground, (line + 1).to_string()),
            };
            return cell.text_color(color).child(label).into_any_element();
        }
        let col = col - 1;
        if let Some(editor) = self.editor.as_ref().filter(|e| (e.row, e.col) == (row, col)) {
            let tab = self.tab.clone();
            return cell
                .id("cell-editor")
                // Clicks belong to the text, not to the grid.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .on_action(move |_: &Escape, window, cx| {
                    let _ = tab.update(cx, |tab, cx| tab.cancel_edit(window, cx));
                })
                .child(Input::new(&editor.input).xsmall().appearance(false))
                .into_any_element();
        }
        let edited = self.edits.contains_key(&(row, col));
        let cell = cell
            .when(self.set.columns[col].numeric, |c| c.text_right())
            .when(edited, |c| c.bg(cx.theme().warning.opacity(0.25)))
            .when(deleted, |c| c.line_through().text_color(cx.theme().danger));
        match self.value(row, col) {
            Some(value) => cell.child(preview(value)),
            None if self.incomplete.contains(&row) => cell.text_color(cx.theme().muted_foreground).child("?"),
            None if new && !edited => cell.italic().text_color(cx.theme().muted_foreground).child("default"),
            None => cell.italic().text_color(cx.theme().muted_foreground).child("NULL"),
        }
        .into_any_element()
    }

    fn cell_text(&self, row: usize, col: usize, _: &App) -> String {
        match col {
            0 => (row + 1).to_string(),
            _ => self.value(self.row_at(row), col - 1).unwrap_or("NULL").to_string(),
        }
    }

    fn context_menu(
        &mut self,
        row: usize,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let table = cx.weak_entity();
        let item = |label: &'static str, text: fn(&TableState<Self>, usize) -> String| {
            let table = table.clone();
            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                if let Some(table) = table.upgrade() {
                    let text = text(table.read(cx), row);
                    copy(cx, text);
                }
            })
        };
        let tab = self.tab.clone();
        let edit = |label: &'static str, action: fn(&mut QueryTab, usize, usize, &mut Window, &mut Context<QueryTab>)| {
            let (tab, table) = (tab.clone(), table.clone());
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                let cell = table.upgrade().and_then(|t| t.read(cx).right_clicked_cell());
                if let Some((line, col)) = cell.filter(|(_, col)| *col > 0) {
                    let Some(row) = table.upgrade().map(|t| t.read(cx).delegate().row_at(line)) else { return };
                    let _ = tab.update(cx, |tab, cx| action(tab, row, col - 1, window, cx));
                }
            })
        };
        menu.item(edit("Edit Cell", QueryTab::edit_cell))
        .item(edit("Set to NULL", QueryTab::set_null))
        .item(edit("Undo Change", QueryTab::undo_edit))
        .separator()
        .item(edit("Add Row", |tab, _, _, window, cx| tab.add_row(window, cx)))
        .item(edit(if self.deleted.contains(&self.row_at(row)) { "Keep Row" } else { "Delete Row" }, |tab, row, _, window, cx| {
            tab.delete_row(row, window, cx)
        }))
        .separator()
        .item(item("Copy Cell", |t, row| {
            let col = t.right_clicked_cell().map_or(0, |(_, col)| col);
            t.delegate().value(t.delegate().row_at(row), col.saturating_sub(1)).unwrap_or("NULL").to_string()
        }))
        .item(item("Copy Row", |t, row| t.delegate().tsv(row..row + 1, false)))
        .item(item("Copy Row with Headers", |t, row| t.delegate().tsv(row..row + 1, true)))
        .separator()
        .item(item("Copy All with Headers", |t, _| {
            let rows = t.delegate().shown_rows();
            t.delegate().tsv(0..rows, true)
        }))
    }
}

#[cfg(test)]
mod tests {
    // Not a glob: `super` re-exports gpui's own `test` attribute.
    use super::{MAX_CELL_CHARS, preview, push_line};

    #[test]
    fn preview_shortens_long_and_multiline_values() {
        assert_eq!(preview("abc"), "abc");
        assert_eq!(preview("a\nb"), "a ↵");
        assert_eq!(preview(&"ş".repeat(300)).chars().count(), MAX_CELL_CHARS + 1);
    }

    #[test]
    fn tsv_quotes_special_cells() {
        let mut out = String::new();
        push_line(&mut out, ["a", "b\tc", "d\"e"].into_iter());
        assert_eq!(out, "a\t\"b\tc\"\t\"d\"\"e\"\r\n");
    }
}
