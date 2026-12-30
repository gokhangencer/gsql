//! Result grid. Only visible cells are turned into UI elements.

use std::{
    cell::Cell as Shared,
    collections::{BTreeMap, BTreeSet, HashMap},
    rc::Rc,
    time::Duration,
};

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, Sizable as _, Size,
    input::{Escape, Input, InputState},
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    table::{Column, TableDelegate, TableState},
};

use super::{
    QueryTab,
    selection::{Selection, Sum},
};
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
    pub selection: Selection,
    /// The page on the screen, counted from 0. Lines are counted from its first one.
    page: usize,
    /// The query was stopped after these rows; there are more.
    pub more: bool,
    /// Set while the mouse selects. Scrolls when it leaves the grid.
    drag: Option<Drag>,
    /// Where the grid was drawn.
    pub bounds: Rc<Shared<Bounds<Pixels>>>,
    tab: WeakEntity<QueryTab>,
}

struct Drag {
    /// Started on the row numbers.
    lines: bool,
    _scroll: Task<()>,
}

/// Rows on one page.
pub const PAGE: usize = 500;

/// How often the grid scrolls while the mouse selects outside of it.
const SCROLL_INTERVAL: Duration = Duration::from_millis(40);
/// Selections above this are counted, but not added up.
const MAX_SUMMED_CELLS: usize = 200_000;

/// Longest text drawn in a cell. Copying always uses the full value.
const MAX_CELL_CHARS: usize = 200;
const CELL_PADDING: Pixels = px(4.);

impl ResultGrid {
    pub fn new(set: ResultSet, tab: WeakEntity<QueryTab>) -> Self {
        Self { set, edits: BTreeMap::new(), saved: HashMap::new(), editor: None, added: 0, new: BTreeSet::new(), deleted: BTreeSet::new(), gone: BTreeSet::new(), incomplete: BTreeSet::new(), selection: Selection::default(), page: 0, more: false, drag: None, bounds: Rc::default(), tab }
    }

    /// Rows on all pages that are loaded.
    pub fn total_rows(&self) -> usize {
        self.set.rows() + self.added - self.gone.len()
    }

    /// Rows on the page.
    pub fn shown_rows(&self) -> usize {
        self.total_rows().saturating_sub(self.page * PAGE).min(PAGE)
    }

    pub fn page(&self) -> usize {
        self.page
    }

    /// Pages that are loaded.
    pub fn pages(&self) -> usize {
        self.total_rows().div_ceil(PAGE).max(1)
    }

    pub fn is_paged(&self) -> bool {
        self.more || self.pages() > 1
    }

    pub fn set_page(&mut self, page: usize) {
        self.page = page.min(self.pages() - 1);
        self.selection.clear();
    }

    /// Shows only full pages, because the rest of the last one has not been read.
    pub fn stop_early(&mut self) {
        self.more = true;
        let rows = self.set.rows();
        self.gone.extend(rows - rows % PAGE..rows);
    }

    /// Takes rows that were read again. Changes must have been saved before.
    pub fn replace(&mut self, set: ResultSet) {
        let old = std::mem::replace(self, Self::new(set, self.tab.clone()));
        self.bounds = old.bounds;
        self.page = old.page.min(self.pages() - 1);
    }

    /// The row behind a line of the page. Everything here except the table itself counts rows that way.
    pub fn row_at(&self, line: usize) -> usize {
        self.nth_row(self.page * PAGE + line)
    }

    /// The row at a place among the rows of all pages.
    pub fn nth_row(&self, place: usize) -> usize {
        let mut row = place;
        for gone in &self.gone {
            if *gone > row {
                break;
            }
            row += 1;
        }
        row
    }

    /// The opposite of `nth_row`.
    pub fn place_of(&self, row: usize) -> usize {
        row - self.gone.range(..row).count()
    }

