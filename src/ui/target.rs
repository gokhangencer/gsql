//! The bar above the editor: which connection and database or schema the current tab uses.

use std::rc::Rc;

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    searchable_list::{SearchableListItem, SearchableVec},
    select::{Select, SelectEvent, SelectState},
    spinner::Spinner,
};
use gpui_kit_assets::IconName as LucideIcon;

use super::{Link, Workspace, confirm, connect::saved_options, engine_icon::engine_icon, palette};
use crate::{
    db::{Engine, isolation::Isolation},
    store::SavedConnection,
};

/// The entry of the connection list that opens the connect dialog. No saved connection has this id.
const NEW_CONNECTION: i64 = 0;

#[derive(Clone)]
pub struct Choice<T> {
    value: T,
    title: SharedString,
    engine: Option<Engine>,
    color: Option<Hsla>,
}

impl Choice<i64> {
    pub fn connection(c: &SavedConnection, cx: &App) -> Self {
        Self { value: c.id, title: describe(c), engine: Some(c.engine), color: palette::tag(c.color, cx) }
    }
}

impl Choice<String> {
    pub fn name(name: String) -> Self {
        Self { title: name.clone().into(), value: name, engine: None, color: None }
    }

    /// Has an empty value.
    pub fn all_schemas() -> Self {
        Self { value: String::new(), title: "All schemas".into(), engine: None, color: None }
    }
}

impl Choice<Isolation> {
    fn isolation(level: Isolation, engine: Engine) -> Self {
        let is_default = level == Isolation::default_of(engine);
        let title = format!("{}{}", level.label(), if is_default { " (default)" } else { "" });
        Self { value: level, title: title.into(), engine: None, color: None }
    }
}

impl<T> Choice<T> {
    fn row(&self) -> Div {
        h_flex()
            .gap_1p5()
            .children(self.color.map(|color| div().size(px(8.)).flex_shrink_0().rounded_full().bg(color)))
            .children(self.engine.map(|engine| engine_icon(engine).small().flex_shrink_0()))
            .child(div().truncate().child(self.title.clone()))
    }
}

impl<T: Clone + PartialEq> SearchableListItem for Choice<T> {
    type Value = T;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn display_title(&self) -> Option<AnyElement> {
        Some(self.row().into_any_element())
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.row()
    }

    fn value(&self) -> &T {
        &self.value
    }
}

type Choices<T> = SearchableVec<Choice<T>>;

/// What the lists show, to update them only when it changes.
#[derive(Clone, Default, PartialEq)]
struct Shown {
    connections: Vec<SavedConnection>,
    connection: Option<i64>,
    databases: Option<Rc<Vec<String>>>,
    database: String,
    isolation: Option<(Engine, Isolation)>,
}

pub struct TargetBar {
    pub connection: Entity<SelectState<Choices<i64>>>,
    pub database: Entity<SelectState<Choices<String>>>,
    pub isolation: Entity<SelectState<Choices<Isolation>>>,
    shown: Shown,
    /// Run the script once a connection is picked, because the user asked for that first.
    run_after: bool,
}

/// Names tell connections apart; without one it takes the server, database and user.
fn describe(c: &SavedConnection) -> SharedString {
    if !c.name.is_empty() {
        return c.name.clone().into();
    }
    let parts = [&c.server, &c.database, &c.user].into_iter().filter(|p| !p.is_empty()).map(String::as_str);
    parts.collect::<Vec<_>>().join(" · ").into()
}

impl TargetBar {
    /// Whether the list of databases has arrived.
    #[cfg(test)]
    pub fn has_databases(&self) -> bool {
        self.shown.databases.is_some()
    }

