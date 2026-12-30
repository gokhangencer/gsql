//! One query window: an editor, its own database session and the results of the last run.

use std::{cell::RefCell, collections::{HashMap, VecDeque}, ops::Range, path::PathBuf, rc::Rc, time::Duration};

use futures::{StreamExt, channel::mpsc::Receiver};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, h_flex,
    input::{
        Editor, EditorState, InputEditsEvent, InputEvent, InputState, Position, Textarea, TextareaState,
        RopeExt as _, highlight_contains,
    },
    resizable::{ResizableState, resizable_panel, v_resizable},
    tab::{Tab, TabBar},
    table::{DataTable, TableEvent, TableState},
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
    WindowExt as _,
    v_flex,
};

use gpui_kit_assets::IconName as LucideIcon;

use super::{
    bookmarks::Bookmarks,
    completion::{CompletionSource, SqlCompletion},
    keymap::*,
    results::{CellEditor, PAGE, ResultGrid, copy_selection, end_drag, extend_selection, select_all},
    text_ops,
};
use crate::{
    db::{self, ConnectOptions, Engine, Event, MessageKind, Opened, Outcome, ResultSet, Session, isolation::Isolation},
    edit::{self, Target},
    export,
    store::HistoryEntry,
};

/// Result memory kept per run. Further rows are counted but dropped, and the user is told.
const MEMORY_LIMIT: usize = 256 << 20;
/// More result sets or messages than this are not useful on screen but would cost memory.
const MAX_RESULT_SETS: usize = 100;
const MAX_MESSAGES: usize = 5_000;
/// Bytes above which a value gets a window of its own for editing.
const LONG_VALUE: usize = 300;
/// About added rows that could not be read back.
const INCOMPLETE: &str = "Run the query again to change this row.";
/// Statements shown before saving.
const MAX_SHOWN: usize = 200;
/// Deleting more rows at once is a task for a statement.
const MAX_DELETED: usize = 1_000;

#[derive(Clone, Copy, PartialEq)]
pub enum Link {
    Offline,
    Connecting,
    Online,
}

pub enum TabEvent {
    /// Text, title or connection changed; the saved copy is out of date.
    Changed,
    Connected,
    Executed(HistoryEntry),
    NeedsConnection,
    /// Something to tell the user that has no place in the messages of a run.
    Problem(String),
    Notice(String),
}

/// The query behind the results, as far as editing them needs it.
#[derive(Default)]
pub(super) struct Origin {
    sql: String,
    /// Names in the query mean something else in another database.
    database: String,
    /// Found out when the first cell is edited. The error says why nothing can be edited.
    pub(super) target: Option<Result<Rc<Target>, SharedString>>,
    search: Option<Task<()>>,
}

struct Run {
    sql: String,
    started_at: i64,
    rows: usize,
    bytes: usize,
    /// Result sets beyond the limit; rows for them are discarded.
    skipped_sets: usize,
    messages: usize,
    /// The query may be stopped after this many rows.
    limit: Option<usize>,
    /// It was stopped for that reason, not by the user.
    stopped: bool,
    reload: Option<Reload>,
}

/// Runs the query of the result again for more of its rows. The old ones stay until the new ones are complete.
struct Reload {
    set: ResultSet,
    then: AfterReload,
    error: Option<String>,
}

#[derive(Clone, Copy)]
enum AfterReload {
    ShowPage(usize),
    Export(export::Format),
}