    /// Turns to the page with this row and returns its line there.
    pub fn show_row(&mut self, row: usize) -> usize {
        let place = self.place_of(row);
        if place / PAGE != self.page {
            self.set_page(place / PAGE);
        }
        place % PAGE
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

impl ResultGrid {
    /// The last line and column.
    fn last(&self) -> Option<(usize, usize)> {
        Some((self.shown_rows().checked_sub(1)?, self.set.columns.len().checked_sub(1)?))
    }

    /// Rows with selected cells.
    pub fn selected_rows(&self) -> Vec<usize> {
        self.selection.lines(self.shown_rows()).into_iter().flatten().map(|line| self.row_at(line)).collect()
    }

    /// The selection for the clipboard. A single cell is copied as it is, more of them as a table. Cells in between
    /// that are not selected stay empty.
    fn selected_text(&self, headers: bool) -> Option<String> {
        if let Some((line, col)) = self.selection.single().filter(|_| !headers) {
            return (line < self.shown_rows()).then(|| self.value(self.row_at(line), col).unwrap_or("NULL").to_string());
        }
        let columns: Vec<usize> = self.selection.cols(self.set.columns.len()).into_iter().flatten().collect();
        let lines = self.selection.lines(self.shown_rows());
        if columns.is_empty() || lines.is_empty() {
            return None;
        }
        let mut out = String::new();
        if headers {
            push_line(&mut out, columns.iter().map(|col| self.set.columns[*col].name.as_str()));
        }
        for line in lines.into_iter().flatten() {
            let row = self.row_at(line);
            let cell = |col: &usize| match self.selection.contains((line, *col)) {
                true => self.value(row, *col).unwrap_or("NULL"),
                false => "",
            };
            push_line(&mut out, columns.iter().map(cell));
        }
        Some(out)
    }

    /// What the status bar says about more than one selected cell.
    pub fn selection_summary(&self) -> Option<String> {
        if self.selection.head().is_none() || self.selection.single().is_some() {
            return None;
        }
        let columns: Vec<usize> = self.selection.cols(self.set.columns.len()).into_iter().flatten().collect();
        let lines = self.selection.lines(self.shown_rows());
        let count = lines.iter().map(|l| l.len()).sum::<usize>();
        if count * columns.len() > MAX_SUMMED_CELLS {
            return Some(format!("{count} rows selected"));
        }
        let mut cells = 0;
        let mut sum = Some(Sum::default());
        let mut numbers = 0;
        for line in lines.into_iter().flatten() {
            let row = self.row_at(line);
            for col in columns.iter().filter(|col| self.selection.contains((line, **col))) {
                cells += 1;
                if let Some(value) = self.value(row, *col).filter(|_| self.set.columns[*col].numeric) {
                    numbers += 1;
                    sum = sum.and_then(|mut sum| sum.add(value).map(|()| sum));
                }
            }
        }
        let sum = sum.filter(|_| numbers > 1).map_or(String::new(), |sum| format!(" · Sum {sum}"));
        Some(format!("{cells} cells selected{sum}"))
    }
}

type Table = TableState<ResultGrid>;

impl ResultGrid {
    /// The menu of a cell. The one of the table itself never opens, because its cells keep the click.
    fn menu(&self, line: usize, col: usize, menu: PopupMenu, table: &WeakEntity<Table>) -> PopupMenu {
        let row = self.row_at(line);
        let item = |label: &'static str, text: fn(&Self, usize) -> String| {
            let table = table.clone();
            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                if let Some(table) = table.upgrade() {
                    let text = text(table.read(cx).delegate(), line);
                    copy(cx, text);
                }
            })
        };
        let edit = |label: &'static str, action: fn(&mut QueryTab, usize, usize, &mut Window, &mut Context<QueryTab>)| {
            let tab = self.tab.clone();
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                let _ = tab.update(cx, |tab, cx| action(tab, row, col, window, cx));
            })
        };
        menu.item(item("Copy", |grid, _| grid.selected_text(false).unwrap_or_default()))
        .item(item("Copy with Headers", |grid, _| grid.selected_text(true).unwrap_or_default()))
        .item(item("Copy Row", |grid, line| grid.tsv(line..line + 1, false)))
        .item(item(if self.is_paged() { "Copy Page with Headers" } else { "Copy All with Headers" }, |grid, _| grid.tsv(0..grid.shown_rows(), true)))
        .separator()
        .item(edit("Edit Cell", QueryTab::edit_cell))
        .item(edit("Set to NULL", QueryTab::set_null))
        .item(edit("Undo Change", QueryTab::undo_edit))
        .separator()
        .item(edit("Add Row", |tab, _, _, window, cx| tab.add_row(window, cx)))
        .item(edit(if self.deleted.contains(&row) { "Keep Row" } else { "Delete Row" }, |tab, _, _, window, cx| {
            tab.delete_selected_rows(window, cx)
        }))
    }
}

