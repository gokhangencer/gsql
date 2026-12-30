//! Compares the schemas of two connections side by side. It only reads.

use std::{collections::BTreeSet, rc::Rc};

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Editor, EditorState, Input, InputEvent, InputState},
    resizable::{resizable_panel, v_resizable},
    scroll::ScrollableElement as _,
    searchable_list::SearchableVec,
    select::{Select, SelectEvent, SelectState},
    tab::{Tab, TabBar},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as LucideIcon;

use super::{
    connect::saved_options,
    explorer::{folder_icon, folder_of},
    target::Choice,
    tree::{self, RowState, Step},
};
use crate::{
    db::{
        catalog::Catalog,
        compare::{Cell, Comparison, Line, Pair, Section, Status, Verdict},
        structure::Structure,
        sync::Side as Change,
    },
    store::SavedConnection,
};

pub enum CompareEvent {
    /// Back to the query. The comparison stays.
    Leave,
    /// The password of the connection is not stored.
    Connect(SavedConnection),
    /// Puts a script into a new tab, connected to the database that it changes.
    Script(SavedConnection, String),
}

/// What the list shows, with the number of objects in the label.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum View {
    Differences,
    Only(Status),
}

const VIEWS: [(View, &str); 6] = [
    (View::Differences, "Differences"),
    (View::Only(Status::Different), "Changed"),
    (View::Only(Status::OnlyLeft), "Only left"),
    (View::Only(Status::OnlyRight), "Only right"),
    (View::Only(Status::Same), "Same"),
    (View::Only(Status::NotCompared), "Not compared"),
];

impl View {
    fn shows(self, status: Status) -> bool {
        match self {
            View::Differences => matches!(status, Status::Different | Status::OnlyLeft | Status::OnlyRight),
            View::Only(only) => status == only,
        }
    }
}

/// Stands for all schemas in the list; no schema has an empty name.
const ALL_SCHEMAS: &str = "";
const LINE_HEIGHT: f32 = 22.;
/// The column between the two sides.
const MIDDLE: f32 = 28.;

type Choices<T> = SearchableVec<Choice<T>>;

struct Side {
    connection: Entity<SelectState<Choices<i64>>>,
    database: Entity<SelectState<Choices<String>>>,
    schema: Entity<SelectState<Choices<String>>>,
    picked: Option<Picked>,
    /// Reads the names for the lists.
    loading: Option<Task<()>>,
}

#[derive(Clone)]
struct Picked {
    connection: SavedConnection,
    catalog: Catalog,
    database: Option<String>,
    /// `None` for all of them.
    schema: Option<String>,
}

#[derive(Clone, Copy)]
enum DetailRow {
    Header(Section),
    Line(usize),
}

