//! The main window.

mod bookmarks;
mod catalog;
mod completion;
mod connect;
mod designer;
mod engine_icon;
mod explorer;
mod file_tree;
mod git_panel;
pub mod keymap;
mod palette;
mod query_tab;
mod results;
mod script_dialog;
mod selection;
mod target;
#[cfg(test)]
mod tests;
mod text_ops;
mod tree;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, IconName, Sizable as _, ThemeMode, TitleBar, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    h_flex, h_resizable,
    input::{Input, InputEvent, InputState},
    notification::Notification,
    resizable_panel,
    scroll::ScrollableElement as _,
    status_bar::StatusBar,
    menu::{DropdownMenu as _, PopupMenuItem},
    tab::{Tab, TabBar},
    tooltip::Tooltip,
    v_flex,
};

use gpui_kit_assets::IconName as LucideIcon;

use crate::{
    complete,
    db::{Auth, Engine},
    files,
    git::Staged,
    secrets,
    store::{HistoryEntry, SavedConnection, SavedTab, Store},
};
use completion::CompletionSource;
use connect::{ConnectForm, ConnectRequest, saved_options};
use engine_icon::engine_icon;
use explorer::{Explorer, ExplorerEvent};
use file_tree::{FileTree, FileTreeEvent};
use git_panel::{DiffEvent, DiffView, GitEvent, GitPanel};
use keymap::*;
pub use query_tab::{Link, QueryTab, TabEvent};

const AUTOSAVE_DELAY: Duration = Duration::from_millis(600);
const HISTORY_LIMIT: usize = 300;
const PAUSE_HISTORY: &str = "pause_history";
const THEME: &str = "theme";
const PREVIEW_TITLE: &str = "History";
const FOLDER: &str = "folder";
/// Files above this are refused; the editor would use several times their size.
const FILE_LIMIT: u64 = 50 << 20;

pub fn data_dir() -> PathBuf {
    match std::env::var_os("GSQL_DATA_DIR") {
        Some(dir) => dir.into(),
        None => PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("GSql"),
    }
}