    pub fn new(window: &mut Window, cx: &mut Context<Workspace>) -> (Self, Vec<Subscription>) {
        let connection = cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true));
        let database = cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true));
        let isolation = cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&connection, window, |this: &mut Workspace, _, event: &SelectEvent<Choices<i64>>, window, cx| {
                let SelectEvent::Confirm(Some(id)) = event else { return };
                this.pick_connection(*id, window, cx);
            }),
            cx.subscribe(&connection, |_, _, _: &DismissEvent, cx| {
                // After a choice that closed the list has been handled.
                let this = cx.weak_entity();
                cx.defer(move |cx| {
                    let _ = this.update(cx, |this, _| this.target.run_after = false);
                });
            }),
            cx.subscribe_in(&database, window, |this, _, event: &SelectEvent<Choices<String>>, window, cx| {
                let SelectEvent::Confirm(Some(name)) = event else { return };
                this.pick_database(name.clone(), window, cx);
            }),
            cx.subscribe_in(&isolation, window, |this, _, event: &SelectEvent<Choices<Isolation>>, window, cx| {
                let SelectEvent::Confirm(Some(level)) = event else { return };
                // Shows the real one again if the server refuses.
                this.target.shown = Shown::default();
                if let Some(tab) = this.active_tab().cloned() {
                    tab.update(cx, |tab, cx| {
                        tab.set_isolation(*level, cx);
                        tab.focus_editor(window, cx);
                    });
                }
                cx.notify();
            }),
        ];
        (Self { connection, database, isolation, shown: Shown::default(), run_after: false }, subscriptions)
    }
}