pub struct CompareView {
    connections: Vec<SavedConnection>,
    /// Left and right.
    sides: [Side; 2],
    comparison: Option<Comparison>,
    view: View,
    filter: Entity<InputState>,
    /// Positions of the visible pairs.
    rows: Rc<Vec<usize>>,
    selected: Option<usize>,
    lines: Rc<Vec<Line>>,
    details: Rc<Vec<DetailRow>>,
    /// Shows the scripts that change either side in place of the lines.
    show_scripts: bool,
    /// What makes the left side like the right one, and the other way round.
    scripts: [String; 2],
    editors: [Entity<EditorState>; 2],
    /// The editors have the scripts of another object.
    stale: bool,
    /// How far the lines are moved to the left, and the longest one in characters.
    shift: Pixels,
    widest: usize,
    running: Option<Task<()>>,
    error: Option<SharedString>,
    scroll: UniformListScrollHandle,
    details_scroll: UniformListScrollHandle,
    pub focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<CompareEvent> for CompareView {}

impl CompareView {
    pub fn new(connections: Vec<SavedConnection>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        let sides = [0, 1].map(|_| {
            let database = cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true));
            let schema = cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true));
            let connection = cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true));
            // The sides can be swapped, so a list is looked up when something is chosen in it.
            subscriptions.push(cx.subscribe_in(&connection, window, |this, list, event: &SelectEvent<Choices<i64>>, window, cx| {
                let SelectEvent::Confirm(Some(id)) = event else { return };
                if let Some(ix) = this.sides.iter().position(|s| s.connection == *list) {
                    this.pick_connection(ix, *id, None, window, cx);
                }
            }));
            subscriptions.push(cx.subscribe_in(&database, window, |this, list, event: &SelectEvent<Choices<String>>, window, cx| {
                let SelectEvent::Confirm(Some(name)) = event else { return };
                if let Some(ix) = this.sides.iter().position(|s| s.database == *list) {
                    this.pick_database(ix, name.clone(), window, cx);
                }
            }));
            subscriptions.push(cx.subscribe_in(&schema, window, |this, list, event: &SelectEvent<Choices<String>>, _, cx| {
                let SelectEvent::Confirm(Some(name)) = event else { return };
                if let Some(ix) = this.sides.iter().position(|s| s.schema == *list) {
                    this.pick_schema(ix, name, cx);
                }
            }));
            Side { connection, database, schema, picked: None, loading: None }
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter objects"));
        subscriptions.push(cx.subscribe(&filter, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.rebuild(cx);
            }
        }));
        let mut this = Self {
            connections: Vec::new(),
            sides,
            comparison: None,
            view: View::Differences,
            filter,
            rows: Rc::default(),
            selected: None,
            lines: Rc::default(),
            details: Rc::default(),
            show_scripts: false,
            scripts: Default::default(),
            editors: [0, 1].map(|_| cx.new(|cx| EditorState::new(window, cx).language("sql").soft_wrap(false))),
            stale: false,
            shift: px(0.),
            widest: 0,
            running: None,
            error: None,
            scroll: UniformListScrollHandle::new(),
            details_scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        this.set_connections(connections, window, cx);
        this
    }

    pub fn set_connections(&mut self, connections: Vec<SavedConnection>, window: &mut Window, cx: &mut Context<Self>) {
        if self.connections == connections && !connections.is_empty() {
            return;
        }
        self.connections = connections;
        for side in &self.sides {
            let choices: Vec<_> = self.connections.iter().map(|c| Choice::connection(c, cx)).collect();
            let picked = side.picked.as_ref().map(|p| p.connection.id);
            side.connection.update(cx, |list, cx| {
                list.set_items(SearchableVec::new(choices), window, cx);
                if let Some(id) = picked {
                    list.set_selected_value(&id, window, cx);
                }
            });
        }
        cx.notify();
    }

    /// Whether nothing has been chosen on the left yet.
    pub fn is_blank(&self) -> bool {
        self.sides[0].picked.is_none()
    }

    /// The result would no longer fit to what is chosen.
    fn forget(&mut self, cx: &mut Context<Self>) {
        self.running = None;
        self.comparison = None;
        self.error = None;
        self.rebuild(cx);
    }

    fn set_names(
        list: &Entity<SelectState<Choices<String>>>,
        names: Vec<Choice<String>>,
        selected: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An entry that does not exist clears the choice.
        let selected = selected.unwrap_or("\0").to_string();
        list.update(cx, |list, cx| {
            list.set_items(SearchableVec::new(names), window, cx);
            list.set_selected_value(&selected, window, cx);
        });
    }

    /// `database` is chosen as soon as the names are known; without it the one of the connection.
    pub fn pick_connection(&mut self, ix: usize, id: i64, database: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.forget(cx);
        let Some(connection) = self.connections.iter().find(|c| c.id == id).cloned() else { return };
        let side = &mut self.sides[ix];
        (side.picked, side.loading) = (None, None);
        for list in [side.database.clone(), side.schema.clone()] {
            Self::set_names(&list, Vec::new(), None, window, cx);
        }
        let Some(options) = saved_options(&connection) else {
            cx.emit(CompareEvent::Connect(connection));
            return;
        };
        let catalog = Catalog::new(options);
        let side = &mut self.sides[ix];
        side.connection.update(cx, |list, cx| list.set_selected_value(&id, window, cx));
        side.picked = Some(Picked { connection: connection.clone(), catalog: catalog.clone(), database: None, schema: None });
        side.loading = Some(cx.spawn_in(window, async move |this, cx| {
            let names = catalog.databases().await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.sides[ix].loading = None;
                cx.notify();
                let names = match names {
                    Ok(names) => names,
                    Err(e) => return this.error = Some(format!("{}: {e}", connection.title()).into()),
                };
                let wanted = database.or(Some(connection.database.clone()).filter(|d| !d.is_empty()));
                // The current schema of Oracle comes first.
                let first = names.first().filter(|_| connection.engine == crate::db::Engine::Oracle).cloned();
                let wanted = wanted.and_then(|w| names.iter().find(|n| n.eq_ignore_ascii_case(&w)).cloned()).or(first);
                let choices = names.into_iter().map(Choice::name).collect();
                Self::set_names(&this.sides[ix].database.clone(), choices, wanted.as_deref(), window, cx);
                if let Some(database) = wanted {
                    this.pick_database(ix, database, window, cx);
                }
            });
        }));
    }

    fn pick_database(&mut self, ix: usize, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.forget(cx);
        let side = &mut self.sides[ix];
        let Some(picked) = &mut side.picked else { return };
        (picked.database, picked.schema) = (Some(name.clone()), None);
        let catalog = picked.catalog.clone();
        let list = side.schema.clone();
        Self::set_names(&list, Vec::new(), None, window, cx);
        if catalog.engine.schema_is_database() {
            return;
        }
        Self::set_names(&list, vec![Choice::all_schemas()], Some(ALL_SCHEMAS), window, cx);
        self.sides[ix].loading = Some(cx.spawn_in(window, async move |this, cx| {
            let objects = catalog.objects(&name).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.sides[ix].loading = None;
                cx.notify();
                match objects {
                    Ok(objects) => {
                        let schemas: BTreeSet<String> =
                            objects.iter().filter(|o| !o.system).map(|o| o.schema.to_string()).collect();
                        let choices = std::iter::once(Choice::all_schemas()).chain(schemas.into_iter().map(Choice::name));
                        let schema = this.sides[ix].picked.as_ref().and_then(|p| p.schema.clone()).unwrap_or_default();
                        Self::set_names(&this.sides[ix].schema.clone(), choices.collect(), Some(&schema), window, cx);
                    }
                    Err(e) => this.error = Some(format!("{name}: {e}").into()),
                }
            });
        }));
    }

    fn pick_schema(&mut self, ix: usize, name: &str, cx: &mut Context<Self>) {
        if let Some(picked) = &mut self.sides[ix].picked {
            picked.schema = (name != ALL_SCHEMAS).then(|| name.to_string());
        }
        self.forget(cx);
    }

    pub fn swap(&mut self, cx: &mut Context<Self>) {
        // What is being read belongs to the side it was started for.
        if self.is_busy() {
            return;
        }
        self.sides.swap(0, 1);
        if let Some(Comparison { left, right, .. }) = self.comparison.take() {
            self.comparison = Some(Comparison::new(right, left));
        }
        self.rebuild(cx);
    }

    fn is_busy(&self) -> bool {
        self.running.is_some() || self.sides.iter().any(|s| s.loading.is_some())
    }

    fn is_ready(&self) -> bool {
        self.sides.iter().all(|s| s.picked.as_ref().is_some_and(|p| p.database.is_some()))
    }

    pub fn compare(&mut self, cx: &mut Context<Self>) {
        let [Some(left), Some(right)] = self.sides.each_ref().map(|s| s.picked.clone()) else { return };
        if self.running.is_some() || !self.is_ready() {
            return;
        }
        self.forget(cx);
        self.running = Some(cx.spawn(async move |this, cx| {
            let read = async |side: &Picked| -> Result<Structure, String> {
                let database = side.database.clone().unwrap_or_default();
                let read = side.catalog.structure(&database, side.schema.as_deref()).await;
                read.map_err(|e| format!("{} · {database}: {e}", side.connection.title()))
            };
            let result = match futures::join!(read(&left), read(&right)) {
                (Ok(left), Ok(right)) => Ok(cx.background_spawn(async move { Comparison::new(left, right) }).await),
                (Err(e), _) | (_, Err(e)) => Err(e),
            };
            let _ = this.update(cx, |this, cx| {
                this.running = None;
                match result {
                    Ok(comparison) => this.comparison = Some(comparison),
                    Err(e) => this.error = Some(e.into()),
                }
                this.rebuild(cx);
            });
        }));
        cx.notify();
    }

    pub fn set_view(&mut self, view: View, cx: &mut Context<Self>) {
        self.view = view;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.rebuild(cx);
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let filter = self.filter.read(cx).value().trim().to_lowercase();
        let rows: Vec<usize> = self.comparison.iter().flat_map(|c| {
            c.pairs.iter().enumerate().filter(|(_, p)| {
                self.view.shows(p.status) && (filter.is_empty() || c.object(p).name.to_lowercase().contains(&filter))
            })
        }).map(|(ix, _)| ix).collect();
        self.rows = Rc::new(rows);
        let selected = self.selected.filter(|ix| self.rows.contains(ix)).or(self.rows.first().copied());
        self.select(selected, cx);
    }

    fn select(&mut self, pair: Option<usize>, cx: &mut Context<Self>) {
        self.selected = pair;
        let lines = self.comparison.as_ref().zip(pair).map(|(c, ix)| c.lines(&c.pairs[ix])).unwrap_or_default();
        let mut details = Vec::new();
        for (ix, line) in lines.iter().enumerate() {
            if line.section != Section::Source && (ix == 0 || lines[ix - 1].section != line.section) {
                details.push(DetailRow::Header(line.section));
            }
            details.push(DetailRow::Line(ix));
        }
        let length = |cells: &[Cell]| cells.iter().map(|c| c.text.chars().count() + 2).sum::<usize>();
        self.widest = lines.iter().map(|l| length(&l.left).max(length(&l.right))).max().unwrap_or(0);
        (self.lines, self.details, self.shift) = (Rc::new(lines), Rc::new(details), px(0.));
        let pair = self.comparison.as_ref().zip(pair).map(|(c, ix)| (c, &c.pairs[ix]));
        self.scripts = [Change::Left, Change::Right].map(|side| pair.map(|(c, p)| c.script(p, side)).unwrap_or_default());
        self.stale = true;
        // The first difference may be far down.
        let first = self.details.iter().position(|row| matches!(row, DetailRow::Line(ix) if self.lines[*ix].verdict.is_difference()));
        self.details_scroll.scroll_to_item(first.unwrap_or(0).saturating_sub(3), ScrollStrategy::Top);
        cx.notify();
    }

    pub fn set_show_scripts(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_scripts = show;
        cx.notify();
    }

    /// For the tab: which databases these are.
    pub fn title(&self) -> SharedString {
        match self.sides.each_ref().map(|s| s.picked.as_ref().and_then(|p| p.database.clone())) {
            [Some(left), Some(right)] => format!("{left} ↔ {right}").into(),
            _ => "Compare".into(),
        }
    }

    pub fn is_comparing(&self) -> bool {
        self.running.is_some()
    }

    fn open_script(&self, ix: usize, cx: &mut Context<Self>) {
        let Some(picked) = &self.sides[ix].picked else { return };
        let mut connection = picked.connection.clone();
        connection.database = picked.database.clone().unwrap_or_default();
        cx.emit(CompareEvent::Script(connection, self.scripts[ix].clone()));
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let selected = self.selected.and_then(|pair| self.rows.iter().position(|ix| *ix == pair));
        let row = |_| RowState { depth: 0, expandable: false, open: false };
        let Some(step) = tree::step(&event.keystroke, selected, self.rows.len(), tree::page(&self.scroll), row) else { return };
        cx.stop_propagation();
        match step {
            Step::Select(ix) => {
                tree::reveal(&self.scroll, ix);
                self.select(Some(self.rows[ix]), cx);
            }
            Step::Leave => cx.emit(CompareEvent::Leave),
            Step::Toggle(_) | Step::Activate(_) => {}
        }
    }

    fn color(verdict: Verdict, cx: &App) -> Option<Hsla> {
        match verdict {
            Verdict::Same | Verdict::Approximate => None,
            Verdict::Different => Some(cx.theme().warning),
            Verdict::OnlyLeft => Some(cx.theme().danger),
            Verdict::OnlyRight => Some(cx.theme().success),
        }
    }

    fn mark(verdict: Verdict) -> &'static str {
        match verdict {
            Verdict::Same => "",
            Verdict::Approximate => "≈",
            Verdict::Different => "≠",
            Verdict::OnlyLeft => "−",
            Verdict::OnlyRight => "+",
        }
    }

    fn middle(verdict: Verdict, cx: &App) -> Div {
        let color = Self::color(verdict, cx).unwrap_or(cx.theme().muted_foreground);
        div().w(px(MIDDLE)).flex_shrink_0().text_center().font_weight(FontWeight::BOLD).text_color(color).child(Self::mark(verdict))
    }

    fn render_row(&self, ix: usize, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let Some((comparison, pair_ix)) = self.comparison.as_ref().zip(self.rows.get(ix).copied()) else {
            return div().into_any_element();
        };
        let pair: &Pair = &comparison.pairs[pair_ix];
        let theme = cx.theme();
        let hover = theme.list_hover;
        let highlight = if focused { theme.selection } else { hover };
        let icon = folder_icon(folder_of(comparison.object(pair).kind));
        let verdict = match pair.status {
            Status::Same => Verdict::Same,
            Status::NotCompared => Verdict::Approximate,
            Status::Different => Verdict::Different,
            Status::OnlyLeft => Verdict::OnlyLeft,
            Status::OnlyRight => Verdict::OnlyRight,
        };
        let side = |structure: &Structure, object: Option<usize>| {
            let name = object.map(|ix| {
                let o = &structure.objects[ix];
                if structure.schema.is_some() { o.name.clone() } else { format!("{}.{}", o.schema, o.name) }
            });
            h_flex().flex_1().min_w_0().px_3().gap_2().when_some(name, |half, name| {
                half.child(div().flex_shrink_0().text_color(theme.muted_foreground).child(icon.clone()))
                    .child(div().min_w_0().truncate().child(name))
            })
        };
        h_flex()
            .id(("compared", ix))
            .debug_selector(|| format!("compared-{ix}"))
            .w_full()
            .h(px(tree::ROW_HEIGHT))
            .text_sm()
            .map(|row| if self.selected == Some(pair_ix) { row.bg(highlight) } else { row.hover(move |s| s.bg(hover)) })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.focus.focus(window, cx);
                this.select(Some(pair_ix), cx);
            }))
            .child(side(&comparison.left, pair.left))
            .child(Self::middle(verdict, cx))
            .child(side(&comparison.right, pair.right))
            .into_any_element()
    }

    fn render_cells(cells: &[Cell], line: &Line, shift: Pixels, cx: &App) -> Div {
        let whole = Self::color(line.verdict, cx).filter(|_| line.left.is_empty() || line.right.is_empty() || line.section == Section::Source);
        let is_list = cells.len() > 1;
        let muted = cx.theme().muted_foreground;
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .px_3()
            .when_some(whole.filter(|_| !cells.is_empty()), |half, color| half.bg(color.opacity(0.14)))
            .child(h_flex().ml(-shift).gap_2().whitespace_nowrap().children(cells.iter().enumerate().filter(|(ix, c)| *ix == 0 || !c.text.is_empty()).map(
                |(ix, cell)| {
                    let color = Self::color(cell.verdict, cx);
                    div()
                        .flex_shrink_0()
                        // Names stand below each other.
                        .when(is_list && ix == 0, |d| d.min_w(px(150.)))
                        .when(is_list && ix > 0 && color.is_none(), |d| d.text_color(muted))
                        .when_some(color, |d, color| d.px_1().rounded(px(3.)).bg(color.opacity(0.3)))
                        .child(cell.text.clone())
                },
            )))
    }

    fn render_detail(&self, ix: usize, cx: &App) -> AnyElement {
        let row = h_flex().id(("detail", ix)).w_full().h(px(LINE_HEIGHT));
        match self.details.get(ix) {
            Some(DetailRow::Header(section)) => {
                let title = match section {
                    Section::Columns => "Columns",
                    Section::Indexes => "Keys and indexes",
                    Section::ForeignKeys => "Foreign keys",
                    Section::Checks => "Checks",
                    Section::Triggers => "Triggers",
                    Section::Source => "Source",
                };
                row.px_3()
                    .bg(cx.theme().table_even)
                    .text_color(cx.theme().muted_foreground)
                    .font_family(cx.theme().font_family.clone())
                    .child(title)
                    .into_any_element()
            }
            Some(DetailRow::Line(ix)) => {
                let line = &self.lines[*ix];
                row.child(Self::render_cells(&line.left, line, self.shift, cx))
                    .child(Self::middle(line.verdict, cx))
                    .child(Self::render_cells(&line.right, line, self.shift, cx))
                    .into_any_element()
            }
            None => row.into_any_element(),
        }
    }

    /// The script for the database on this side, under a line that says what it does.
    fn render_script(&self, ix: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let names = [0, 1].map(|ix: usize| {
            let picked = self.sides[ix].picked.as_ref();
            let database = picked.and_then(|p| p.database.clone()).unwrap_or_default();
            picked.and_then(|p| p.schema.clone()).map_or(database.clone(), |schema| format!("{database}.{schema}"))
        });
        let script = &self.scripts[ix];
        let copied = script.clone();
        let muted = cx.theme().muted_foreground;
        let head = h_flex()
            .flex_shrink_0()
            .h(px(32.))
            .px_3()
            .gap_1()
            .text_sm()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(div().flex_1().min_w_0().truncate().child(format!("Changes {} to match {}", names[ix], names[1 - ix])))
            .when(!script.is_empty(), |head| {
                head.child(
                    Button::new(("copy-script", ix)).ghost().small().icon(LucideIcon::Copy).tooltip("Copy").on_click(
                        move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copied.clone())),
                    ),
                )
                .child(
                    div().debug_selector(move || format!("open-script-{ix}")).child(
                        Button::new(("open-script", ix))
                            .ghost()
                            .small()
                            .icon(LucideIcon::SquareArrowOutUpRight)
                            .label("Open in Tab")
                            .tooltip("Opens it in a new query on this database. Nothing runs by itself.")
                            .on_click(cx.listener(move |this, _, _, cx| this.open_script(ix, cx))),
                    ),
                )
            });
        let body = match script.is_empty() {
            true => div().p_3().text_sm().text_color(muted).child("Nothing to change.").into_any_element(),
            false => Editor::new(&self.editors[ix])
                .readonly(true)
                .bordered(false)
                .appearance(false)
                .h(relative(1.))
                .into_any_element(),
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .when(ix == 1, |half| half.border_l_1().border_color(cx.theme().border))
            .child(head)
            .child(div().flex_1().min_h_0().child(body))
    }

    fn render_side(&self, ix: usize) -> impl IntoElement {
        let side = &self.sides[ix];
        let engine = side.picked.as_ref().map(|p| p.catalog.engine);
        let schemas = engine.is_some_and(|e| e.schema_is_database());
        let name = |list: &'static str| -> SharedString { format!("{}-{list}", ["left", "right"][ix]).into() };
        let slot = |list| div().min_w_0().debug_selector(move || name(list).to_string());
        h_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .child(
                slot("connection").flex_1().child(
                    Select::new(&side.connection)
                        .id(name("connection"))
                        .small()
                        .placeholder(["Left connection", "Right connection"][ix])
                        .search_placeholder("Search connections"),
                ),
            )
            .child(
                slot("database").flex_1().child(
                    Select::new(&side.database)
                        .id(name("database"))
                        .small()
                        .disabled(side.picked.is_none())
                        .placeholder(if side.loading.is_some() { "Loading…" } else if schemas { "Schema" } else { "Database" })
                        .search_placeholder("Search"),
                ),
            )
            .when(engine.is_some() && !schemas, |half| {
                half.child(
                    slot("schema").w(px(130.)).flex_shrink_0().child(
                        Select::new(&side.schema)
                            .id(name("schema"))
                            .small()
                            .disabled(side.picked.as_ref().is_none_or(|p| p.database.is_none()))
                            .placeholder("Schema")
                            .search_placeholder("Search schemas"),
                    ),
                )
            })
    }

    fn render_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let count = |view: View| {
            self.comparison.iter().flat_map(|c| &c.pairs).filter(|p| view.shows(p.status)).count()
        };
        let views: Vec<_> = VIEWS.into_iter().filter(|(view, _)| *view != View::Only(Status::NotCompared) || count(*view) > 0).collect();
        let selected = views.iter().position(|(view, _)| *view == self.view).unwrap_or(0);
        let labels: Vec<_> = views.iter().map(|(view, title)| format!("{title} {}", count(*view))).collect();
        h_flex()
            .px_3()
            .pb_2()
            .gap_2()
            .child(
                TabBar::new("compare-views")
                    .segmented()
                    .small()
                    .selected_index(selected)
                    .children(labels.into_iter().map(|label| Tab::new().label(label)))
                    .on_click(cx.listener(move |this, ix: &usize, _, cx| this.set_view(views[*ix].0, cx))),
            )
            .child(div().flex_1())
            .child(div().w(px(220.)).child(Input::new(&self.filter).small().cleanable(true).prefix(LucideIcon::ListFilter)))
    }

    /// What is shown where there are no objects.
    fn notice(&self) -> Option<(SharedString, bool)> {
        if let Some(error) = &self.error {
            return Some((error.clone(), true));
        }
        if self.running.is_some() {
            return Some(("Reading both databases…".into(), false));
        }
        let Some(comparison) = &self.comparison else {
            let text = match self.is_ready() {
                true => "Press Compare (F5). Both databases are only read.",
                false => "Choose a connection and a database on both sides. They can be of different kinds, such as Oracle and SQL Server.",
            };
            return Some((text.into(), false));
        };
        if !self.rows.is_empty() {
            return None;
        }
        let text = if comparison.pairs.is_empty() {
            "Both sides are empty."
        } else if comparison.pairs.iter().any(|p| self.view.shows(p.status)) {
            "No object matches the filter."
        } else if self.view == View::Differences {
            "No differences."
        } else {
            "None."
        };
        Some((text.into(), false))
    }

    #[cfg(test)]
    pub fn listed(&self) -> Vec<(String, Status)> {
        let c = self.comparison.as_ref();
        c.iter().flat_map(|c| self.rows.iter().map(|ix| (c.object(&c.pairs[*ix]).name.clone(), c.pairs[*ix].status))).collect()
    }

    #[cfg(test)]
    pub fn changed_lines(&self) -> usize {
        self.lines.iter().filter(|l| l.verdict.is_difference()).count()
    }

    #[cfg(test)]
    pub fn is_idle_and_ready(&self) -> bool {
        self.is_ready() && !self.is_busy()
    }

    #[cfg(test)]
    pub fn shown_scripts(&self, cx: &App) -> [String; 2] {
        self.editors.each_ref().map(|e| e.read(cx).value().to_string())
    }

    #[cfg(test)]
    pub fn problem(&self) -> Option<SharedString> {
        self.error.clone()
    }
}