fn refresh_metadata(tab: &Entity<QueryTab>, cx: &mut App) {
    let catalog = tab.read(cx).completion.borrow().catalog.clone();
    if let Some(catalog) = catalog {
        catalog.update(cx, |c, cx| c.refresh(cx));
    }
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[derive(Clone, Copy, PartialEq)]
enum Sidebar {
    Explorer,
    Files,
    Git,
    History,
}

pub struct Workspace {
    store: Arc<Store>,
    pub tabs: Vec<Entity<QueryTab>>,
    pub active: usize,
    tab_scroll: ScrollHandle,
    closed: Vec<SavedTab>,
    /// Reused by single clicks in the history until it is edited or double-clicked.
    preview: Option<Entity<QueryTab>>,
    connections: Vec<SavedConnection>,
    pub history: Vec<HistoryEntry>,
    history_search: Entity<InputState>,
    history_paused: bool,
    /// Position of the history list.
    scroll: UniformListScrollHandle,
    explorer: Entity<Explorer>,
    target: target::TargetBar,
    file_tree: Entity<FileTree>,
    git: Entity<GitPanel>,
    /// Shown in place of the active tab.
    pub diff: Option<Entity<DiffView>>,
    diff_subscription: Option<Subscription>,
    sidebar: Sidebar,
    show_sidebar: bool,
    next_number: usize,
    autosave: Option<Task<()>>,
    /// Redraws once a second while a query runs, for the timer in the status bar.
    _ticker: Task<()>,
    subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(store: Arc<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mode = match store.setting(THEME).ok().flatten().as_deref() {
            Some("light") => ThemeMode::Light,
            _ => ThemeMode::Dark,
        };
        palette::apply(mode, window, cx);

        let history_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search history"));
        let connections = store.connections().unwrap_or_default();
        let explorer = cx.new(|cx| Explorer::new(connections.clone(), window, cx));
        let folder = store.setting(FOLDER).ok().flatten().filter(|f| !f.is_empty()).map(PathBuf::from);
        let file_tree = cx.new(|cx| FileTree::new(folder.clone(), window, cx));
        let git = cx.new(|cx| GitPanel::new(folder, window, cx));
        let mut subscriptions = vec![cx.subscribe(&history_search, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.reload_history(cx);
            }
        })];
        subscriptions.push(cx.subscribe_in(&explorer, window, Self::on_explorer_event));
        subscriptions.push(cx.subscribe_in(&file_tree, window, |this, _, event, window, cx| match event {
            FileTreeEvent::Leave => this.focus_editor(window, cx),
            FileTreeEvent::Open(path) => this.open_path(path.clone(), window, cx),
            FileTreeEvent::RootChanged(root) => {
                let root = root.as_deref().unwrap_or(Path::new(""));
                let _ = this.store.set_setting(FOLDER, &root.to_string_lossy());
                let folder = this.file_tree.read(cx).root.clone();
                this.diff = None;
                this.git.update(cx, |git, cx| git.set_folder(folder, cx));
            }
        }));
        subscriptions.push(cx.subscribe_in(&git, window, Self::on_git_event));
        // Its catalogs tell when database names have arrived.
        subscriptions.push(cx.observe(&explorer, |_, _, cx| cx.notify()));
        let (target, target_subscriptions) = target::TargetBar::new(window, cx);
        subscriptions.extend(target_subscriptions);
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let tick = this.update(cx, |this: &mut Self, cx| {
                    if this.tabs.iter().any(|t| t.read(cx).is_running()) {
                        cx.notify();
                    }
                });
                if tick.is_err() {
                    break;
                }
            }
        });
        let mut this = Self {
            connections,
            history_paused: store.setting(PAUSE_HISTORY).ok().flatten().as_deref() == Some("1"),
            store,
            tabs: Vec::new(),
            tab_scroll: ScrollHandle::new(),
            active: 0,
            closed: Vec::new(),
            preview: None,
            history: Vec::new(),
            history_search,
            scroll: UniformListScrollHandle::new(),
            explorer,
            target,
            file_tree,
            git,
            diff: None,
            diff_subscription: None,
            sidebar: Sidebar::Explorer,
            show_sidebar: true,
            next_number: 1,
            autosave: None,
            _ticker: ticker,
            subscriptions,
        };
        this.reload_history(cx);
        this.restore_tabs(window, cx);

        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.may_close_window(window, cx)).unwrap_or(true)
        });
        this
    }

    fn restore_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = self.store.load_tabs().unwrap_or_else(|e| {
            self.report(format!("Saved tabs could not be read: {e}"), window, cx);
            Vec::new()
        });
        let active = saved.iter().position(|t| t.active).unwrap_or(0);
        for tab in saved {
            self.restore_tab(tab, window, cx);
        }
        if self.tabs.is_empty() {
            self.new_query("", window, cx);
        }
        self.activate(active.min(self.tabs.len() - 1), window, cx);
    }

    fn restore_tab(&mut self, saved: SavedTab, window: &mut Window, cx: &mut Context<Self>) {
        let number = saved.title.strip_prefix("Query ").and_then(|n| n.parse::<usize>().ok());
        self.next_number = self.next_number.max(number.map_or(0, |n| n + 1));
        // A clean file tab shows the file as it is now, which may have changed since.
        let from_disk = saved.path.as_deref().filter(|_| !saved.dirty);
        let (text, dirty) = match from_disk.map(|p| files::read_script(Path::new(p))) {
            Some(Ok(text)) => (text, false),
            Some(Err(_)) => (saved.text, true),
            None => (saved.text, saved.dirty),
        };
        let connection = saved.connection.and_then(|id| self.connections.iter().find(|c| c.id == id));
        let options = connection.and_then(saved_options).map(|mut options| {
            if !saved.database.is_empty() {
                options.database = saved.database.clone();
            }
            options
        });
        let tab = self.add_tab(saved.title, &text, window, cx);
        // Suggestions work before the first run too. The catalog connects only when one is needed.
        if let Some(options) = options.as_ref().filter(|o| !o.database.is_empty()) {
            let catalog = Some(self.explorer.update(cx, |e, cx| e.catalog(options, cx)));
            *tab.read(cx).completion.borrow_mut() = CompletionSource { catalog, database: options.database.clone() };
        }
        if tab.read(cx).title == PREVIEW_TITLE && saved.path.is_none() && !dirty {
            self.preview = Some(tab.clone());
        }
        tab.update(cx, |tab, cx| {
            tab.path = saved.path.map(PathBuf::from);
            tab.dirty = dirty;
            tab.connection_id = saved.connection;
            tab.database = options.as_ref().map_or(String::new(), |o| o.database.clone());
            tab.options = options;
            tab.set_bookmarks(saved.bookmarks, cx);
        });
    }

    fn add_tab(
        &mut self,
        title: impl Into<SharedString>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<QueryTab> {
        let title = title.into();
        let tab = cx.new(|cx| QueryTab::new(title, text, window, cx));
        self.subscriptions.push(cx.subscribe_in(&tab, window, Self::on_tab_event));
        self.subscriptions.push(cx.observe(&tab, |this, _, cx| {
            this.show_connecting(cx);
            cx.notify();
        }));
        self.tabs.push(tab.clone());
        tab
    }

    /// Opens a tab that shares the active tab's connection settings, like SSMS.
    pub fn new_query(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) -> Entity<QueryTab> {
        let inherited = self.active_tab().map(|t| {
            let t = t.read(cx);
            let options = t.options.clone().map(|mut o| {
                if !t.database.is_empty() {
                    o.database = t.database.clone();
                }
                o
            });
            (options, t.connection_id)
        });
        let title = format!("Query {}", self.next_number);
        self.next_number += 1;
        let tab = self.add_tab(title, text, window, cx);
        if let Some((options, id)) = inherited {
            tab.update(cx, |tab, cx| {
                tab.connection_id = id;
                if let Some(options) = options {
                    tab.connect(options, window, cx);
                }
            });
        }
        self.activate(self.tabs.len() - 1, window, cx);
        tab
    }

    /// Shows a history entry, always in the same tab unless the user has made that tab their own.
    pub fn preview_history(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        let reusable = |t: &QueryTab| !t.dirty && t.path.is_none() && !t.is_running() && !t.transaction;
        let shown = self.preview.as_ref().and_then(|p| self.tabs.iter().position(|t| t == p));
        if let Some(ix) = shown.filter(|ix| reusable(self.tabs[*ix].read(cx))) {
            self.tabs[ix].clone().update(cx, |tab, cx| tab.load_text(sql, window, cx));
            return self.activate(ix, window, cx);
        }
        self.keep_preview(cx);
        let tab = self.new_query(sql, window, cx);
        // The number is taken when the preview becomes a tab of its own.
        self.next_number -= 1;
        tab.update(cx, |tab, _| tab.title = PREVIEW_TITLE.into());
        self.preview = Some(tab);
    }

    /// Turns the preview into a normal tab.
    pub fn keep_preview(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.preview.take().filter(|t| self.tabs.contains(t)) else { return };
        if tab.read(cx).path.is_none() {
            let title = format!("Query {}", self.next_number);
            self.next_number += 1;
            tab.update(cx, |tab, cx| {
                tab.title = title.into();
                cx.notify();
            });
        }
        self.schedule_save(cx);
    }

    pub fn active_tab(&self) -> Option<&Entity<QueryTab>> {
        self.tabs.get(self.active)
    }

    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = ix;
        self.tab_scroll.scroll_to_item(ix);
        self.diff = None;
        if let Some(tab) = self.active_tab() {
            tab.read(cx).editor.clone().update(cx, |editor, cx| editor.focus(window, cx));
        }
        self.schedule_save(cx);
        cx.notify();
    }

    fn on_tab_event(
        &mut self,
        tab: &Entity<QueryTab>,
        event: &TabEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TabEvent::Changed => self.schedule_save(cx),
            TabEvent::NeedsConnection => self.ask_connection(window, cx),
            TabEvent::Connected => {
                if let Some(options) = tab.read(cx).options.clone() {
                    let catalog = self.explorer.update(cx, |e, cx| e.catalog(&options, cx));
                    tab.read(cx).completion.borrow_mut().catalog = Some(catalog);
                }
                self.remember_connection(tab, window, cx);
            }
            TabEvent::Problem(text) => self.report(text.clone(), window, cx),
            TabEvent::Notice(text) => {
                let text = text.clone();
                window.defer(cx, move |window, cx| window.push_notification(Notification::success(text), cx));
            }
            TabEvent::Executed(entry) => {
                if complete::changes_schema(tab.read(cx).engine(), &entry.sql) {
                    refresh_metadata(tab, cx);
                }
                self.record(entry, window, cx);
            }
        }
    }

    fn record(&mut self, entry: &HistoryEntry, window: &mut Window, cx: &mut Context<Self>) {
        if self.history_paused {
            return;
        }
        if let Err(e) = self.store.add_history(entry) {
            self.report(format!("History could not be saved: {e}"), window, cx);
        }
        self.reload_history(cx);
    }

    fn reload_history(&mut self, cx: &mut Context<Self>) {
        let search = self.history_search.read(cx).value();
        self.history = self.store.search_history(&search, HISTORY_LIMIT).unwrap_or_default();
        cx.notify();
    }

    fn remember_connection(&mut self, tab: &Entity<QueryTab>, window: &mut Window, cx: &mut Context<Self>) {
        // Tabs that inherited a saved connection only switched database, which is not a new entry.
        if tab.read(cx).connection_id.is_some() {
            return;
        }
        let Some(options) = tab.read(cx).options.clone() else { return };
        let saved = SavedConnection {
            id: 0,
            name: String::new(),
            engine: options.engine,
            user: options.user().to_string(),
            server: options.server,
            database: options.database,
            encrypt: options.encrypt,
            trust_cert: options.trust_cert,
            color: 0,
        };
        match self.store.save_connection(&saved, unix_now()) {
            Ok(id) => tab.update(cx, |tab, _| tab.connection_id = Some(id)),
            Err(e) => self.report(format!("Connection could not be saved: {e}"), window, cx),
        }
        self.set_connections(self.store.connections().unwrap_or_default(), cx);
        self.schedule_save(cx);
        cx.notify();
    }

    /// Tells the explorer which connections are being opened by a tab.
    fn show_connecting(&mut self, cx: &mut Context<Self>) {
        let connecting = self.tabs.iter().map(|t| t.read(cx)).filter(|t| t.link == Link::Connecting);
        let ids = connecting.filter_map(|t| t.connection_id).collect();
        self.explorer.update(cx, |e, cx| e.set_connecting(ids, cx));
    }

    fn set_connections(&mut self, connections: Vec<SavedConnection>, cx: &mut Context<Self>) {
        self.connections = connections.clone();
        self.explorer.update(cx, |e, cx| e.set_connections(connections, cx));
    }

    fn on_explorer_event(
        &mut self,
        _: &Entity<Explorer>,
        event: &ExplorerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ExplorerEvent::AddConnection => drop(self.open_connect(None, window, cx)),
            ExplorerEvent::EditConnection(saved) => drop(self.open_connect(Some(saved.clone()), window, cx)),
            ExplorerEvent::ForgetConnection(saved) => self.forget_connection(saved.clone(), window, cx),
            ExplorerEvent::Query { connection, database, sql, run } => {
                let mut saved = connection.clone();
                if let Some(database) = database {
                    saved.database = database.clone();
                }
                self.use_connection(saved, sql, *run, window, cx);
            }
            ExplorerEvent::InsertText(text) => {
                if let Some(tab) = self.active_tab() {
                    let editor = tab.read(cx).editor.clone();
                    editor.update(cx, |editor, cx| {
                        editor.replace(text.clone(), window, cx);
                        editor.focus(window, cx);
                    });
                }
            }
            ExplorerEvent::Leave => self.focus_editor(window, cx),
            ExplorerEvent::Problem(message) => self.report(message.clone(), window, cx),
        }
    }

    fn focus_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.active_tab().cloned() {
            tab.update(cx, |tab, cx| tab.focus_editor(window, cx));
        }
    }

    /// Shows a panel; a tree also takes the keyboard.
    fn show_sidebar(&mut self, sidebar: Sidebar, window: &mut Window, cx: &mut Context<Self>) {
        self.show_sidebar = true;
        self.select_sidebar(sidebar, cx);
        match sidebar {
            Sidebar::Explorer => self.explorer.read(cx).focus.clone().focus(window, cx),
            Sidebar::Files => self.file_tree.read(cx).focus.clone().focus(window, cx),
            Sidebar::Git => self.git.read(cx).focus.clone().focus(window, cx),
            Sidebar::History => {}
        }
        cx.notify();
    }

    fn select_sidebar(&mut self, sidebar: Sidebar, cx: &mut Context<Self>) {
        self.sidebar = sidebar;
        self.git.update(cx, |git, cx| git.set_visible(sidebar == Sidebar::Git, cx));
        cx.notify();
    }

    fn on_git_event(&mut self, _: &Entity<GitPanel>, event: &GitEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            GitEvent::Leave => self.close_diff(window, cx),
            GitEvent::PickFolder => self.file_tree.update(cx, |tree, cx| tree.pick_root(cx)),
            GitEvent::Show(change) => {
                let Some(root) = self.git.read(cx).ready().map(|s| s.root.clone()) else { return };
                let diff = cx.new(|cx| DiffView::new(root, change.clone(), cx));
                self.diff_subscription = Some(cx.subscribe_in(&diff, window, |this, _, event, window, cx| match event {
                    DiffEvent::Close => this.close_diff(window, cx),
                    DiffEvent::Open(path) => {
                        this.diff = None;
                        this.open_path(path.clone(), window, cx);
                    }
                }));
                self.diff = Some(diff);
            }
            GitEvent::Refreshed => {
                let Some(diff) = self.diff.clone() else { return };
                let path = &diff.read(cx).change.path;
                let now = self.git.read(cx).ready().and_then(|s| s.changes.iter().find(|c| c.path == *path).cloned());
                match now {
                    Some(change) => diff.update(cx, |diff, cx| diff.read(change, cx)),
                    None => self.diff = None,
                }
            }
            GitEvent::Commit => self.commit(window, cx),
            GitEvent::Committed(id) => {
                window.push_notification(Notification::success(format!("Committed {id}")), cx);
            }
        }
        cx.notify();
    }

    /// Text that is only in the editor would not be part of the commit.
    fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(status) = self.git.read(cx).ready().cloned() else { return };
        let staged: Vec<PathBuf> =
            status.changes.iter().filter(|c| c.staged != Staged::No).map(|c| status.root.join(&c.path)).collect();
        let unsaved: Vec<String> = self
            .tabs
            .iter()
            .map(|t| t.read(cx))
            .filter(|t| t.dirty && t.path.as_ref().is_some_and(|p| staged.contains(p)))
            .map(|t| t.title.to_string())
            .collect();
        let git = self.git.clone();
        if unsaved.is_empty() {
            return git.update(cx, |git, cx| git.commit(window, cx));
        }
        let message = format!("{} has changes that are not saved. They will not be in the commit.", unsaved.join(", "));
        confirm("Commit without unsaved changes?", message, "Commit", window, cx, move |window, cx| {
            git.update(cx, |git, cx| git.commit(window, cx));
        });
    }

    fn close_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.diff = None;
        self.focus_editor(window, cx);
        cx.notify();
    }

    fn run_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Never run a query that is hidden behind a diff.
        if self.diff.is_some() {
            return self.close_diff(window, cx);
        }
        self.with_tab(cx, |tab, cx| tab.run(window, cx));
    }

    pub fn report(&mut self, message: String, window: &mut Window, cx: &mut Context<Self>) {
        // Deferred because the notification layer does not exist while the window is being built.
        window.defer(cx, move |window, cx| window.push_notification(Notification::error(message), cx));
    }

    fn snapshot(&self, cx: &App) -> Vec<SavedTab> {
        self.tabs.iter().enumerate().map(|(ix, tab)| saved_tab(tab.read(cx), ix == self.active, cx)).collect()
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.autosave = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_DELAY).await;
            let Ok((store, tabs)) = this.update(cx, |this, cx| (this.store.clone(), this.snapshot(cx))) else {
                return;
            };
            // A failure here is retried by the next edit and reported when the window closes.
            let _ = cx.background_spawn(async move { store.save_tabs(&tabs) }).await;
        }));
    }

    pub fn save_now(&mut self, cx: &mut Context<Self>) -> rusqlite::Result<()> {
        self.autosave = None;
        self.store.save_tabs(&self.snapshot(cx))
    }

    fn may_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let saved = self.save_now(cx);
        let busy = self.tabs.iter().any(|t| t.read(cx).transaction || t.read(cx).is_running());
        let message = match saved {
            Err(e) => format!("Your open tabs could not be saved: {e}\nClose anyway and lose unsaved changes?"),
            Ok(()) if busy => {
                "A query is running or a transaction is open. Closing cancels it and rolls it back.".into()
            }
            Ok(()) if self.tabs.iter().any(|t| t.read(cx).has_edits(cx)) => {
                "Changed cells in a result have not been saved to the database.".into()
            }
            Ok(()) => return true,
        };
        confirm("Close GSql?", message, "Close", window, cx, |_, cx| cx.quit());
        false
    }

    pub fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix).cloned() else { return };
        let mut reasons = Vec::new();
        {
            let tab = tab.read(cx);
            let blank = tab.text(cx).trim().is_empty();
            if tab.transaction || tab.is_running() {
                reasons.push("A query is running or a transaction is open. Closing cancels it and rolls it back.".into());
            }
            if tab.has_edits(cx) {
                reasons.push("Changed cells have not been saved to the database.".to_string());
            }
            // An emptied file is a change too, an emptied new query is not.
            if tab.dirty && (tab.path.is_some() || !blank) {
                let kept = if blank { "" } else { " The text stays in the history." };
                reasons.push(format!("{} has unsaved changes.{kept}", tab.title));
            }
        }
        if reasons.is_empty() {
            return self.force_close(&tab, window, cx);
        }
        let this = cx.weak_entity();
        confirm(
            "Close this query?",
            reasons.join("\n"),
            "Close",
            window,
            cx,
            move |window, cx| {
                let _ = this.update(cx, |this, cx| this.force_close(&tab, window, cx));
            },
        );
    }

    fn force_close(&mut self, tab: &Entity<QueryTab>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t == tab) else { return };
        tab.update(cx, |tab, cx| tab.disconnect(cx));
        let saved = saved_tab(tab.read(cx), false, cx);
        if let Some(path) = &saved.path {
            let _ = self.store.save_file_bookmarks(path, &saved.bookmarks);
        }
        if !saved.text.trim().is_empty() {
            // Unsaved text goes to history, and Ctrl+Shift+T brings it back.
            if saved.dirty {
                let (server, database) = (tab.read(cx).server().to_string(), tab.read(cx).database.clone());
                let entry = HistoryEntry {
                    id: 0,
                    executed_at: unix_now(),
                    server,
                    database,
                    sql: saved.text.clone(),
                    duration_ms: 0,
                    rows: 0,
                    outcome: "draft".into(),
                };
                self.record(&entry, window, cx);
            }
            self.closed.push(saved);
        }
        self.tabs.remove(ix);
        if self.tabs.is_empty() {
            self.active = 0;
            self.new_query("", window, cx);
        } else {
            let next = if ix < self.active { self.active - 1 } else { self.active };
            self.activate(next.min(self.tabs.len() - 1), window, cx);
        }
    }

    fn reopen_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(saved) = self.closed.pop() {
            self.restore_tab(saved, window, cx);
            self.activate(self.tabs.len() - 1, window, cx);
        }
    }

    fn step_tab(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.tabs.len() as isize;
        self.activate((self.active as isize + step).rem_euclid(count) as usize, window, cx);
    }

    fn open_connect(
        &mut self,
        initial: Option<SavedConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ConnectForm> {
        let initial = initial.unwrap_or(SavedConnection { encrypt: true, ..Default::default() });
        let form = cx.new(|cx| ConnectForm::new(initial, &self.connections, window, cx));
        self.subscriptions.push(cx.subscribe_in(&form, window, Self::on_connect_request));
        connect::open_dialog(form.clone(), window, cx);
        form
    }

    fn on_connect_request(
        &mut self,
        form: &Entity<ConnectForm>,
        request: &ConnectRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (connection, options) = (&request.connection, request.options.clone());
        let old = self.connections.iter().find(|c| connection.id != 0 && c.id == connection.id).cloned();
        if let Some(other) = self.connections.iter().find(|c| old.is_some() && c.id != connection.id && c.same_target(connection)) {
            let reason = format!("\"{}\" already has this server, database and user.", other.title());
            return form.update(cx, |form, cx| form.reject(reason, cx));
        }
        let id = match self.store.save_connection(connection, unix_now()) {
            Ok(id) => id,
            Err(e) => {
                let reason = format!("The connection could not be saved: {e}");
                return form.update(cx, |form, cx| form.reject(reason, cx));
            }
        };
        window.close_dialog(cx);
        let opened = request.opened.take();
        if let Auth::Sql { user, password } = &options.auth {
            if !request.remember {
                secrets::delete(options.engine, &options.server, user);
            } else if opened.is_none() && password.is_empty() {
                // Saved without having been tried, so an empty password most likely means "not entered".
            } else if let Err(e) = secrets::save(options.engine, &options.server, user, password) {
                self.report(format!("Password could not be stored: {e}"), window, cx);
            }
        }
        // Metadata must use the new password and encryption settings too.
        self.explorer.update(cx, |e, cx| e.reset_catalog(&options, cx));
        self.set_connections(self.store.connections().unwrap_or_default(), cx);
        if let Some(old) = old {
            self.delete_unused_password(&old);
        }
        // Tabs that connect later must use the new settings. Open sessions keep what they are connected to.
        for tab in self.tabs.iter().filter(|t| t.read(cx).connection_id == Some(id)).cloned().collect::<Vec<_>>() {
            if tab.read(cx).link == Link::Offline {
                tab.update(cx, |tab, _| {
                    tab.database = options.database.clone();
                    tab.options = Some(options.clone());
                });
            }
        }
        if let Some(opened) = opened {
            let busy = self.active_tab().is_none_or(|t| t.read(cx).transaction || t.read(cx).is_running());
            if busy {
                // Its work would be lost with its session.
                let title = format!("Query {}", self.next_number);
                self.next_number += 1;
                self.add_tab(title, "", window, cx);
                self.activate(self.tabs.len() - 1, window, cx);
            }
            self.tabs[self.active].clone().update(cx, |tab, cx| {
                tab.connection_id = Some(id);
                tab.adopt(options, opened, window, cx);
                tab.focus_editor(window, cx);
            });
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// Uses the active tab if it is still empty, otherwise opens a new one.
    fn use_connection(
        &mut self,
        saved: SavedConnection,
        sql: &str,
        run: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let reuse = self.active_tab().is_some_and(|t| {
            let t = t.read(cx);
            t.path.is_none() && !t.is_running() && !t.transaction && t.text(cx).trim().is_empty()
        });
        let Some(options) = saved_options(&saved) else {
            // Not `saved`, whose database may be another one than the user saved.
            let original = self.connections.iter().find(|c| c.id == saved.id).cloned();
            self.open_connect(original, window, cx);
            return;
        };
        let tab = if reuse {
            self.tabs[self.active].clone()
        } else {
            let title = format!("Query {}", self.next_number);
            self.next_number += 1;
            self.add_tab(title, "", window, cx);
            self.activate(self.tabs.len() - 1, window, cx);
            self.tabs[self.active].clone()
        };
        tab.update(cx, |tab, cx| {
            tab.connection_id = Some(saved.id);
            tab.connect(options, window, cx);
            if !sql.is_empty() {
                tab.editor.update(cx, |editor, cx| editor.replace(sql.to_string(), window, cx));
            }
            if run {
                tab.run(window, cx);
            }
            tab.focus_editor(window, cx);
        });
    }

    fn open_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let options = PathPromptOptions { files: true, directories: false, multiple: true, prompt: None };
        let paths = cx.prompt_for_paths(options);
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    for path in paths {
                        this.open_path(path, window, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub fn open_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|t| t.read(cx).path.as_ref() == Some(&path)) {
            return self.activate(ix, window, cx);
        }
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > FILE_LIMIT) {
            let message = format!("{} is larger than {} MB.", path.display(), FILE_LIMIT >> 20);
            return self.report(message, window, cx);
        }
        match files::read_script(&path) {
            Ok(text) => {
                let tab = self.new_query(&text, window, cx);
                let bookmarks = self.store.file_bookmarks(&path.to_string_lossy()).unwrap_or_default();
                tab.update(cx, |tab, cx| {
                    tab.set_bookmarks(bookmarks, cx);
                    tab.title = file_title(&path);
                    tab.path = Some(path);
                });
            }
            Err(e) => self.report(format!("{}: {e}", path.display()), window, cx),
        }
    }

    fn save_file(&mut self, ask: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab().cloned() else { return };
        if let Some(path) = tab.read(cx).path.clone().filter(|_| !ask) {
            return self.write_file(&tab, path, window, cx);
        }
        let current = tab.read(cx).path.clone();
        let folder = current.as_deref().and_then(Path::parent).map(Path::to_path_buf);
        let folder = folder.or_else(std::env::home_dir).unwrap_or_default();
        let name = match &current {
            Some(path) => file_title(path).to_string(),
            None => format!("{}.sql", tab.read(cx).title),
        };
        let path = cx.prompt_for_new_path(&folder, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(path))) = path.await {
                let _ = this.update_in(cx, |this, window, cx| this.write_file(&tab, path, window, cx));
            }
        })
        .detach();
    }

    fn write_file(&mut self, tab: &Entity<QueryTab>, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let is_keymap = path == keymap::path();
        let text = tab.read(cx).text(cx);
        // JSON parsers reject a BOM, so the keymap is written as plain UTF-8.
        let written = if is_keymap { std::fs::write(&path, &text) } else { files::write_script(&path, &text) };
        if let Err(e) = written {
            return self.report(format!("{} was not saved: {e}", path.display()), window, cx);
        }
        tab.update(cx, |tab, cx| {
            tab.title = file_title(&path);
            tab.path = Some(path);
            tab.dirty = false;
            cx.notify();
        });
        self.git.update(cx, |git, cx| git.refresh(cx));
        self.schedule_save(cx);
        if is_keymap {
            cx.clear_key_bindings();
            gpui_component::init(cx);
            match keymap::load(cx) {
                Some(problem) => self.report(format!("keymap.json: {problem}"), window, cx),
                None => window.push_notification(Notification::success("Shortcuts updated"), cx),
            }
        }
    }

    fn edit_keymap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = keymap::path();
        if !path.exists()
            && let Err(e) = std::fs::write(&path, keymap::default_file())
        {
            return self.report(format!("{}: {e}", path.display()), window, cx);
        }
        self.open_path(path, window, cx);
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (mode, name) =
            if cx.theme().is_dark() { (ThemeMode::Light, "light") } else { (ThemeMode::Dark, "dark") };
        palette::apply(mode, window, cx);
        let _ = self.store.set_setting(THEME, name);
        cx.notify();
    }

    fn show_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_sidebar = true;
        self.select_sidebar(Sidebar::History, cx);
        self.history_search.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        self.history_paused = !self.history_paused;
        let _ = self.store.set_setting(PAUSE_HISTORY, if self.history_paused { "1" } else { "0" });
        cx.notify();
    }

    fn with_tab(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut QueryTab, &mut Context<QueryTab>)) {
        if let Some(tab) = self.active_tab().cloned() {
            tab.update(cx, f);
        }
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.active_tab().is_some_and(|t| t.read(cx).is_running());
        let theme_icon = if cx.theme().is_dark() { IconName::Sun } else { IconName::Moon };
        // Windows takes the title bar for a handle that moves the window and keeps the clicks on it, also
        // those on a button, unless the button covers the bar.
        let clickable = |button: Button| div().occlude().child(button);
        TitleBar::new().child(
            h_flex()
                .w_full()
                .gap_1()
                .pr_2()
                .child(clickable(
                    Button::new("sidebar").ghost().small().icon(IconName::PanelLeft).tooltip("Sidebar").on_click(
                        cx.listener(|this, _, _, cx| {
                            this.show_sidebar = !this.show_sidebar;
                            cx.notify();
                        }),
                    ),
                ))
                .child(clickable(
                    Button::new("run")
                        .ghost()
                        .small()
                        .icon(IconName::Play)
                        .label("Execute")
                        .tooltip("F5")
                        .loading(running)
                        .on_click(cx.listener(|this, _, w, cx| this.run_query(w, cx))),
                ))
                .when(running, |bar| {
                    bar.child(clickable(
                        Button::new("stop")
                            .danger()
                            .small()
                            .icon(IconName::Square)
                            .label("Stop")
                            .tooltip("Shift+F5")
                            .on_click(cx.listener(|this, _, _, cx| this.with_tab(cx, |tab, cx| tab.cancel(cx)))),
                    ))
                })
                .child(div().flex_1())
                .child(clickable(
                    Button::new("keymap")
                        .ghost()
                        .small()
                        .icon(LucideIcon::Keyboard)
                        .tooltip("Edit shortcuts")
                        .on_click(cx.listener(|this, _, w, cx| this.edit_keymap(w, cx))),
                ))
                .child(clickable(
                    Button::new("theme")
                        .ghost()
                        .small()
                        .icon(theme_icon)
                        .tooltip("Light / dark")
                        .on_click(cx.listener(|this, _, w, cx| this.toggle_theme(w, cx))),
                )),
        )
    }

    /// Opens the dialog prefilled with the active tab's connection.
    fn connect_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.active_tab().and_then(|t| t.read(cx).connection_id);
        let saved = self.connections.iter().find(|c| Some(c.id) == id).cloned();
        // A copy, so that connecting somewhere else from here does not change the saved connection.
        self.open_connect(saved.map(|c| SavedConnection { id: 0, ..c }), window, cx);
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.sidebar {
            Sidebar::Explorer => self.explorer.clone().into_any_element(),
            Sidebar::Files => self.file_tree.clone().into_any_element(),
            Sidebar::Git => self.git.clone().into_any_element(),
            Sidebar::History => self.render_history(cx).into_any_element(),
        };
        v_flex()
            .size_full()
            .bg(cx.theme().sidebar)
            .child(
                TabBar::new("sidebar-tabs")
                    .pl_3()
                    .underline()
                    .small()
                    .selected_index(self.sidebar as usize)
                    .child(Tab::new().label("Explorer"))
                    .child(Tab::new().label("Files"))
                    .child(Tab::new().label("Git"))
                    .child(Tab::new().label("History"))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        let sidebar = [Sidebar::Explorer, Sidebar::Files, Sidebar::Git, Sidebar::History][*ix];
                        this.select_sidebar(sidebar, cx);
                    })),
            )
            .child(div().flex_1().min_h_0().child(body))
    }

    fn forget_connection(&mut self, c: SavedConnection, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let message = format!("{} and its stored password will be removed from GSql.", c.title());
        confirm("Forget connection?", message, "Forget", window, cx, move |_, cx| {
            let _ = this.update(cx, |this, cx| {
                let _ = this.store.delete_connection(c.id);
                let left = this.connections.iter().filter(|o| o.id != c.id).cloned().collect();
                this.set_connections(left, cx);
                this.delete_unused_password(&c);
                cx.notify();
            });
        });
    }

    /// Call after the connection is gone. Another one for the same login may still need the password.
    fn delete_unused_password(&self, c: &SavedConnection) {
        if !c.user.is_empty() && !self.connections.iter().any(|o| o.same_login(c)) {
            secrets::delete(c.engine, &c.server, &c.user);
        }
    }

    fn render_history(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let paused = self.history_paused;
        let count = self.history.len();
        v_flex()
            .size_full()
            .p_2()
            .gap_2()
            .child(Input::new(&self.history_search).small().cleanable(true).prefix(IconName::Search))
            .child(
                div().relative().flex_1().min_h_0().vertical_scrollbar(&self.scroll).child(
                    uniform_list(
                        "history",
                        count,
                        cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                            range.map(|ix| this.render_history_row(ix, cx)).collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .size_full(),
                ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("pause")
                            .small()
                            .ghost()
                            .icon(if paused { IconName::Play } else { IconName::Pause })
                            .label(if paused { "Resume recording" } else { "Pause recording" })
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_pause(cx))),
                    )
                    .child(Button::new("clear").small().ghost().label("Clear…").on_click(cx.listener(
                        |_, _, window, cx| {
                            let this = cx.weak_entity();
                            let message = "Every recorded query will be deleted. This cannot be undone.".into();
                            confirm("Clear history?", message, "Clear", window, cx, move |_, cx| {
                                let _ = this.update(cx, |this, cx| {
                                    let _ = this.store.clear_history();
                                    this.reload_history(cx);
                                });
                            });
                        },
                    ))),
            )
    }

    fn render_history_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(entry) = self.history.get(ix) else { return div().into_any_element() };
        let theme = cx.theme();
        let (muted, hover) = (theme.muted_foreground, theme.list_hover);
        let color = match entry.outcome.as_str() {
            "ok" => theme.success,
            "failed" => theme.danger,
            _ => theme.warning,
        };
        let place = [entry.server.as_str(), entry.database.as_str()];
        let place = place.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" / ");
        let detail = format!("{} · {place}", ago(unix_now() - entry.executed_at));
        let first_line = entry.sql.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
        let id = entry.id;
        h_flex()
            .id(("history", ix))
            .w_full()
            .debug_selector(move || format!("history-{ix}"))
            .h(px(42.))
            .px_2()
            .gap_2()
            .rounded(px(4.))
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |this, event: &ClickEvent, w, cx| {
                // The first click of a double-click has already opened the preview.
                if event.click_count() == 2 {
                    this.keep_preview(cx);
                } else if event.click_count() == 1
                    && let Some(sql) = this.history.get(ix).map(|e| e.sql.clone())
                {
                    this.preview_history(&sql, w, cx);
                }
            }))
            .child(div().size(px(6.)).flex_shrink_0().rounded_full().bg(color))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .font_family(theme.mono_font_family.clone())
                            .truncate()
                            .child(results::preview(first_line)),
                    )
                    .child(div().text_xs().text_color(muted).truncate().child(detail)),
            )
            .child(Button::new(("delete-history", ix)).ghost().xsmall().icon(LucideIcon::X).tooltip("Delete").on_click(
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    let _ = this.store.delete_history(id);
                    this.reload_history(cx);
                }),
            ))
            .into_any_element()
    }

    /// The saved connection of a tab, as far as it still exists.
    fn connection_of(&self, tab: &QueryTab) -> Option<&SavedConnection> {
        self.connections.iter().find(|c| Some(c.id) == tab.connection_id)
    }

    /// What tells tabs apart that look the same.
    fn describe_tab(&self, tab: &QueryTab) -> Vec<(&'static str, String)> {
        let mut lines = Vec::new();
        let saved = self.connection_of(tab);
        if let Some(name) = saved.map(|c| c.name.clone()).filter(|name| !name.is_empty()) {
            lines.push(("Connection", name));
        }
        // Without a stored password, a tab does not know its server until it connects.
        let options = tab.options.as_ref().map(|o| (o.engine, o.server.clone(), o.user().to_string()));
        if let Some((engine, server, user)) =
            options.or_else(|| saved.map(|c| (c.engine, c.server.clone(), c.user.clone())))
        {
            lines.push(("Server", format!("{server} ({})", engine.label())));
            let database = if tab.database.is_empty() { saved.map_or("", |c| &c.database) } else { &tab.database };
            if !database.is_empty() {
                lines.push((if engine.schema_is_database() { "Schema" } else { "Database" }, database.to_string()));
            }
            lines.push(("User", if user.is_empty() { "Windows Authentication".into() } else { user }));
        }
        let state = match tab.link {
            Link::Online if tab.transaction => "Connected, open transaction",
            Link::Online => "Connected",
            Link::Connecting => "Connecting…",
            Link::Offline => "Not connected",
        };
        lines.push(("State", state.into()));
        if let Some(path) = &tab.path {
            lines.push(("File", path.display().to_string()));
        }
        lines
    }

    /// Whether tabs are out of sight, as of the last frame.
    fn tabs_overflow(&self) -> bool {
        self.tab_scroll.max_offset().x > px(0.)
    }

    /// Lists all tabs with their connections.
    fn render_tab_menu(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.weak_entity();
        Button::new("all-tabs").debug_selector(|| "all-tabs".into()).ghost().small().icon(IconName::ChevronDown).tooltip("All tabs").dropdown_menu(
            move |menu, _, cx| {
                let Some(workspace) = this.upgrade() else { return menu };
                let workspace = workspace.read(cx);
                workspace.tabs.iter().enumerate().fold(menu.scrollable(true).max_h(px(480.)), |menu, (ix, entity)| {
                    let tab = entity.read(cx);
                    let saved = workspace.connection_of(tab);
                    let engine = tab.options.as_ref().map(|o| o.engine).or(saved.map(|c| c.engine));
                    let title = format!("{}{}", tab.title, if tab.dirty && tab.path.is_some() { " •" } else { "" });
                    let connection = saved.map_or(String::new(), |c| c.title().to_string());
                    let (this, entity) = (this.clone(), entity.clone());
                    // Not a check mark: the menu would scroll there at the first move of the mouse, under the pointer.
                    let active = ix == workspace.active;
                    menu.item(
                        PopupMenuItem::element(move |_, cx| {
                            h_flex()
                                .debug_selector(move || format!("all-tabs-{ix}"))
                                .w_full()
                                .gap_2()
                                // Room for the scroll bar.
                                .pr_3()
                                .when(active, |row| row.font_weight(FontWeight::BOLD))
                                .child(div().w(px(16.)).flex_shrink_0().children(engine.map(|engine| engine_icon(engine).small())))
                                .child(div().max_w(px(320.)).truncate().child(title.clone()))
                                .child(div().flex_1())
                                .child(div().text_sm().text_color(cx.theme().muted_foreground).child(connection.clone()))
                        })
                        .on_click(move |_, window, cx| {
                            let _ = this.update(cx, |this, cx| {
                                if let Some(ix) = this.tabs.iter().position(|tab| *tab == entity) {
                                    this.activate(ix, window, cx);
                                }
                            });
                        }),
                    )
                })
            },
        )
    }

    fn render_tabs(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        // The layout knows only afterwards whether the tabs fit. The button makes less room for them, never more, so
        // this settles.
        let overflow = self.tabs_overflow();
        cx.on_next_frame(window, move |this, _, cx| {
            if this.tabs_overflow() != overflow {
                // The button would cover the end of the last tab.
                this.tab_scroll.scroll_to_item(this.active);
                cx.notify();
            }
        });
        TabBar::new("query-tabs")
            .track_scroll(&self.tab_scroll)
            .selected_index(self.active)
            .children(self.tabs.iter().enumerate().map(|(ix, tab)| {
                let tab = tab.read(cx);
                let mark = if tab.dirty && tab.path.is_some() { " •" } else { "" };
                let saved = self.connection_of(tab);
                let engine = tab.options.as_ref().map(|o| o.engine).or(saved.map(|c| c.engine));
                let color = saved.and_then(|c| palette::tag(c.color, cx));
                let details = self.describe_tab(tab);
                Tab::new()
                .label(format!("{}{mark}", tab.title))
                .when_some(engine, |t, engine| t.prefix(div().pl_2().child(engine_icon(engine).small())))
                // A stripe along the top edge, which leaves the layout of the tab alone.
                .when_some(color, |t, color| {
                    t.shadow(vec![BoxShadow {
                        color,
                        offset: point(px(0.), px(3.)),
                        blur_radius: px(0.),
                        spread_radius: px(0.),
                        inset: true,
                    }])
                })
                .tooltip(move |window, cx| {
                    let details = details.clone();
                    Tooltip::element(move |_, cx| {
                        let muted = cx.theme().muted_foreground;
                        v_flex().gap_0p5().py_1().children(details.iter().map(|(label, value)| {
                            h_flex()
                                .gap_2()
                                .child(div().w(px(76.)).flex_shrink_0().text_color(muted).child(*label))
                                .child(value.clone())
                        }))
                    })
                    .build(window, cx)
                })
                .suffix(
                    Button::new(("close-tab", ix)).ghost().xsmall().icon(LucideIcon::X).on_click(cx.listener(
                        move |this, _, w, cx| {
                            cx.stop_propagation();
                            this.close_tab(ix, w, cx);
                        },
                    )),
                )
                .debug_selector(move || format!("tab-{ix}"))
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _, w, cx| this.close_tab(ix, w, cx)),
                )
            }))
            .suffix(
                h_flex().when(overflow, |row| row.child(self.render_tab_menu(cx))).child(
                    Button::new("new-tab")
                        .ghost()
                        .small()
                        .icon(IconName::Plus)
                        .tooltip("New query (Ctrl+N)")
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.new_query("", w, cx);
                        })),
                ),
            )
            .on_click(cx.listener(|this, ix: &usize, w, cx| this.activate(*ix, w, cx)))
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut bar = StatusBar::new();
        let Some(tab) = self.active_tab().map(|t| t.read(cx)) else { return bar };
        let (color, text) = match tab.link {
            Link::Online => {
                (cx.theme().success, {
                    let id = if tab.engine() == Engine::SqlServer { "SPID" } else { "ID" };
                    let name = self.connections.iter().find(|c| Some(c.id) == tab.connection_id).map_or("", |c| &c.name);
                    let name = if name.is_empty() { String::new() } else { format!("{name} · ") };
                    format!("{name}{} ({} {}) · {id} {}", tab.server(), tab.engine().label(), tab.version, tab.spid)
                })
            }
            Link::Connecting => (cx.theme().warning, format!("Connecting to {}…", tab.server())),
            Link::Offline => (cx.theme().muted_foreground, "Not connected".to_string()),
        };
        bar = bar.left(h_flex().gap_2().child(div().size(px(8.)).rounded_full().bg(color)).child(text));
        if tab.transaction {
            bar = bar.left(div().text_color(cx.theme().warning).child("Open transaction"));
        }
        if let Some(seconds) = tab.running_seconds() {
            bar = bar.right(format!("Running {}:{:02}", seconds / 60, seconds % 60));
        } else if let Some(elapsed) = tab.elapsed {
            bar = bar.right(format!("{:.3} s", elapsed.as_secs_f64()));
        }
        let position = tab.editor.read(cx).cursor_position();
        if let Some(selected) = &tab.selected {
            bar = bar.right(selected.clone());
        }
        bar.right(format!("{}{} rows", tab.rows, if tab.has_more(cx) { "+" } else { "" }))
            .right(format!("Ln {}, Col {}", position.line + 1, position.character + 1))
    }
}