pub struct QueryTab {
    pub title: SharedString,
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub editor: Entity<EditorState>,
    pub bookmarks: Bookmarks,
    pub options: Option<ConnectOptions>,
    pub connection_id: Option<i64>,
    pub link: Link,
    pub database: String,
    /// Metadata for suggestions; the window sets the catalog once connected.
    pub completion: Rc<RefCell<CompletionSource>>,
    pub spid: i32,
    pub version: String,
    pub transaction: bool,
    pub elapsed: Option<Duration>,
    pub rows: usize,
    /// How many cells are selected and what they add up to.
    pub selected: Option<String>,
    pub show_results: bool,
    session: Option<Session>,
    run: Option<Run>,
    /// The session is changing its database for the user, which is not a run of theirs.
    switching: bool,
    /// The level of the session, once it is known.
    isolation: Option<Isolation>,
    /// The level that the user chose in the bar, which a new session on the same server gets again.
    wanted_isolation: Option<Isolation>,
    /// Statements about the level that the session has not finished yet. They come before any run.
    asked: VecDeque<Asked>,
    pub(super) origin: Origin,
    /// Result rows being stored, and their statements.
    pub(super) saving: Option<(Vec<usize>, String)>,
    pub(super) exporting: Option<Task<()>>,
    /// Script waiting for the connection to open.
    pending: Option<(String, usize)>,
    pub results: Vec<Entity<TableState<ResultGrid>>>,
    pub messages: Vec<(MessageKind, SharedString)>,
    /// Index into `results`; one past the end is the Messages tab.
    pub active_result: usize,
    /// Remembers the splitter position while the results are hidden.
    split: Entity<ResizableState>,
    events: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// A statement about the isolation level, which is not a run of the user.
struct Asked {
    /// The level that it sets; `None` when it only reads.
    level: Option<Isolation>,
    answer: ResultSet,
    error: Option<String>,
}

impl EventEmitter<TabEvent> for QueryTab {}

impl QueryTab {
    pub fn new(title: impl Into<SharedString>, text: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let text = text.to_string();
        let editor = cx.new(|cx| EditorState::new(window, cx).language("sql").soft_wrap(false).default_value(text));
        let completion = Rc::<RefCell<CompletionSource>>::default();
        let bookmarks = Bookmarks::default();
        editor.update(cx, |editor, cx| {
            editor.create_line_decorations_collection(Rc::new(bookmarks.clone()), cx);
            editor.lsp_mut().completion_provider = Some(Rc::new(SqlCompletion::new(completion.clone())));
            // Names also match in the middle, which the default highlighter would mark wrongly.
            editor.lsp_mut().set_completion_highlighter(Rc::new(highlight_contains));
        });
        let subscriptions = vec![
            cx.subscribe(&editor, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.dirty = true;
                    cx.emit(TabEvent::Changed);
                    cx.notify();
                }
            }),
            cx.subscribe(&editor, |this: &mut Self, _, event: &InputEditsEvent, _| {
                event.edits().iter().for_each(|(edit, _)| this.bookmarks.apply(edit));
            }),
            // Keeps the cursor position in the status bar current.
            cx.observe(&editor, |_, _, cx| cx.notify()),
        ];
        Self {
            title: title.into(),
            path: None,
            dirty: false,
            editor,
            bookmarks,
            options: None,
            connection_id: None,
            link: Link::Offline,
            database: String::new(),
            completion,
            spid: 0,
            version: String::new(),
            transaction: false,
            elapsed: None,
            rows: 0,
            selected: None,
            show_results: false,
            session: None,
            run: None,
            switching: false,
            isolation: None,
            wanted_isolation: None,
            asked: VecDeque::new(),
            origin: Origin::default(),
            saving: None,
            exporting: None,
            pending: None,
            results: Vec::new(),
            messages: Vec::new(),
            active_result: 0,
            split: cx.new(|_| ResizableState::default()),
            events: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn text(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    pub fn is_running(&self) -> bool {
        self.run.is_some() || self.pending.is_some() || self.saving.is_some()
    }

    pub fn running_seconds(&self) -> Option<i64> {
        self.run.as_ref().map(|run| super::unix_now() - run.started_at)
    }

    pub fn engine(&self) -> Engine {
        self.options.as_ref().map(|o| o.engine).unwrap_or_default()
    }

    pub fn server(&self) -> &str {
        self.options.as_ref().map_or("", |o| o.server.as_str())
    }

    /// Whether the keyboard is in the text or in a result.
    pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.editor.focus_handle(cx).contains_focused(window, cx)
            || self.results.iter().any(|grid| grid.focus_handle(cx).contains_focused(window, cx))
    }

    pub fn focus_editor(&self, window: &mut Window, cx: &mut App) {
        self.editor.update(cx, |editor, cx| editor.focus(window, cx));
    }

    pub fn connect(&mut self, options: ConnectOptions, window: &mut Window, cx: &mut Context<Self>) {
        let (session, events) = Session::open(options.clone());
        self.attach(options, session, events, window, cx);
    }

    /// Takes over a session that is connected already.
    pub fn adopt(&mut self, options: ConnectOptions, opened: Opened, window: &mut Window, cx: &mut Context<Self>) {
        self.attach(options, opened.session, opened.events, window, cx);
        self.on_event(opened.connected, window, cx);
    }

    fn attach(
        &mut self,
        options: ConnectOptions,
        session: Session,
        mut events: Receiver<Event>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.disconnect(cx);
        let is_same = |old: &ConnectOptions| (old.engine, &old.server, &old.auth) == (options.engine, &options.server, &options.auth);
        if !self.options.as_ref().is_some_and(is_same) {
            self.wanted_isolation = None;
        }
        *self.completion.borrow_mut() = CompletionSource::default();
        self.database = options.database.clone();
        self.options = Some(options);
        self.session = Some(session);
        self.link = Link::Connecting;
        self.events = Some(cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = events.next().await {
                if this.update_in(cx, |this, window, cx| this.on_event(event, window, cx)).is_err() {
                    break;
                }
            }
        }));
        cx.emit(TabEvent::Changed);
        cx.notify();
    }

    /// Moves to another database or schema, keeping the session where the engine can.
    pub fn switch_database(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(options) = &mut self.options else { return };
        options.database = name.to_string();
        let (options, sql) = (options.clone(), options.engine.use_database(name));
        match (self.link, sql, &mut self.session) {
            (Link::Online, Some(sql), Some(session)) if self.run.is_none() && self.saving.is_none() => {
                session.run(sql, 1);
                self.switching = true;
            }
            (Link::Offline, ..) => {
                self.completion.borrow_mut().database = name.to_string();
                self.database = name.to_string();
            }
            _ => self.connect(options, window, cx),
        }
        cx.emit(TabEvent::Changed);
        cx.notify();
    }

    /// The level in use, or the one that a new session will have.
    pub fn isolation(&self) -> Isolation {
        self.isolation.or(self.wanted_isolation).unwrap_or(Isolation::default_of(self.engine()))
    }

    #[cfg(test)]
    pub fn knows_isolation(&self) -> bool {
        self.isolation.is_some() && self.asked.is_empty()
    }

    /// Changes the level for the rest of the session.
    pub fn set_isolation(&mut self, level: Isolation, cx: &mut Context<Self>) {
        self.wanted_isolation = Some(level);
        if self.link == Link::Online && !self.switching && !self.is_running() {
            self.ask(Some(level));
        }
        cx.notify();
    }

    /// Sets the level, or asks the server for it.
    fn ask(&mut self, level: Option<Isolation>) {
        let engine = self.engine();
        let sql = match level {
            Some(level) => Some(level.statement(engine)),
            None => Isolation::query(engine).map(String::from),
        };
        match (&mut self.session, sql) {
            (Some(session), Some(sql)) => {
                session.run(sql, 1);
                self.asked.push_back(Asked { level, answer: ResultSet::default(), error: None });
            }
            _ => self.isolation = Some(Isolation::default_of(engine)),
        }
    }

    /// Handles what belongs to a statement about the level and gives back the rest.
    fn on_answer(&mut self, event: Event, cx: &mut Context<Self>) -> Option<Event> {
        let asked = self.asked.front_mut()?;
        match event {
            Event::ResultStarted(columns) => asked.answer = ResultSet::new(columns),
            Event::Rows(chunk) => drop(asked.answer.append(chunk, MEMORY_LIMIT)),
            Event::Message { kind: MessageKind::Error, text } => drop(asked.error.get_or_insert(text)),
            Event::Message { .. } | Event::RowsAffected(_) => {}
            Event::Finished { outcome, .. } => {
                let asked = self.asked.pop_front()?;
                match asked.level {
                    Some(level) if outcome == Outcome::Success => self.isolation = Some(level),
                    Some(_) => {
                        self.wanted_isolation = None;
                        if let Some(error) = asked.error {
                            self.problem(error, cx);
                        }
                        self.ask(None);
                    }
                    // Without an answer the level that was known stays.
                    None => self.isolation = Isolation::read(self.engine(), &asked.answer).or(self.isolation),
                }
            }
            other => return Some(other),
        }
        None
    }

    /// Closes the session. A running query is recorded first so its text is never lost.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.finish_run("cancelled", Duration::ZERO, cx);
        self.pending = None;
        self.events = None;
        self.session = None;
        self.switching = false;
        self.isolation = None;
        self.asked.clear();
        self.saving = None;
        self.link = Link::Offline;
        self.transaction = false;
        self.spid = 0;
    }

    /// Runs the selection, or the whole script when nothing is selected.
    pub fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_running() {
            return;
        }
        if self.has_edits(cx) {
            let this = cx.weak_entity();
            let message = "Changed cells have not been saved. Running the query again discards them.";
            return super::confirm("Discard changes?", message.into(), "Discard and run", window, cx, move |window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.discard_edits(cx);
                    this.run(window, cx);
                });
            });
        }
        let (sql, first_line) = {
            let editor = self.editor.read(cx);
            let selection = editor.selected_range();
            if selection.is_empty() {
                (editor.value().to_string(), 1)
            } else {
                let first_line = editor.text().slice(..selection.start).to_string().matches('\n').count() + 1;
                (editor.selected_value().to_string(), first_line)
            }
        };
        if sql.trim().is_empty() {
            return;
        }
        match self.link {
            Link::Online => self.start(sql, first_line, cx),
            Link::Connecting => self.pending = Some((sql, first_line)),
            Link::Offline => match self.options.clone() {
                Some(options) => {
                    self.connect(options, window, cx);
                    self.pending = Some((sql, first_line));
                }
                None => cx.emit(TabEvent::NeedsConnection),
            },
        }
        cx.notify();
    }

    fn start(&mut self, sql: String, first_line: usize, cx: &mut Context<Self>) {
        // Frees the memory of the previous run before new rows arrive.
        self.results.clear();
        self.origin = Origin::default();
        self.messages.clear();
        self.active_result = 0;
        self.rows = 0;
        self.selected = None;
        self.elapsed = None;
        self.show_results = true;
        if let Some(session) = &mut self.session {
            session.run(sql.clone(), first_line);
        }
        let limit = edit::is_single_query(self.engine(), &sql).then_some(PAGE);
        self.run = Some(Run {
            sql,
            started_at: super::unix_now(),
            rows: 0,
            bytes: 0,
            skipped_sets: 0,
            messages: 0,
            limit,
            stopped: false,
            reload: None,
        });
        cx.notify();
    }

    /// Ends the query on the server once there are enough rows, so that it neither reads on nor keeps locks. Stopping
    /// a query could undo an open transaction, so in one all rows are read.
    fn stop_when_full(&mut self, loaded: usize) {
        let (Some(run), Some(session)) = (&mut self.run, &self.session) else { return };
        if run.limit.is_some_and(|limit| loaded > limit) && !run.stopped && !self.transaction {
            run.stopped = true;
            session.cancel();
        }
    }

    /// Whether the visible result has rows that were not read.
    pub fn has_more(&self, cx: &App) -> bool {
        self.results.first().is_some_and(|grid| grid.read(cx).delegate().more)
    }

    /// Turns to a page of the visible result, reading it first if necessary.
    pub fn show_page(&mut self, page: usize, cx: &mut Context<Self>) {
        self.finish_edit(cx);
        let Some(grid) = self.results.get(self.active_result).cloned() else { return };
        let data = grid.read(cx).delegate();
        if page >= data.pages() && data.more {
            return self.reload(AfterReload::ShowPage(page), cx);
        }
        if page == data.page() || page >= data.pages() {
            return;
        }
        grid.update(cx, |grid, cx| {
            grid.clear_selection(cx);
            grid.delegate_mut().set_page(page);
            grid.scroll_to_row(0, cx);
            cx.notify();
        });
        self.describe_selection(cx);
    }

    fn step_page(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(page) = self.results.get(self.active_result).map(|grid| grid.read(cx).delegate().page()) else { return };
        match forward {
            true => self.show_page(page + 1, cx),
            false if page > 0 => self.show_page(page - 1, cx),
            false => {}
        }
    }

    fn reload(&mut self, then: AfterReload, cx: &mut Context<Self>) {
        if self.is_running() || self.switching {
            return;
        }
        if self.has_edits(cx) {
            return self.problem("Save or discard the changes first: more rows have to be read.", cx);
        }
        let Some(loaded) = self.results.first().map(|grid| grid.read(cx).delegate().set.rows()) else { return };
        let session = self.session.as_mut().filter(|_| self.link == Link::Online && self.database == self.origin.database);
        let Some(session) = session else {
            return self.problem("The connection has changed. Run the query again to read more rows.", cx);
        };
        session.run(self.origin.sql.clone(), 1);
        self.run = Some(Run {
            sql: String::new(),
            started_at: super::unix_now(),
            rows: 0,
            bytes: 0,
            skipped_sets: 0,
            messages: 0,
            // Every time much more than before, so that turning many pages does not run the query for each of them.
            limit: match then {
                AfterReload::ShowPage(page) => Some(((page + 1) * PAGE).max(loaded * 4)),
                AfterReload::Export(_) => None,
            },
            stopped: false,
            reload: Some(Reload { set: ResultSet::default(), then, error: None }),
        });
        cx.notify();
    }

    /// Handles what belongs to a reload and gives back the rest.
    fn on_reload_event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) -> Option<Event> {
        let run = self.run.as_mut()?;
        let reload = run.reload.as_mut()?;
        match event {
            Event::ResultStarted(columns) => reload.set = ResultSet::new(columns),
            Event::Rows(chunk) => {
                run.bytes += reload.set.append(chunk, MEMORY_LIMIT.saturating_sub(run.bytes));
                let loaded = reload.set.rows();
                self.stop_when_full(loaded);
            }
            Event::Message { kind: MessageKind::Error, text } => {
                reload.error.get_or_insert(text);
            }
            Event::Message { .. } | Event::RowsAffected(_) => {}
            Event::Finished { outcome, .. } => self.on_reloaded(outcome, window, cx),
            other => return Some(other),
        }
        None
    }

    fn on_reloaded(&mut self, outcome: Outcome, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Run { stopped, reload: Some(reload), .. }) = self.run.take() else { return };
        let Some(grid) = self.results.first().cloned() else { return };
        let more = stopped && outcome == Outcome::Cancelled;
        match outcome {
            Outcome::Failed => return self.problem(reload.error.unwrap_or("Reading more rows failed.".into()), cx),
            Outcome::Cancelled if !more => return,
            _ => {}
        }
        if reload.set.columns != grid.read(cx).delegate().set.columns {
            return self.problem("The result has other columns now. Run the query again.", cx);
        }
        let dropped = reload.set.dropped;
        self.rows = grid.update(cx, |grid, cx| {
            grid.clear_selection(cx);
            let grid = grid.delegate_mut();
            grid.replace(reload.set);
            if more {
                grid.stop_early();
            }
            cx.notify();
            grid.total_rows()
        });
        self.describe_selection(cx);
        match reload.then {
            AfterReload::Export(format) => self.export(format, window, cx),
            AfterReload::ShowPage(page) => {
                if dropped > 0 {
                    self.problem(format!("{dropped} more rows did not fit in memory."), cx);
                }
                let last = grid.read(cx).delegate().pages() - 1;
                self.show_page(page.min(last), cx);
            }
        }
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.pending.take().is_some() {
            self.disconnect(cx);
        } else if let Some(session) = self.session.as_ref().filter(|_| self.run.is_some() || self.saving.is_some()) {
            session.cancel();
        }
        cx.notify();
    }

    fn message(&mut self, kind: MessageKind, text: impl Into<SharedString>) {
        self.messages.push((kind, text.into()));
    }

    fn on_event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let event = if self.asked.is_empty() {
            event
        } else {
            let Some(event) = self.on_answer(event, cx) else { return cx.notify() };
            // Not for a run, whose events come later.
            event
        };
        let event = if self.run.as_ref().is_some_and(|run| run.reload.is_some()) {
            let Some(event) = self.on_reload_event(event, window, cx) else { return cx.notify() };
            event
        } else {
            event
        };
        match event {
            Event::Connected { database, spid, version } => {
                self.link = Link::Online;
                (self.database, self.spid, self.version) = (database, spid, version);
                self.completion.borrow_mut().database = self.database.clone();
                self.ask(self.wanted_isolation);
                cx.emit(TabEvent::Connected);
                if let Some((sql, first_line)) = self.pending.take() {
                    self.start(sql, first_line, cx);
                }
            }
            Event::ConnectFailed(text) => {
                self.disconnect(cx);
                self.results.clear();
                self.messages.clear();
                self.active_result = 0;
                self.show_results = true;
                self.message(MessageKind::Error, text);
            }
            Event::ResultStarted(columns) => {
                if self.results.len() >= MAX_RESULT_SETS {
                    if let Some(run) = &mut self.run {
                        run.skipped_sets += 1;
                    }
                } else {
                    let grid = ResultGrid::new(ResultSet::new(columns), cx.weak_entity());
                    let grid = cx.new(|cx| {
                        TableState::new(grid, window, cx)
                            .cell_selectable(true)
                            // The grid draws its own row numbers.
                            .row_header(false)
                            .sortable(false)
                            // The headers do that themselves, together with the cells.
                            .col_selectable(false)
                            .col_movable(false)
                    });
                    // The subscription ends with the grid.
                    cx.subscribe_in(&grid, window, |this, grid, event: &TableEvent, window, cx| match event {
                        TableEvent::DoubleClickedCell(row, col @ 1..) => {
                            let row = this.row_at(*row, cx);
                            this.edit_cell(row, *col - 1, window, cx);
                        }
                        TableEvent::SelectCell(line, col @ 1..) => {
                            grid.update(cx, |grid, _| grid.delegate_mut().selection.follow((*line, *col - 1)));
                            this.describe_selection(cx);
                        }
                        // A second click on a cell. Here, rows are selected by their number instead.
                        TableEvent::SelectRow(line) => grid.update(cx, |grid, cx| {
                            let head = grid.delegate().selection.head();
                            let col = head.filter(|head| head.0 == *line).map_or(0, |head| head.1);
                            grid.set_selected_cell(*line, col + 1, cx);
                        }),
                        TableEvent::ClearSelection => {
                            grid.update(cx, |grid, _| grid.delegate_mut().selection.clear());
                            this.describe_selection(cx);
                        }
                        _ => {}
                    })
                    .detach();
                    self.results.push(grid);
                }
            }
            Event::Rows(chunk) => {
                let Some(run) = &mut self.run else { return };
                run.rows += chunk.rows();
                self.rows = run.rows;
                if run.skipped_sets == 0
                    && let Some(grid) = self.results.last()
                {
                    let loaded = grid.update(cx, |grid, cx| {
                        let first = {
                            let set = &mut grid.delegate_mut().set;
                            let first = set.rows() == 0;
                            run.bytes += set.append(chunk, MEMORY_LIMIT.saturating_sub(run.bytes));
                            first
                        };
                        // Column widths depend on the first rows; later chunks only add rows.
                        if first {
                            grid.refresh(cx);
                        }
                        cx.notify();
                        grid.delegate().set.rows()
                    });
                    self.stop_when_full(loaded);
                }
            }
            Event::Message { kind: MessageKind::Info, .. } if self.switching => {}
            Event::Message { kind, text } => {
                self.show_results |= self.switching;
                if let Some(run) = &mut self.run {
                    run.messages += 1;
                }
                // Errors always get through so a flood of PRINT output cannot hide them.
                if self.messages.len() < MAX_MESSAGES || kind == MessageKind::Error {
                    self.message(kind, text);
                }
            }
            Event::RowsAffected(_) if self.switching => {}
            Event::RowsAffected(rows) => {
                let text = db::rows_affected(rows);
                return self.on_event(Event::Message { kind: MessageKind::Info, text }, window, cx);
            }
            Event::Database(name) => {
                self.completion.borrow_mut().database = name.clone();
                self.database = name;
                cx.emit(TabEvent::Changed);
            }
            Event::Transaction(open) => self.transaction = open,
            Event::Finished { .. } if self.switching => {
                self.switching = false;
                if let Some(level) = self.wanted_isolation.filter(|level| self.isolation != Some(*level)) {
                    self.ask(Some(level));
                }
            }
            Event::Finished { outcome, elapsed } => {
                let script = self.run.as_ref().map(|run| run.sql.clone()).filter(|sql| Isolation::is_mentioned(sql));
                self.on_finished(outcome, elapsed, cx);
                if let Some(script) = script {
                    // From now on it is the script that decides.
                    self.wanted_isolation = None;
                    match Isolation::query(self.engine()) {
                        Some(_) => self.ask(None),
                        None => self.isolation = Isolation::in_script(self.engine(), &script).or(self.isolation),
                    }
                }
            }
            Event::Saved(result) => self.on_saved(result, cx),
            Event::Disconnected(reason) => {
                self.disconnect(cx);
                self.message(
                    MessageKind::Error,
                    format!("Connection closed: {reason}\nTemp tables and open transactions are gone. The next run reconnects."),
                );
                self.active_result = self.results.len();
            }
        }
        cx.notify();
    }

    fn on_finished(&mut self, outcome: Outcome, elapsed: Duration, cx: &mut Context<Self>) {
        self.elapsed = Some(elapsed);
        let stopped = self.run.as_ref().is_some_and(|run| run.stopped) && outcome == Outcome::Cancelled;
        let outcome = if stopped { Outcome::Success } else { outcome };
        if let (true, Some(grid), Some(run)) = (stopped, self.results.first(), &mut self.run) {
            self.rows = grid.update(cx, |grid, cx| {
                grid.delegate_mut().stop_early();
                cx.notify();
                grid.delegate().total_rows()
            });
            run.rows = self.rows;
            self.message(MessageKind::Info, "The first rows were read. The page buttons read more, and an export has all.");
        }
        let (skipped, messages) = self.run.as_ref().map_or((0, 0), |r| (r.skipped_sets, r.messages));
        for ix in 0..self.results.len() {
            let (kept, dropped) = {
                let set = &self.results[ix].read(cx).delegate().set;
                (set.rows(), set.dropped)
            };
            if dropped > 0 {
                let text = format!(
                    "Result {}: showing the first {kept} of {} rows ({} MB memory limit).",
                    ix + 1,
                    kept + dropped,
                    MEMORY_LIMIT >> 20
                );
                self.message(MessageKind::Error, text);
            }
        }
        if skipped > 0 {
            self.message(MessageKind::Error, format!("{skipped} more result sets are not shown."));
        }
        if messages > MAX_MESSAGES {
            self.message(MessageKind::Info, format!("Only the first {MAX_MESSAGES} messages are shown."));
        }
        let name = match outcome {
            Outcome::Success => "ok",
            Outcome::Failed => "failed",
            Outcome::Cancelled => {
                self.message(MessageKind::Info, "Query was cancelled by the user.");
                "cancelled"
            }
        };
        if self.messages.is_empty() {
            self.message(MessageKind::Info, "Commands completed successfully.");
        }
        if outcome == Outcome::Failed {
            self.active_result = self.results.len();
        }
        if let Some(run) = self.run.as_ref().filter(|_| self.results.len() == 1) {
            self.origin = Origin { sql: run.sql.clone(), database: self.database.clone(), ..Default::default() };
        }
        self.finish_run(name, elapsed, cx);
    }

    pub fn has_edits(&self, cx: &App) -> bool {
        self.results.iter().any(|grid| {
            grid.read(cx).delegate().has_changes()
        })
    }

    pub(super) fn discard_edits(&mut self, cx: &mut Context<Self>) {
        for grid in &self.results {
            grid.update(cx, |grid, cx| {
                grid.delegate_mut().discard();
                cx.notify();
            });
        }
        cx.notify();
    }

    fn problem(&self, text: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(TabEvent::Problem(text.into()));
    }

    /// The row behind a line of the visible result.
    fn row_at(&self, line: usize, cx: &App) -> usize {
        self.results.get(self.active_result).map_or(line, |grid| grid.read(cx).delegate().row_at(line))
    }

    /// Calls `then` with the table to change, once it is known, unless the cell cannot be edited.
    fn with_cell(
        &mut self,
        row: usize,
        col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &Entity<TableState<ResultGrid>>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        self.with_target(window, cx, move |this, target, grid, window, cx| {
            let data = grid.read(cx).delegate();
            let reason = if data.deleted.contains(&row) {
                Some("This row is marked for deletion.".to_string())
            } else if data.incomplete.contains(&row) {
                Some(INCOMPLETE.to_string())
            } else {
                let unidentified = target.unidentified().filter(|_| !data.new.contains(&row));
                unidentified.map(str::to_string).or_else(|| target.refusal(col, data.stored(row, col)))
            };
            match reason {
                Some(reason) => this.problem(reason, cx),
                None => then(this, grid, window, cx),
            }
        });
    }

    /// Calls `then` with the table to change, once it is known.
    fn with_target(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Rc<Target>, &Entity<TableState<ResultGrid>>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.is_running() {
            return;
        }
        let [grid] = self.results.as_slice() else {
            return self.problem("Run a single SELECT on its own to edit its result.", cx);
        };
        let grid = grid.clone();
        match &self.origin.target {
            Some(Ok(target)) => then(self, target.clone(), &grid, window, cx),
            Some(Err(reason)) => self.problem(reason.to_string(), cx),
            None => {
                let search = self.find_target(&grid, cx);
                // Replaces a search that is still running, together with what it was for.
                self.origin.search = Some(cx.spawn_in(window, async move |this, cx| {
                    let target = search.await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.origin.target = Some(target.map(Rc::new).map_err(SharedString::from));
                        this.with_target(window, cx, then);
                    });
                }));
            }
        }
    }

    fn find_target(&self, grid: &Entity<TableState<ResultGrid>>, cx: &mut Context<Self>) -> Task<Result<Target, String>> {
        let engine = self.engine();
        let columns = grid.read(cx).delegate().set.columns.clone();
        let source = edit::source(engine, &self.origin.sql);
        let found = source.and_then(|source| Ok((source.database(engine, &self.origin.database)?, source)));
        let (database, source) = match found {
            Ok(found) => found,
            Err(reason) => return Task::ready(Err(reason.into())),
        };
        let Some(catalog) = self.completion.borrow().catalog.clone() else {
            return Task::ready(Err("Not connected.".into()));
        };
        cx.spawn(async move |_, cx| {
            let objects = catalog.update(cx, |c, cx| c.objects(&database, cx)).await?;
            let object = source.resolve(engine, &objects)?;
            let table = catalog.update(cx, |c, cx| c.columns(&database, object, cx)).await?;
            Target::new(engine, &source, &table, &columns)
        })
    }

    /// Adds a row below the others and starts typing in it.
    pub fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.with_target(window, cx, |this, target, grid, window, cx| {
            this.finish_edit(cx);
            let columns = grid.read(cx).delegate().set.columns.len();
            let Some(col) = (0..columns).find(|col| target.refusal(*col, None).is_none()) else {
                return this.problem("The result has no column that can be filled in.", cx);
            };
            let row = grid.update(cx, |grid, cx| {
                let row = grid.delegate_mut().add_row();
                cx.notify();
                row
            });
            this.go_to(row, col, window, cx);
        });
    }

    /// Edits a cell and moves the selection there.
    fn go_to(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(grid) = self.results.first() {
            grid.update(cx, |grid, cx| {
                let line = grid.delegate_mut().show_row(row);
                grid.set_selected_cell(line, col + 1, cx);
                grid.scroll_to_row(line, cx);
                grid.scroll_to_col(col + 1, cx);
            });
        }
        self.edit_cell(row, col, window, cx);
    }

    /// Tab in an editor: goes on with the next column that can be edited, if there is one.
    fn step_cell(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(grid), Some(Ok(target))) = (self.results.first().cloned(), self.origin.target.clone()) else { return };
        let Some((row, col)) = grid.read(cx).delegate().editor.as_ref().map(|e| (e.row, e.col)) else { return };
        self.finish_edit(cx);
        let data = grid.read(cx).delegate();
        let free = |col: &usize| target.refusal(*col, data.stored(row, *col)).is_none();
        let next =
            if forward { (col + 1..data.set.columns.len()).find(free) } else { (0..col).rev().find(free) };
        match next {
            Some(col) => self.go_to(row, col, window, cx),
            None => self.focus_results(window, cx),
        }
    }

    fn describe_selection(&mut self, cx: &mut Context<Self>) {
        self.selected =
            self.results.get(self.active_result).and_then(|grid| grid.read(cx).delegate().selection_summary());
        cx.notify();
    }

    /// Marks all rows with selected cells, or takes the marks back when each of them has one.
    pub fn delete_selected_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(grid) = self.results.get(self.active_result) else { return };
        let data = grid.read(cx).delegate();
        let mut rows = data.selected_rows();
        if rows.len() > MAX_DELETED {
            return self.problem(format!("At most {MAX_DELETED} rows can be deleted at once."), cx);
        }
        if !rows.iter().all(|row| data.deleted.contains(row)) {
            rows.retain(|row| !data.deleted.contains(row));
        }
        for row in rows {
            self.delete_row(row, window, cx);
        }
    }

    /// Marks a row for deletion, or takes the mark back. Nothing happens in the database before saving.
    pub fn delete_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.with_target(window, cx, move |this, target, grid, _, cx| {
            this.finish_edit(cx);
            let data = grid.read(cx).delegate();
            if !data.new.contains(&row) {
                let reason = if data.incomplete.contains(&row) { Some(INCOMPLETE) } else { target.unidentified() };
                if let Some(reason) = reason {
                    return this.problem(reason, cx);
                }
            }
            grid.update(cx, |grid, cx| {
                grid.delegate_mut().toggle_deleted(row);
                cx.notify();
            });
            cx.notify();
        });
    }

    /// Opens the editor in a cell, or a larger one for text with several lines.
    pub fn edit_cell(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.with_cell(row, col, window, cx, move |this, grid, window, cx| {
            if grid.read(cx).delegate().editor.as_ref().is_some_and(|e| (e.row, e.col) == (row, col)) {
                return;
            }
            this.finish_edit(cx);
            let value = grid.read(cx).delegate().value(row, col).unwrap_or_default().to_string();
            if value.contains(['\n', '\r']) || value.len() > LONG_VALUE {
                return this.edit_long_value(row, col, value, window, cx);
            }
            let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
            let subscription = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.finish_edit(cx);
                    this.focus_results(window, cx);
                }
                InputEvent::Blur => this.finish_edit(cx),
                _ => {}
            });
            grid.update(cx, |grid, cx| {
                grid.delegate_mut().editor =
                    Some(CellEditor { row, col, input: input.clone(), _subscription: subscription });
                cx.notify();
            });
            input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
            cx.notify();
        });
    }

    fn edit_long_value(&mut self, row: usize, col: usize, value: String, window: &mut Window, cx: &mut Context<Self>) {
        // The text field works with plain line feeds.
        let crlf = value.contains("\r\n");
        let input = cx.new(|cx| TextareaState::new(window, cx).rows(16).default_value(value.replace("\r\n", "\n")));
        let this = cx.weak_entity();
        let form = input.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let (this, input) = (this.clone(), form.clone());
            let apply = move |window: &mut Window, cx: &mut App| {
                let text = input.read(cx).value().to_string();
                let text = if crlf { text.replace('\n', "\r\n") } else { text };
                let _ = this.update(cx, |this, cx| {
                    this.set_value(row, col, text, cx);
                    this.focus_results(window, cx);
                });
                window.close_dialog(cx);
            };
            dialog.title("Edit value").w(px(720.)).child(Textarea::new(&form)).footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("apply").primary().label("OK").on_click(move |_, window, cx| apply(window, cx))),
            )
        });
        window.defer(cx, move |window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
    }

    /// Text from an editor. An untouched NULL is an empty text there.
    pub(super) fn set_value(&mut self, row: usize, col: usize, text: String, cx: &mut Context<Self>) {
        let Some(grid) = self.results.first() else { return };
        grid.update(cx, |grid, cx| {
            let grid = grid.delegate_mut();
            if !(text.is_empty() && grid.value(row, col).is_none()) {
                grid.set_value(row, col, Some(text));
            }
            cx.notify();
        });
        cx.notify();
    }

    /// Keeps what was typed.
    fn finish_edit(&mut self, cx: &mut Context<Self>) {
        let Some(grid) = self.results.first().cloned() else { return };
        let Some(editor) = grid.update(cx, |grid, _| grid.delegate_mut().editor.take()) else { return };
        let text = editor.input.read(cx).value().to_string();
        self.set_value(editor.row, editor.col, text, cx);
    }

    pub fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(grid) = self.results.first() {
            grid.update(cx, |grid, cx| {
                grid.delegate_mut().editor = None;
                cx.notify();
            });
        }
        self.focus_results(window, cx);
        cx.notify();
    }

    pub(super) fn focus_results(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(grid) = self.results.get(self.active_result) {
            grid.focus_handle(cx).focus(window, cx);
        }
    }

    pub fn set_null(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.with_cell(row, col, window, cx, move |this, grid, _, cx| {
            let nullable = matches!(&this.origin.target, Some(Ok(target)) if target.nullable(col));
            if !nullable {
                return this.problem("This column does not allow NULL.", cx);
            }
            grid.update(cx, |grid, cx| {
                grid.delegate_mut().editor = None;
                grid.delegate_mut().set_value(row, col, None);
                cx.notify();
            });
            cx.notify();
        });
    }

    pub fn undo_edit(&mut self, row: usize, col: usize, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(grid) = self.results.first().filter(|_| self.saving.is_none()) {
            grid.update(cx, |grid, cx| {
                let grid = grid.delegate_mut();
                if grid.edits.remove(&(row, col)).is_none() {
                    grid.deleted.remove(&row);
                }
                cx.notify();
            });
            cx.notify();
        }
    }

    /// The changed rows and the statements that store them.
    fn changes(&self, cx: &App) -> Result<(Vec<usize>, Vec<db::Change>), String> {
        if self.link != Link::Online {
            return Err("The connection is closed. Run the query again to change its result.".into());
        }
        if self.transaction {
            return Err("There is an open transaction. Commit or roll it back before saving changes.".into());
        }
        if self.database != self.origin.database {
            return Err(format!("The query ran in {}. Switch back to it to save the changes.", self.origin.database));
        }
        let (Some(grid), Some(Ok(target))) = (self.results.first(), &self.origin.target) else {
            return Err("There is nothing to save.".into());
        };
        let grid = grid.read(cx).delegate();
        // Deleting first makes room for new rows with the same key.
        let mut rows: Vec<usize> = grid.deleted.iter().copied().collect();
        let mut changed: Vec<usize> = grid.edits.keys().map(|(row, _)| *row).collect();
        changed.dedup();
        rows.extend(changed.iter().filter(|row| !grid.new.contains(row) && !grid.deleted.contains(row)));
        rows.extend(&grid.new);
        let change = |row: &usize| {
            let edits: Vec<edit::Edit> =
                grid.edits.range((*row, 0)..(*row + 1, 0)).map(|((_, col), value)| (*col, value.as_deref())).collect();
            let current = |col| grid.stored(*row, col);
            let change = match (grid.deleted.contains(row), grid.new.contains(row)) {
                (true, _) => target.delete(current),
                (_, true) => target.insert(&edits),
                _ => target.change(current, &edits),
            };
            change.map_err(|e| format!("Row {}, {e}", grid.place_of(*row) + 1))
        };
        let changes = rows.iter().map(change).collect::<Result<_, _>>()?;
        Ok((rows, changes))
    }

    /// Shows the statements and runs them when the user agrees.
    pub fn save_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_edit(cx);
        if self.is_running() || !self.has_edits(cx) {
            return;
        }
        let changes = match self.changes(cx) {
            Ok((_, changes)) => changes,
            Err(reason) => return self.problem(reason, cx),
        };
        let mut text = changes.iter().take(MAX_SHOWN).map(|c| format!("{};", c.statement)).collect::<Vec<_>>().join("\n\n");
        if changes.len() > MAX_SHOWN {
            text += &format!("\n\n… and {} more", changes.len() - MAX_SHOWN);
        }
        let (this, text) = (cx.weak_entity(), SharedString::from(text));
        let rows = if changes.len() == 1 { "1 row".into() } else { format!("{} rows", changes.len()) };
        let save_focus = cx.focus_handle();
        let on_open = save_focus.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let save = {
                let this = this.clone();
                Rc::new(move |window: &mut Window, cx: &mut App| {
                    window.close_dialog(cx);
                    let _ = this.update(cx, |this, cx| this.store_changes(cx));
                })
            };
            let on_enter = save.clone();
            dialog
                .title(format!("Save changes to {rows}?"))
                .w(px(720.))
                .child(
                    div()
                        .id("statements")
                        .max_h(px(360.))
                        .overflow_y_scroll()
                        .p_2()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().sidebar)
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_size(cx.theme().mono_font_size)
                        .child(text.clone()),
                )
                .on_ok(move |_, window, cx| {
                    on_enter(window, cx);
                    false
                })
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(
                            Button::new("save")
                                .primary()
                                .label("Save")
                                .track_focus(&save_focus)
                                .on_click(move |_, window, cx| save(window, cx)),
                        ),
                )
        });
        // Otherwise the first button has it, which is Cancel.
        window.defer(cx, move |window, cx| on_open.focus(window, cx));
    }

    pub fn store_changes(&mut self, cx: &mut Context<Self>) {
        if self.is_running() {
            return;
        }
        match (self.changes(cx), &mut self.session) {
            (Ok((rows, changes)), Some(session)) => {
                let sql = changes.iter().map(|c| format!("{};", c.statement)).collect::<Vec<_>>().join("\n");
                session.save(changes);
                self.saving = Some((rows, sql));
            }
            (Err(reason), _) => self.problem(reason, cx),
            _ => {}
        }
        cx.notify();
    }

    fn on_saved(&mut self, result: Result<Vec<Option<ResultSet>>, String>, cx: &mut Context<Self>) {
        let Some((rows, sql)) = self.saving.take() else { return };
        let count = rows.len();
        match result {
            Ok(stored) => {
                if let (Some(grid), Some(Ok(target))) = (self.results.first(), &self.origin.target) {
                    grid.update(cx, |grid, cx| {
                        let grid = grid.delegate_mut();
                        for (row, now) in rows.into_iter().zip(stored) {
                            if grid.deleted.remove(&row) {
                                grid.gone.insert(row);
                                continue;
                            }
                            // The row may be out of sight now, for example for row level security.
                            let now = now.filter(|now| now.rows() == 1);
                            if grid.new.remove(&row) && now.is_none() {
                                grid.incomplete.insert(row);
                            }
                            for (ix, col) in target.reloaded().enumerate() {
                                let edit = grid.edits.remove(&(row, col));
                                let value = match &now {
                                    Some(now) => Some(now.cell(0, ix).map(str::to_string)),
                                    None => edit,
                                };
                                if let Some(value) = value.filter(|v| v.as_deref() != grid.stored(row, col)) {
                                    grid.saved.insert((row, col), value);
                                }
                            }
                        }
                        cx.notify();
                    });
                }
                cx.emit(TabEvent::Notice(if count == 1 { "1 row saved.".into() } else { format!("{count} rows saved.") }));
                cx.emit(TabEvent::Executed(HistoryEntry {
                    id: 0,
                    executed_at: super::unix_now(),
                    server: self.server().to_string(),
                    database: self.database.clone(),
                    sql,
                    duration_ms: 0,
                    rows: count as i64,
                    outcome: "ok".into(),
                }));
            }
            Err(reason) => {
                self.message(MessageKind::Error, reason.clone());
                self.problem(reason, cx);
            }
        }
    }

    /// Writes the visible result to a file that the user picks.
    pub(super) fn export(&mut self, format: export::Format, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_edit(cx);
        let Some(grid) = self.results.get(self.active_result) else { return };
        let grid = grid.read(cx).delegate();
        if grid.more {
            return self.reload(AfterReload::Export(format), cx);
        }
        let mut changed: HashMap<_, _> = grid.saved.clone();
        changed.extend(grid.edits.iter().map(|(cell, value)| (*cell, value.clone())));
        // Rows are shared with the grid, so this is cheap.
        let rows = (0..grid.total_rows()).map(|place| grid.nth_row(place)).filter(|row| !grid.deleted.contains(row)).collect();
        let table = export::Table { set: grid.set.clone(), changed, rows };
        let folder = std::env::home_dir().unwrap_or_default();
        let name = format!("{}.{}", self.title.trim_end_matches(".sql"), format.extension());
        let path = cx.prompt_for_new_path(&folder, Some(&name));
        self.exporting = Some(cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = path.await else { return };
            let (rows, dropped, target) = (table.rows.len(), table.set.dropped, path.clone());
            let result = cx.background_spawn(async move { export::write(&target, format, &table) }).await;
            let _ = this.update(cx, |this, cx| {
                this.exporting = None;
                match result {
                    Ok(()) if dropped > 0 => this.problem(
                        format!("Only the {rows} rows shown were exported; {dropped} more did not fit in memory."),
                        cx,
                    ),
                    Ok(()) => cx.emit(TabEvent::Notice(format!("{rows} rows exported to {}", path.display()))),
                    Err(e) => this.problem(format!("The export failed: {e}"), cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn finish_run(&mut self, outcome: &str, elapsed: Duration, cx: &mut Context<Self>) {
        if let Some(run) = self.run.take().filter(|run| run.reload.is_none()) {
            cx.emit(TabEvent::Executed(HistoryEntry {
                id: 0,
                executed_at: run.started_at,
                server: self.server().to_string(),
                database: self.database.clone(),
                sql: run.sql,
                duration_ms: elapsed.as_millis() as i64,
                rows: run.rows as i64,
                outcome: outcome.to_string(),
            }));
        }
    }

    /// Replaces the document. Not an edit: there is nothing to undo or save.
    pub fn load_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| editor.set_value(text.to_string(), window, cx));
        self.set_bookmarks(Vec::new(), cx);
        self.dirty = false;
        self.origin = Origin::default();
        self.results.clear();
        self.messages.clear();
        self.active_result = 0;
        self.rows = 0;
        self.selected = None;
        self.elapsed = None;
        self.show_results = false;
        cx.emit(TabEvent::Changed);
        cx.notify();
    }

    pub fn set_bookmarks(&self, rows: Vec<usize>, cx: &App) {
        self.bookmarks.set(rows, self.editor.read(cx).text().lines_len());
    }

    fn toggle_bookmark(&mut self, cx: &mut Context<Self>) {
        self.bookmarks.toggle(self.editor.read(cx).cursor_position().line as usize);
        self.editor.update(cx, |_, cx| cx.notify());
        cx.emit(TabEvent::Changed);
    }

    fn go_to_bookmark(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            if let Some(row) = self.bookmarks.next(editor.cursor_position().line as usize, forward) {
                editor.set_cursor_position(Position::new(row as u32, 0), window, cx);
            }
        });
    }

    /// Replaces `range` as one undo step and selects the new text.
    fn edit(&mut self, range: Range<usize>, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let selected = range.start..range.start + text.len();
            editor.set_selected_range(range, cx);
            editor.replace(text, window, cx);
            editor.set_selected_range(selected, cx);
        });
    }

    fn edit_lines(&mut self, f: fn(&str, &str) -> String, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.text(cx);
        let range = text_ops::line_range(&text, self.editor.read(cx).selected_range());
        let mark = if self.engine() == Engine::MySql { "-- " } else { "--" };
        let new = f(&text[range.clone()], mark);
        self.edit(range, new, window, cx);
    }

    fn edit_selection(&mut self, f: fn(&str) -> String, window: &mut Window, cx: &mut Context<Self>) {
        let range = self.editor.read(cx).selected_range();
        if !range.is_empty() {
            let new = f(&self.editor.read(cx).selected_value());
            self.edit(range, new, window, cx);
        }
    }

    fn render_results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let labels = self.results.iter().enumerate().map(|(ix, grid)| {
            let grid = grid.read(cx).delegate();
            format!("Result {} ({}{})", ix + 1, grid.total_rows(), if grid.more { "+" } else { "" })
        });
        let labels: Vec<String> = labels.chain(["Messages".to_string()]).collect();
        let active = self.active_result.min(self.results.len());
        let body = match self.results.get(active) {
            Some(grid) => {
                let table = grid.clone();
                let bounds = grid.read(cx).delegate().bounds.clone();
                fn on<A>(
                    table: &Entity<TableState<ResultGrid>>,
                    action: impl Fn(&mut TableState<ResultGrid>, &A, &mut Context<TableState<ResultGrid>>) + 'static,
                ) -> impl Fn(&A, &mut Window, &mut App) + 'static {
                    let table = table.clone();
                    move |event, _, cx| table.update(cx, |table, cx| action(table, event, cx))
                }
                div()
                    .key_context("Results")
                    .on_action(cx.listener(|this, _: &EditCell, window, cx| {
                        let cell = this.results.get(this.active_result).and_then(|grid| grid.read(cx).selected_cell());
                        if let Some((line, col @ 1..)) = cell {
                            let row = this.row_at(line, cx);
                            this.edit_cell(row, col - 1, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &NextPage, _, cx| this.step_page(true, cx)))
                    .on_action(cx.listener(|this, _: &PrevPage, _, cx| this.step_page(false, cx)))
                    .on_action(cx.listener(|this, _: &AddRow, window, cx| this.add_row(window, cx)))
                    .on_action(cx.listener(|this, _: &DeleteRow, window, cx| {
                        this.delete_selected_rows(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &NextCell, window, cx| this.step_cell(true, window, cx)))
                    .on_action(cx.listener(|this, _: &PrevCell, window, cx| this.step_cell(false, window, cx)))
                    .on_action(cx.listener(|this, _: &SaveChanges, window, cx| {
                        if this.has_edits(cx) {
                            this.save_changes(window, cx);
                        } else {
                            window.dispatch_action(Box::new(SaveFile), cx);
                        }
                    }))
                    .on_action(on(&table, |t, _: &CopyCell, cx| copy_selection(t, false, cx)))
                    .on_action(on(&table, |t, _: &CopyWithHeaders, cx| copy_selection(t, true, cx)))
                    .on_action(on(&table, |t, _: &SelectAllCells, cx| select_all(t, cx)))
                    .on_action(on(&table, |t, _: &ExtendUp, cx| extend_selection(t, -1, 0, cx)))
                    .on_action(on(&table, |t, _: &ExtendDown, cx| extend_selection(t, 1, 0, cx)))
                    .on_action(on(&table, |t, _: &ExtendLeft, cx| extend_selection(t, 0, -1, cx)))
                    .on_action(on(&table, |t, _: &ExtendRight, cx| extend_selection(t, 0, 1, cx)))
                    .on_mouse_up(MouseButton::Left, on(&table, |t, _: &MouseUpEvent, _| end_drag(t)))
                    .on_mouse_up_out(MouseButton::Left, on(&table, |t, _: &MouseUpEvent, _| end_drag(t)))
                    .child(canvas(move |area, _, _| bounds.set(area), |_, _, _, _| {}).absolute().size_full())
                    .relative()
                    .size_full()
                    .text_size(cx.theme().mono_font_size)
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(DataTable::new(grid).xsmall().stripe(true).bordered(false))
                    .into_any_element()
            }
            None => self.render_messages(cx).into_any_element(),
        };
        v_flex()
            .size_full()
            .child(h_flex().items_stretch().child(
                TabBar::new("result-tabs")
                    .flex_1()
                    .underline()
                    .small()
                    .selected_index(active)
                    .children(labels.into_iter().map(|l| Tab::new().label(l)))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        this.active_result = *ix;
                        this.describe_selection(cx);
                    })),
            )
            .child(self.render_result_actions(cx)))
            .child(div().flex_1().min_h_0().child(body))
            .children(self.render_pages(cx))
    }

    fn render_result_actions(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let edits: usize = self.results.iter().map(|grid| grid.read(cx).delegate().change_count()).sum();
        let saving = self.saving.is_some();
        let this = cx.weak_entity();
        // Goes on with the line of the tabs.
        h_flex()
            .gap_1()
            .pr_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .when(edits > 0, |row| {
                let label = if edits == 1 { "1 change".to_string() } else { format!("{edits} changes") };
                row.child(div().text_sm().text_color(cx.theme().warning).child(label))
                    .child(
                        Button::new("save-changes")
                            .xsmall()
                            .primary()
                            .label("Save…")
                            .loading(saving)
                            .tooltip("Show the statements and save (Ctrl+S)")
                            .on_click(cx.listener(|this, _, window, cx| this.save_changes(window, cx))),
                    )
                    .when(!saving, |row| {
                        row.child(
                            Button::new("discard-changes")
                                .xsmall()
                                .ghost()
                                .label("Discard")
                                .on_click(cx.listener(|this, _, _, cx| this.discard_edits(cx))),
                        )
                    })
            })
            .when(self.results.len() == 1 && self.active_result == 0 && self.run.is_none(), |row| {
                row.child(
                    Button::new("add-row")
                        .xsmall()
                        .ghost()
                        .icon(IconName::Plus)
                        .label("Row")
                        .tooltip("Add a row (Insert)")
                        .disabled(saving)
                        .on_click(cx.listener(|this, _, window, cx| this.add_row(window, cx))),
                )
            })
            .when(self.active_result < self.results.len() && self.run.is_none(), |row| {
                row.child(
                    Button::new("export")
                        .xsmall()
                        .ghost()
                        .label("Export")
                        .loading(self.exporting.is_some())
                        .dropdown_menu(move |menu, _, _| {
                            let item = |label: &'static str, format| {
                                let this = this.clone();
                                PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                    let _ = this.update(cx, |this, cx| this.export(format, window, cx));
                                })
                            };
                            menu.item(item("Excel (.xlsx)…", export::Format::Excel))
                                .item(item("CSV…", export::Format::Csv))
                        }),
                )
            })
    }

    /// The bar below the grid: which rows are on the page, and the buttons to turn it.
    fn render_pages(&self, cx: &mut Context<Self>) -> Option<Div> {
        let data = self.results.get(self.active_result)?.read(cx).delegate();
        let (page, pages, more, total) = (data.page(), data.pages(), data.more, data.total_rows());
        let first = page * PAGE;
        let label = match total {
            0 => "No rows".to_string(),
            1 => "1 row".to_string(),
            _ if data.is_paged() => {
                format!("Rows {}–{} of {total}{}", first + 1, first + data.shown_rows(), if more { "+" } else { "" })
            }
            _ => format!("{total} rows"),
        };
        let reading = self.run.as_ref().is_some_and(|run| run.reload.is_some());
        let button = |id: &'static str, icon: LucideIcon, tooltip: &'static str| {
            Button::new(id).debug_selector(move || id.to_string()).xsmall().ghost().icon(icon).tooltip(tooltip)
        };
        let bar = h_flex()
            .flex_shrink_0()
            .h(px(28.))
            .px_2()
            .gap_1()
            .border_t_1()
            .border_color(cx.theme().border)
            .text_sm()
            .text_color(cx.theme().muted_foreground);
        if !data.is_paged() {
            return Some(bar.child(label));
        }
        let last = if more { "The last page is known once all rows are read" } else { "Last page" };
        Some(
            bar.child(
                button("first-page", LucideIcon::ChevronsLeft, "First page")
                    .disabled(page == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.show_page(0, cx))),
            )
            .child(
                button("previous-page", LucideIcon::ChevronLeft, "Previous page (Alt+PageUp)")
                    .disabled(page == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.step_page(false, cx))),
            )
            .child(
                button("next-page", LucideIcon::ChevronRight, "Next page (Alt+PageDown)")
                    .disabled(page + 1 >= pages && !more)
                    .loading(reading)
                    .on_click(cx.listener(|this, _, _, cx| this.step_page(true, cx))),
            )
            .child(
                button("last-page", LucideIcon::ChevronsRight, last)
                    .disabled(more || page + 1 >= pages)
                    .on_click(cx.listener(move |this, _, _, cx| this.show_page(pages - 1, cx))),
            )
            .child(div().pl_2().child(label)),
        )
    }

    fn render_messages(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mono = cx.theme().mono_font_family.clone();
        div().id("messages").size_full().overflow_y_scroll().p_3().font_family(mono).text_sm().children(
            self.messages.iter().enumerate().map(|(ix, (kind, text))| {
                let color = if *kind == MessageKind::Error { cx.theme().danger } else { cx.theme().foreground };
                let copy = text.clone();
                div()
                    .id(("message", ix))
                    .text_color(color)
                    .child(text.clone())
                    // Double-click copies, handy for pasting an error into a search.
                    .on_click(move |event, _, cx| {
                        if event.click_count() == 2 {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.to_string()));
                        }
                    })
            }),
        )
    }
}