/// Makes the moving corner of the selection the current cell of the table, which also reports the change.
fn show_head(table: &mut Table, cx: &mut Context<Table>) {
    if let Some((line, col)) = table.delegate().selection.head() {
        table.set_selected_cell(line, col + 1, cx);
    }
}

/// A press on a cell, or with column 0 on a row number. Shift extends the selection and Ctrl adds to it.
fn press(table: &mut Table, line: usize, col: usize, modifiers: Modifiers, window: &mut Window, cx: &mut Context<Table>) {
    let grid = table.delegate_mut();
    let Some((_, last_col)) = grid.last() else { return };
    let lines = col == 0;
    match (modifiers.shift, lines) {
        (true, true) => grid.selection.extend_lines(line, last_col),
        (true, false) => grid.selection.extend((line, col - 1)),
        (false, true) => grid.selection.start((line, last_col), (line, 0), modifiers.control),
        (false, false) => grid.selection.start((line, col - 1), (line, col - 1), modifiers.control),
    }
    let scroll = cx.spawn_in(window, async move |table, cx| {
        loop {
            cx.background_executor().timer(SCROLL_INTERVAL).await;
            if table.update_in(cx, scroll_drag).is_err() {
                break;
            }
        }
    });
    grid.drag = Some(Drag { lines, _scroll: scroll });
    show_head(table, cx);
}

fn drag_to(table: &mut Table, (line, col): (usize, usize), cx: &mut Context<Table>) {
    let Some(lines) = table.delegate().drag.as_ref().map(|drag| drag.lines) else { return };
    let to = (line, if lines { 0 } else { col });
    if table.delegate().selection.head() != Some(to) {
        table.delegate_mut().selection.extend(to);
        show_head(table, cx);
    }
}

/// Scrolls no further than needed, unlike the function of the table.
fn reveal(table: &Table, line: usize) {
    table.vertical_scroll_handle.scroll_to_item(line, ScrollStrategy::Nearest);
}

/// Goes on selecting while the mouse is held outside of the grid.
fn scroll_drag(table: &mut Table, window: &mut Window, cx: &mut Context<Table>) {
    let (mouse, bounds) = (window.mouse_position(), table.delegate().bounds.get());
    let (Some((last_line, last_col)), Some((mut line, mut col))) =
        (table.delegate().last(), table.delegate().selection.head())
    else {
        return;
    };
    let shown = table.visible_range().rows().clone();
    let top = bounds.top() + Size::XSmall.table_row_height();
    // Faster with more distance.
    let step = |distance: Pixels| 1 + (f32::from(distance) / 20.) as usize;
    if mouse.y > bounds.bottom() {
        line = (shown.end + step(mouse.y - bounds.bottom())).saturating_sub(1).min(last_line);
        reveal(table, line);
    } else if mouse.y < top {
        line = shown.start.saturating_sub(step(top - mouse.y));
        reveal(table, line);
    }
    if table.delegate().drag.as_ref().is_some_and(|drag| !drag.lines) {
        if mouse.x > bounds.right() {
            col = (col + 1).min(last_col);
            table.scroll_to_col(col + 1, cx);
        } else if mouse.x < bounds.left() {
            col = col.saturating_sub(1);
            table.scroll_to_col(col + 1, cx);
        }
    }
    drag_to(table, (line, col), cx);
}

pub fn end_drag(table: &mut Table) {
    table.delegate_mut().drag = None;
}

/// Shift with an arrow key.
pub fn extend_selection(table: &mut Table, down: isize, right: isize, cx: &mut Context<Table>) {
    let (Some((last_line, last_col)), Some((line, col))) = (table.delegate().last(), table.delegate().selection.head())
    else {
        return;
    };
    let line = line.saturating_add_signed(down).min(last_line);
    let col = col.saturating_add_signed(right).min(last_col);
    table.delegate_mut().selection.extend((line, col));
    show_head(table, cx);
    reveal(table, line);
    table.scroll_to_col(col + 1, cx);
}

pub fn select_all(table: &mut Table, cx: &mut Context<Table>) {
    if let Some(last) = table.delegate().last() {
        table.delegate_mut().selection.start(last, (0, 0), false);
        show_head(table, cx);
    }
}