fn saved_tab(tab: &QueryTab, active: bool, cx: &App) -> SavedTab {
    SavedTab {
        title: tab.title.to_string(),
        path: tab.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        text: tab.text(cx),
        dirty: tab.dirty,
        connection: tab.connection_id,
        database: tab.database.clone(),
        active,
        bookmarks: tab.bookmarks.rows(),
    }
}

fn file_title(path: &Path) -> SharedString {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned().into()
}

fn ago(seconds: i64) -> String {
    match seconds {
        ..60 => "now".into(),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86_400 => format!("{} h ago", seconds / 3600),
        _ => format!("{} d ago", seconds / 86_400),
    }
}

fn confirm(
    title: &'static str,
    message: String,
    action: &'static str,
    window: &mut Window,
    cx: &mut App,
    on_ok: impl Fn(&mut Window, &mut App) + 'static,
) {
    let on_ok = std::rc::Rc::new(on_ok);
    window.open_alert_dialog(cx, move |dialog, _, _| {
        let on_ok = on_ok.clone();
        dialog
            .title(title)
            .description(message.clone())
            .ok_text(action)
            .ok_variant(ButtonVariant::Danger)
            .show_cancel(true)
            .on_ok(move |_, window, cx| {
                on_ok(window, cx);
                true
            })
    });
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let center = v_flex()
            .size_full()
            .child(self.render_tabs(window, cx))
            .map(|center| match &self.diff {
                Some(diff) => center.child(div().flex_1().min_h_0().child(diff.clone())),
                None => center
                    .child(self.render_target(window, cx))
                    .child(div().flex_1().min_h_0().children(self.active_tab().cloned())),
            });
        v_flex()
            .size_full()
            .key_context(CONTEXT)
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(|this, _: &RunQuery, w, cx| this.run_query(w, cx)))
            .on_action(cx.listener(|this, _: &CancelQuery, _, cx| this.with_tab(cx, |tab, cx| tab.cancel(cx))))
            .on_action(cx.listener(|this, _: &NewQuery, w, cx| {
                this.new_query("", w, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, w, cx| this.close_tab(this.active, w, cx)))
            .on_action(cx.listener(|this, _: &ReopenTab, w, cx| this.reopen_tab(w, cx)))
            .on_action(cx.listener(|this, _: &NextTab, w, cx| this.step_tab(1, w, cx)))
            .on_action(cx.listener(|this, _: &PrevTab, w, cx| this.step_tab(-1, w, cx)))
            .on_action(cx.listener(|this, _: &OpenFile, w, cx| this.open_files(w, cx)))
            .on_action(cx.listener(|this, _: &SaveFile, w, cx| this.save_file(false, w, cx)))
            .on_action(cx.listener(|this, _: &SaveFileAs, w, cx| this.save_file(true, w, cx)))
            .on_action(cx.listener(|this, _: &ToggleResults, _, cx| {
                this.with_tab(cx, |tab, cx| {
                    tab.show_results = !tab.show_results;
                    cx.notify();
                })
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.show_sidebar = !this.show_sidebar;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ShowHistory, w, cx| this.show_history(w, cx)))
            .on_action(cx.listener(|this, _: &ShowExplorer, w, cx| this.show_sidebar(Sidebar::Explorer, w, cx)))
            .on_action(cx.listener(|this, _: &ShowFiles, w, cx| this.show_sidebar(Sidebar::Files, w, cx)))
            .on_action(cx.listener(|this, _: &ShowGit, w, cx| this.show_sidebar(Sidebar::Git, w, cx)))
            .on_action(cx.listener(|this, _: &RefreshMetadata, _, cx| {
                if let Some(tab) = this.active_tab() {
                    refresh_metadata(tab, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Connect, w, cx| this.connect_active(w, cx)))
            .on_action(cx.listener(|this, _: &EditKeymap, w, cx| this.edit_keymap(w, cx)))
            .on_action(cx.listener(|this, _: &ToggleTheme, w, cx| this.toggle_theme(w, cx)))
            .child(self.render_title_bar(cx))
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("main-split")
                        .child(
                            resizable_panel()
                                .visible(self.show_sidebar)
                                .size(px(260.))
                                .size_range(px(180.)..px(600.))
                                .child(self.render_sidebar(cx)),
                        )
                        .child(resizable_panel().child(center)),
                ),
            )
            .child(self.render_status(cx))
    }
}