impl Render for CompareView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.show_scripts && std::mem::take(&mut self.stale) {
            cx.defer_in(window, |this, window, cx| {
                for (editor, script) in this.editors.clone().into_iter().zip(this.scripts.clone()) {
                    editor.update(cx, |editor, cx| editor.set_value(script, window, cx));
                }
            });
        }
        let (border, danger, muted) = (cx.theme().border, cx.theme().danger, cx.theme().muted_foreground);
        let button = |id, icon, tip| Button::new(id).ghost().small().icon(icon).tooltip(tip);
        let legend = "≠ different   − only on the left   + only on the right   ≈ as close as the other kind of database gets, or not compared";
        let head = h_flex()
            .px_3()
            .py_2()
            .gap_2()
            .child(self.render_side(0))
            .child(
                button("swap-sides", LucideIcon::ArrowLeftRight, "Swap the sides")
                    .disabled(self.is_busy())
                    .on_click(cx.listener(|this, _, _, cx| this.swap(cx))),
            )
            .child(self.render_side(1))
            .child(
                div().debug_selector(|| "compare".into()).child(
                    Button::new("compare")
                        .primary()
                        .small()
                        .label("Compare")
                        .tooltip("F5")
                        .loading(self.running.is_some())
                        .disabled(!self.is_ready())
                        .on_click(cx.listener(|this, _, _, cx| this.compare(cx))),
                ),
            )
            .child(
                div()
                    .id("compare-legend")
                    .text_color(muted)
                    .child(LucideIcon::Info)
                    .tooltip(move |window, cx| Tooltip::new(legend).build(window, cx)),
            );
        let body = match self.notice() {
            Some((text, is_error)) => div()
                .p_4()
                .text_color(if is_error { danger } else { muted })
                .child(text)
                .into_any_element(),
            None => {
                let list = uniform_list(
                    "compared",
                    self.rows.len(),
                    cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                        let focused = this.focus.is_focused(window);
                        range.map(|ix| this.render_row(ix, focused, cx)).collect::<Vec<_>>()
                    }),
                );
                let details = uniform_list(
                    "compared-details",
                    self.details.len(),
                    cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                        range.map(|ix| this.render_detail(ix, cx)).collect::<Vec<_>>()
                    }),
                );
                let tabs = h_flex().flex_shrink_0().px_3().py_1().border_b_1().border_color(border).child(
                    TabBar::new("compare-details")
                        .segmented()
                        .small()
                        .selected_index(usize::from(self.show_scripts))
                        .child(Tab::new().label("Differences").debug_selector(|| "show-lines".into()))
                        .child(Tab::new().label("Change Script").debug_selector(|| "show-scripts".into()))
                        .on_click(cx.listener(|this, ix: &usize, _, cx| this.set_show_scripts(*ix == 1, cx))),
                );
                v_resizable("compare-split")
                    .child(
                        resizable_panel().child(
                            div()
                                .relative()
                                .size_full()
                                .track_focus(&self.focus)
                                .on_key_down(cx.listener(|this, event, _, cx| this.on_key(event, cx)))
                                .vertical_scrollbar(&self.scroll)
                                .child(list.track_scroll(&self.scroll).size_full()),
                        ),
                    )
                    .child(
                        resizable_panel().child(v_flex().size_full().child(tabs).child(match self.show_scripts {
                            true => h_flex()
                                .flex_1()
                                .min_h_0()
                                .items_stretch()
                                .child(self.render_script(0, cx))
                                .child(self.render_script(1, cx))
                                .into_any_element(),
                            false => div()
                                .relative()
                                .flex_1()
                                .min_h_0()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_size(cx.theme().mono_font_size)
                                .vertical_scrollbar(&self.details_scroll)
                                // Both sides move together, which a list that scrolls sideways could not do.
                                .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                                    let delta = event.delta.pixel_delta(px(LINE_HEIGHT));
                                    let sideways = if event.modifiers.shift && delta.x == px(0.) { delta.y } else { delta.x };
                                    let widest = px(this.widest as f32 * 8.);
                                    let shift = (this.shift - sideways).min(widest - px(200.)).max(px(0.));
                                    if shift != this.shift {
                                        this.shift = shift;
                                        cx.notify();
                                    }
                                }))
                                .child(details.track_scroll(&self.details_scroll).size_full())
                                .into_any_element(),
                        })),
                    )
                    .into_any_element()
            }
        };
        v_flex()
            .size_full()
            // Without the list, which has the keyboard otherwise, the shortcuts still have to work.
            .when(self.notice().is_some(), |view| view.track_focus(&self.focus))
            .child(head)
            .when(self.comparison.is_some(), |view| view.child(self.render_bar(cx)))
            .child(div().flex_1().min_h_0().border_t_1().border_color(border).child(body))
    }
}