fn select_column(table: &mut Table, col: usize, modifiers: Modifiers, cx: &mut Context<Table>) {
    let Some((last_line, _)) = table.delegate().last() else { return };
    let selection = &mut table.delegate_mut().selection;
    if modifiers.shift {
        selection.extend_cols(col, last_line);
    } else {
        selection.start((last_line, col), (0, col), modifiers.control);
    }
    show_head(table, cx);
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

pub fn copy_selection(table: &Table, headers: bool, cx: &mut App) {
    if let Some(text) = table.delegate().selected_text(headers) {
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
            return Column::new("#", "").width(px(56.)).text_right().fixed_left().resizable(false).selectable(false).p_0();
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
        // Cells fill all of the space, so that there are no gaps in a selection.
        let column = column.p_0();
        if meta.numeric { column.text_right() } else { column }
    }

    fn render_th(&mut self, col: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        div()
            .id(("header", col))
            .debug_selector(move || format!("header-{col}"))
            .size_full()
            .px(CELL_PADDING)
            .pt(px(2.))
            .child(self.column(col, cx).name)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |table, event: &MouseDownEvent, _, cx| match col {
                    0 => select_all(table, cx),
                    _ => select_column(table, col - 1, event.modifiers, cx),
                }),
            )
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
        let selected = match col {
            0 => self.selection.contains((line, 0)) && self.selection.contains((line, self.set.columns.len().saturating_sub(1))),
            _ => self.selection.contains((line, col - 1)),
        };
        let space = div()
            .id("cell")
            .debug_selector(move || format!("cell-{line}-{col}"))
            .absolute()
            .inset_0()
            .px(CELL_PADDING)
            .flex()
            .items_center();
        let highlight = selected.then(|| div().absolute().inset_0().bg(cx.theme().selection.opacity(0.6)));
        let select = |space: Stateful<Div>, cx: &mut Context<TableState<Self>>| {
            space
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |table, event: &MouseDownEvent, window, cx| {
                        press(table, line, col, event.modifiers, window, cx)
                    }),
                )
                // The menu is about the selection, so it has to contain this cell.
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |table, _, window, cx| {
                        if !table.delegate().selection.contains((line, col.saturating_sub(1))) {
                            press(table, line, col, Modifiers::default(), window, cx);
                            end_drag(table);
                        }
                    }),
                )
                .on_mouse_move(cx.listener(move |table, event: &MouseMoveEvent, _, cx| {
                    if event.pressed_button == Some(MouseButton::Left) {
                        drag_to(table, (line, col.saturating_sub(1)), cx);
                    } else {
                        end_drag(table);
                    }
                }))
        };
        let table = cx.weak_entity();
        let menu = move |menu: PopupMenu, _: &mut Window, cx: &mut Context<PopupMenu>| match table.upgrade() {
            Some(grid) => grid.read(cx).delegate().menu(line, col.saturating_sub(1), menu, &table),
            None => menu,
        };
        let cell = div().w_full().truncate();
        if col == 0 {
            let theme = cx.theme();
            let (color, label) = match (new, deleted) {
                (true, _) => (theme.success, "+".to_string()),
                (_, true) => (theme.danger, "−".to_string()),
                _ => (theme.muted_foreground, (self.page * PAGE + line + 1).to_string()),
            };
            return select(space, cx).children(highlight).child(cell.text_color(color).child(label)).context_menu(menu).into_any_element();
        }
        let col = col - 1;
        if let Some(editor) = self.editor.as_ref().filter(|e| (e.row, e.col) == (row, col)) {
            let tab = self.tab.clone();
            return space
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
            .when(deleted, |c| c.line_through().text_color(cx.theme().danger));
        let space = select(space, cx).when(edited, |s| s.bg(cx.theme().warning.opacity(0.25)));
        let cell = match self.value(row, col) {
            Some(value) => cell.child(preview(value)),
            None if self.incomplete.contains(&row) => cell.text_color(cx.theme().muted_foreground).child("?"),
            None if new && !edited => cell.italic().text_color(cx.theme().muted_foreground).child("default"),
            None => cell.italic().text_color(cx.theme().muted_foreground).child("NULL"),
        };
        space.children(highlight).child(cell).context_menu(menu).into_any_element()
    }

    fn cell_text(&self, row: usize, col: usize, _: &App) -> String {
        match col {
            0 => (self.page * PAGE + row + 1).to_string(),
            _ => self.value(self.row_at(row), col - 1).unwrap_or("NULL").to_string(),
        }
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