impl Render for QueryTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editor = Editor::new(&self.editor).bordered(false).appearance(false).h(relative(1.));
        h_flex()
            .size_full()
            .on_action(cx.listener(|this, _: &CommentLines, w, cx| this.edit_lines(text_ops::comment, w, cx)))
            .on_action(cx.listener(|this, _: &ToggleBookmark, _, cx| this.toggle_bookmark(cx)))
            .on_action(cx.listener(|this, _: &NextBookmark, w, cx| this.go_to_bookmark(true, w, cx)))
            .on_action(cx.listener(|this, _: &PrevBookmark, w, cx| this.go_to_bookmark(false, w, cx)))
            .on_action(cx.listener(|this, _: &ShowSuggestions, w, cx| {
                this.editor.update(cx, |editor, cx| editor.show_completions(w, cx))
            }))
            .on_action(cx.listener(|this, _: &UncommentLines, w, cx| this.edit_lines(text_ops::uncomment, w, cx)))
            .on_action(cx.listener(|this, _: &UpperCase, w, cx| this.edit_selection(|s| s.to_uppercase(), w, cx)))
            .on_action(cx.listener(|this, _: &LowerCase, w, cx| this.edit_selection(|s| s.to_lowercase(), w, cx)))
            .child(if self.show_results {
                // Both panels are always present here, so the results open at their initial height.
                v_resizable("query-split")
                    .with_state(&self.split)
                    .child(resizable_panel().child(div().size_full().child(editor)))
                    .child(
                        resizable_panel()
                            .size(px(320.))
                            .size_range(px(80.)..px(4000.))
                            .child(self.render_results(cx)),
                    )
                    .into_any_element()
            } else {
                div().size_full().child(editor).into_any_element()
            })
    }
}