impl Workspace {
    /// F5 in a tab without a connection. Asks which saved one to use instead of guessing.
    pub fn ask_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connections.is_empty() {
            self.open_connect(None, window, cx);
            return;
        }
        self.target.run_after = true;
        let connection = self.target.connection.clone();
        connection.update(cx, |list, cx| list.focus(window, cx));
        // The list has no function to open it, but does so for the keyboard. Deferred, because this runs
        // while the workspace is being updated.
        window.defer(cx, |window, cx| {
            window.dispatch_keystroke(Keystroke::parse("enter").expect("a valid key"), cx);
            // The first one was used last, so Enter takes it. The list gets keys once it has been drawn.
            window.on_next_frame(|window, _| {
                window.on_next_frame(|window, cx| {
                    window.dispatch_keystroke(Keystroke::parse("down").expect("a valid key"), cx);
                });
            });
        });
        cx.notify();
    }

    fn pick_connection(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let run = std::mem::take(&mut self.target.run_after);
        // Shows the real state again if the choice comes to nothing.
        self.target.shown = Shown::default();
        cx.notify();
        if id == NEW_CONNECTION {
            self.open_connect(None, window, cx);
            return;
        }
        let Some(saved) = self.connections.iter().find(|c| c.id == id).cloned() else { return };
        let Some(tab) = self.active_tab().cloned() else { return };
        self.unless_busy(window, cx, move |this, window, cx| {
            let Some(options) = saved_options(&saved) else {
                this.open_connect(Some(saved.clone()), window, cx);
                return;
            };
            tab.update(cx, |tab, cx| {
                tab.connection_id = Some(saved.id);
                tab.connect(options, window, cx);
                if run {
                    tab.run(window, cx);
                }
                tab.focus_editor(window, cx);
            });
        });
    }

    pub fn pick_database(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.target.shown = Shown::default();
        cx.notify();
        let Some(tab) = self.active_tab().cloned() else { return };
        let keeps_session = tab.read(cx).engine().use_database(&name).is_some() && !tab.read(cx).is_running();
        let switch = move |window: &mut Window, cx: &mut App| {
            tab.update(cx, |tab, cx| {
                tab.switch_database(&name, window, cx);
                tab.focus_editor(window, cx);
            });
        };
        if keeps_session {
            return switch(window, cx);
        }
        self.unless_busy(window, cx, move |_, window, cx| switch(window, cx));
    }

    /// Asks first when the active tab would lose work with its session.
    fn unless_busy(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let (busy, edits) = self.active_tab().map_or((false, false), |t| {
            let t = t.read(cx);
            (t.transaction || t.is_running(), t.has_edits(cx))
        });
        let message = match (busy, edits) {
            (true, _) => "A query is running or a transaction is open. Switching cancels it and rolls it back.",
            (false, true) => "Changed cells have not been saved. They cannot be saved on another connection.",
            (false, false) => return action(self, window, cx),
        };
        let this = cx.weak_entity();
        confirm("Switch the connection?", message.into(), "Switch", window, cx, move |window, cx| {
            let _ = this.update(cx, |this, cx| action(this, window, cx));
        });
    }

    /// Brings the lists in line with the active tab. Called while drawing, so changes are deferred.
    fn sync_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut now = Shown { connections: self.connections.clone(), ..Default::default() };
        if let Some(tab) = self.active_tab().cloned() {
            let tab = tab.read(cx);
            (now.connection, now.database) = (tab.connection_id, tab.database.clone());
            now.isolation = Some((tab.engine(), tab.isolation()));
            // Loading the names opens a connection, which a tab that is offline has not asked for.
            let catalog = tab.completion.borrow().catalog.clone().filter(|_| tab.link == Link::Online);
            let databases = catalog.map(|c| c.update(cx, |c, cx| c.databases(cx)));
            now.databases = databases.and_then(|load| load.peek().and_then(|names| names.as_ref().ok().cloned()));
        }
        if now == self.target.shown {
            return;
        }
        self.target.shown = now.clone();
        cx.defer_in(window, move |this, window, cx| {
            let mut connections: Vec<_> = now.connections.iter().map(|c| Choice::connection(c, cx)).collect();
            connections.push(Choice { value: NEW_CONNECTION, title: "New connection…".into(), engine: None, color: None });
            this.target.connection.update(cx, |list, cx| {
                list.set_items(SearchableVec::new(connections), window, cx);
                // Forgotten connections are not in the list.
                list.set_selected_value(&now.connection.unwrap_or(-1), window, cx);
            });
            let mut names = now.databases.as_deref().cloned().unwrap_or_default();
            if !now.database.is_empty() && !names.contains(&now.database) {
                names.insert(0, now.database.clone());
            }
            let names: Vec<_> = names.into_iter().map(Choice::name).collect();
            this.target.database.update(cx, |list, cx| {
                list.set_items(SearchableVec::new(names), window, cx);
                list.set_selected_value(&now.database, window, cx);
            });
            if let Some((engine, level)) = now.isolation {
                let levels: Vec<_> = Isolation::of(engine).iter().map(|level| Choice::isolation(*level, engine)).collect();
                this.target.isolation.update(cx, |list, cx| {
                    list.set_items(SearchableVec::new(levels), window, cx);
                    list.set_selected_value(&level, window, cx);
                });
            }
        });
    }

    pub fn render_target(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        self.sync_target(window, cx);
        let tab = self.active_tab().map(|t| t.read(cx));
        let connecting = tab.is_some_and(|t| t.link == Link::Connecting);
        let schemas = tab.is_some_and(|t| t.engine().schema_is_database());
        let connected = tab.is_some_and(|t| t.options.is_some());
        // A transaction keeps the level it began with.
        let is_free = tab.is_some_and(|t| !t.transaction && !t.is_running());
        let color = tab.and_then(|t| self.connection_of(t)).and_then(|c| palette::tag(c.color, cx));
        h_flex()
            .flex_shrink_0()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(color.unwrap_or(cx.theme().border))
            .when_some(color, |bar, color| bar.bg(color.opacity(0.14)))
            .child(
                div().debug_selector(|| "target-connection".into()).w(px(420.)).min_w(px(160.)).child(
                    Select::new(&self.target.connection)
                        .id("target-connection")
                        .small()
                        .placeholder("Choose a connection")
                        .search_placeholder("Search connections"),
                ),
            )
            .child(
                div().debug_selector(|| "target-database".into()).w(px(220.)).min_w(px(120.)).child(
                    Select::new(&self.target.database)
                        .id("target-database")
                        .small()
                        .disabled(!connected)
                        .placeholder(if schemas { "Schema" } else { "Database" })
                        .search_placeholder(if schemas { "Search schemas" } else { "Search databases" }),
                ),
            )
            .when(connected, |bar| {
                bar.child(
                    div()
                        .debug_selector(|| "target-isolation".into())
                        .w(px(220.))
                        .min_w(px(120.))
                        .child(Select::new(&self.target.isolation).id("target-isolation").small().disabled(!is_free)),
                )
            })
            .when(connecting, |this| {
                this.child(Spinner::new().small())
                    .child(div().text_sm().text_color(cx.theme().muted_foreground).child("Connecting…"))
            })
            .child(div().flex_1())
            .child(
                Button::new("split")
                    .ghost()
                    .small()
                    .icon(LucideIcon::Columns2)
                    .selected(self.other.is_some())
                    .tooltip(if self.other.is_some() { "One query (Ctrl+Alt+N)" } else { "Two queries side by side (Ctrl+Alt+N)" })
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_split(window, cx))),
            )
    }
}
