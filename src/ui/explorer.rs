//! Object explorer: servers, databases, their objects and columns.

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    spinner::Spinner,
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit_assets::IconName as LucideIcon;

use super::{
    catalog::{Load, ServerCatalog},
    connect::saved_options,
    engine_icon::engine_icon,
    palette,
    tree::{self, RowState, Step},
};
use crate::{
    complete,
    db::{ConnectOptions, Engine, catalog::{DbObject, ObjectKind}},
    store::SavedConnection,
};

pub enum ExplorerEvent {
    AddConnection,
    /// Also sent when the stored password is missing.
    EditConnection(SavedConnection),
    ForgetConnection(SavedConnection),
    /// Opens a tab on the connection, optionally with a script that runs at once.
    Query { connection: SavedConnection, database: Option<String>, sql: String, run: bool },
    InsertText(String),
    Problem(String),
    /// The keyboard goes back to the editor.
    Leave,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Folder {
    Tables,
    Views,
    Procedures,
    Functions,
    Packages,
    Synonyms,
}

const FOLDERS: [(Folder, &str); 6] = [
    (Folder::Tables, "Tables"),
    (Folder::Views, "Views"),
    (Folder::Procedures, "Procedures"),
    (Folder::Functions, "Functions"),
    (Folder::Packages, "Packages"),
    (Folder::Synonyms, "Synonyms"),
];

fn folder_of(kind: ObjectKind) -> Folder {
    match kind {
        ObjectKind::Table => Folder::Tables,
        ObjectKind::View => Folder::Views,
        ObjectKind::Procedure => Folder::Procedures,
        ObjectKind::TableFunction | ObjectKind::ScalarFunction => Folder::Functions,
        ObjectKind::Package => Folder::Packages,
        ObjectKind::Synonym => Folder::Synonyms,
    }
}

/// Identifies a row across reloads. The number is the saved connection's id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Node {
    Server(i64),
    Database(i64, SharedString),
    Folder(i64, SharedString, Folder),
    Object { server: i64, database: SharedString, id: i64, name: SharedString, folder: Folder },
    /// Columns, errors and hints below a row. The text is what gets inserted on double-click.
    Leaf(Rc<Node>, Option<SharedString>),
}

impl Node {
    fn server(&self) -> Option<i64> {
        match self {
            Node::Server(id) | Node::Database(id, _) | Node::Folder(id, ..) => Some(*id),
            Node::Object { server, .. } => Some(*server),
            Node::Leaf(..) => None,
        }
    }
}

#[derive(Clone)]
struct ExplorerRow {
    node: Node,
    depth: usize,
    label: SharedString,
    detail: SharedString,
    icon: Option<LucideIcon>,
    expandable: bool,
    /// Its contents are on their way.
    loading: bool,
}

/// Engine, server in lower case and user.
type Login = (Engine, String, String);

pub struct Explorer {
    scroll: UniformListScrollHandle,
    pub focus: FocusHandle,
    connections: Vec<SavedConnection>,
    catalogs: HashMap<Login, Entity<ServerCatalog>>,
    expanded: HashSet<Node>,
    /// Flattened visible tree. Rebuilt on changes, not on every frame.
    rows: Rc<Vec<ExplorerRow>>,
    selected: Option<Node>,
    /// Connections that a query tab is opening.
    connecting: HashSet<i64>,
    pub filter: Entity<InputState>,
    subscriptions: Vec<Subscription>,
}

impl EventEmitter<ExplorerEvent> for Explorer {}

impl Explorer {
    pub fn new(connections: Vec<SavedConnection>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter objects"));
        let subscription = cx.subscribe(&filter, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.rebuild(cx);
            }
        });
        let mut this = Self {
            connections,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            catalogs: HashMap::new(),
            expanded: HashSet::new(),
            rows: Rc::default(),
            selected: None,
            connecting: HashSet::new(),
            filter,
            subscriptions: vec![subscription],
        };
        this.rebuild(cx);
        this
    }

    pub fn set_connections(&mut self, connections: Vec<SavedConnection>, cx: &mut Context<Self>) {
        self.connections = connections;
        self.rebuild(cx);
    }

    pub fn set_connecting(&mut self, connecting: HashSet<i64>, cx: &mut Context<Self>) {
        if self.connecting != connecting {
            self.connecting = connecting;
            self.rebuild(cx);
        }
    }

    /// The shared catalog for a login. Connections that differ only in database use the same one.
    pub fn catalog(&mut self, options: &ConnectOptions, cx: &mut Context<Self>) -> Entity<ServerCatalog> {
        let key = (options.engine, options.server.to_lowercase(), options.user().to_string());
        if let Some(catalog) = self.catalogs.get(&key) {
            return catalog.clone();
        }
        let catalog = cx.new(|_| ServerCatalog::new(options.clone()));
        self.subscriptions.push(cx.observe(&catalog, |this, _, cx| this.rebuild(cx)));
        self.catalogs.insert(key, catalog.clone());
        catalog
    }

    /// Drops cached metadata of a login, for example after its password changed.
    pub fn reset_catalog(&mut self, options: &ConnectOptions, cx: &mut Context<Self>) {
        self.catalogs.remove(&(options.engine, options.server.to_lowercase(), options.user().to_string()));
        self.rebuild(cx);
    }

    fn connection(&self, id: i64) -> Option<&SavedConnection> {
        self.connections.iter().find(|c| c.id == id)
    }

    fn catalog_of(&mut self, id: i64, cx: &mut Context<Self>) -> Option<Entity<ServerCatalog>> {
        let saved = self.connection(id)?.clone();
        // Looked up before reading the password store, because this runs on every rebuild.
        let key = (saved.engine, saved.server.to_lowercase(), saved.user.clone());
        if let Some(catalog) = self.catalogs.get(&key) {
            return Some(catalog.clone());
        }
        let options = saved_options(&saved)?;
        Some(self.catalog(&options, cx))
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let filter = self.filter.read(cx).value().trim().to_lowercase();
        let mut rows = Vec::new();
        for c in self.connections.clone() {
            let node = Node::Server(c.id);
            let server = if c.name.is_empty() { "" } else { c.server.as_str() };
            let detail = [server, c.database.as_str(), c.user.as_str()];
            let detail = detail.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
            let open = self.expanded.contains(&node);
            rows.push(ExplorerRow {
                node,
                depth: 0,
                label: c.title().to_string().into(),
                detail: detail.into(),
                icon: Some(LucideIcon::Server),
                expandable: true,
                loading: self.connecting.contains(&c.id),
            });
            if open && let Some(catalog) = self.catalog_of(c.id, cx) {
                self.push_databases(&mut rows, c.id, &catalog, &filter, cx);
            }
        }
        self.rows = Rc::new(rows);
        cx.notify();
    }

    fn push_databases(
        &self,
        rows: &mut Vec<ExplorerRow>,
        server: i64,
        catalog: &Entity<ServerCatalog>,
        filter: &str,
        cx: &mut Context<Self>,
    ) {
        let databases = catalog.update(cx, |c, cx| c.databases(cx));
        let Some(databases) = ready(&databases, rows, 1) else { return };
        for name in databases.iter() {
            let name = SharedString::from(name.clone());
            let node = Node::Database(server, name.clone());
            let open = self.expanded.contains(&node);
            rows.push(branch(node, 1, name.clone(), String::new(), LucideIcon::Database));
            if !open {
                continue;
            }
            let objects = catalog.update(cx, |c, cx| c.objects(&name, cx));
            let Some(objects) = ready(&objects, rows, 2) else { continue };
            if objects.iter().all(|o| o.system) {
                rows.push(hint(rows, 2, "No objects".into()));
            }
            for (folder, title) in FOLDERS {
                let matches = |o: &&DbObject| {
                    !o.system && folder_of(o.kind) == folder && (filter.is_empty() || o.name.to_lowercase().contains(filter))
                };
                let count = objects.iter().filter(matches).count();
                if count == 0 {
                    continue;
                }
                let node = Node::Folder(server, name.clone(), folder);
                let open = self.expanded.contains(&node);
                rows.push(branch(node, 2, title.into(), count.to_string(), LucideIcon::Folder));
                // A filter shows its matches without having to open each folder.
                if !open && (filter.is_empty() || count > 200) {
                    continue;
                }
                for o in objects.iter().filter(matches) {
                    self.push_object(rows, server, &name, folder, o, catalog, cx);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_object(
        &self,
        rows: &mut Vec<ExplorerRow>,
        server: i64,
        database: &SharedString,
        folder: Folder,
        object: &DbObject,
        catalog: &Entity<ServerCatalog>,
        cx: &mut Context<Self>,
    ) {
        let icon = match folder {
            Folder::Tables => LucideIcon::Table,
            Folder::Views => LucideIcon::Eye,
            Folder::Procedures => LucideIcon::ScrollText,
            Folder::Functions => LucideIcon::SquareFunction,
            Folder::Packages => LucideIcon::Package,
            Folder::Synonyms => LucideIcon::Tag,
        };
        let engine = catalog.read(cx).source.engine;
        // Otherwise the schema is already shown above.
        let (name, label) = if engine.schema_is_database() {
            (complete::ident(engine, &object.name), object.name.to_string())
        } else {
            (complete::full_name(engine, object), format!("{}.{}", object.schema, object.name))
        };
        let (name, label) = (SharedString::from(name), SharedString::from(label));
        let node = Node::Object { server, database: database.clone(), id: object.id, name, folder };
        let open = self.expanded.contains(&node);
        rows.push(ExplorerRow {
            expandable: matches!(folder, Folder::Tables | Folder::Views),
            ..branch(node, 3, label, String::new(), icon)
        });
        if !open {
            return;
        }
        let parent = Rc::new(rows.last().expect("the object").node.clone());
        let columns = catalog.update(cx, |c, cx| c.columns(database, object, cx));
        for column in ready(&columns, rows, 4).iter().flat_map(|c| c.iter()) {
            rows.push(ExplorerRow {
                expandable: false,
                ..branch(
                    Node::Leaf(parent.clone(), Some(complete::ident(engine, &column.name).into())),
                    4,
                    column.name.to_string().into(),
                    format!("{}{}", column.ty, if column.nullable { ", null" } else { "" }),
                    if column.primary_key { LucideIcon::KeyRound } else { LucideIcon::Columns3 },
                )
            });
        }
    }

    fn click(&mut self, row: ExplorerRow, double: bool, cx: &mut Context<Self>) {
        self.selected = Some(row.node.clone());
        if double {
            match &row.node {
                Node::Object { name, .. } => cx.emit(ExplorerEvent::InsertText(name.to_string())),
                Node::Leaf(_, Some(name)) => cx.emit(ExplorerEvent::InsertText(name.to_string())),
                _ => {}
            }
        } else if row.expandable && !self.expanded.remove(&row.node) {
            if let Node::Server(id) = row.node
                && self.catalog_of(id, cx).is_none()
            {
                let saved = self.connection(id).cloned();
                return saved.into_iter().for_each(|c| cx.emit(ExplorerEvent::EditConnection(c)));
            }
            self.expanded.insert(row.node);
        }
        self.rebuild(cx);
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let rows = self.rows.clone();
        let selected = rows.iter().position(|r| Some(&r.node) == self.selected.as_ref());
        let step = tree::step(&event.keystroke, selected, rows.len(), tree::page(&self.scroll), |ix| {
            let row = &rows[ix];
            RowState { depth: row.depth, expandable: row.expandable, open: self.expanded.contains(&row.node) }
        });
        let Some(step) = step else { return };
        cx.stop_propagation();
        match step {
            Step::Select(ix) => {
                self.selected = Some(rows[ix].node.clone());
                tree::reveal(&self.scroll, ix);
                cx.notify();
            }
            Step::Toggle(ix) => self.click(rows[ix].clone(), false, cx),
            // The same as a double-click, which does nothing for folders.
            Step::Activate(ix) => {
                let inserts = matches!(rows[ix].node, Node::Object { .. } | Node::Leaf(..));
                self.click(rows[ix].clone(), inserts, cx);
            }
            Step::Leave => cx.emit(ExplorerEvent::Leave),
        }
    }

    fn query(&self, server: i64, database: Option<&SharedString>, sql: String, run: bool, cx: &mut Context<Self>) {
        if let Some(connection) = self.connection(server).cloned() {
            let database = database.map(|d| d.to_string());
            cx.emit(ExplorerEvent::Query { connection, database, sql, run });
        }
    }

    fn open_definition(&mut self, server: i64, database: SharedString, id: i64, cx: &mut Context<Self>) {
        let Some(catalog) = self.catalog_of(server, cx) else { return };
        let (source, objects) = catalog.update(cx, |c, cx| (c.source.clone(), c.objects(&database, cx)));
        cx.spawn(async move |this, cx| {
            let objects = objects.await.unwrap_or_default();
            let definition = match objects.iter().find(|o| o.id == id) {
                Some(object) => source.definition(&database, object).await,
                None => Err("The object no longer exists.".into()),
            };
            let _ = this.update(cx, |this, cx| match definition {
                Ok(Some(sql)) => this.query(server, Some(&database), sql, false, cx),
                Ok(None) => cx.emit(ExplorerEvent::Problem("The definition is encrypted or not visible to you.".into())),
                Err(e) => cx.emit(ExplorerEvent::Problem(e)),
            });
        })
        .detach();
    }

    fn menu(this: WeakEntity<Self>, node: &Node, mut menu: PopupMenu) -> PopupMenu {
        type Action = Rc<dyn Fn(&mut Explorer, &mut Context<Explorer>)>;
        let item = |label: &'static str, action: Action| {
            let this = this.clone();
            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                let _ = this.update(cx, |this, cx| action(this, cx));
            })
        };
        if let Node::Object { server, database, id, name, folder } = node {
            let (server, id) = (*server, *id);
            if matches!(folder, Folder::Tables | Folder::Views | Folder::Synonyms) {
                let (database, name) = (database.clone(), name.clone());
                menu = menu.item(item(
                    "Select Top 1000 Rows",
                    Rc::new(move |this, cx| {
                        let engine = this.connection(server).map(|c| c.engine).unwrap_or_default();
                        this.query(server, Some(&database), engine.select_top(&name), true, cx)
                    }),
                ));
            }
            if matches!(folder, Folder::Views | Folder::Procedures | Folder::Functions | Folder::Packages) {
                let database = database.clone();
                menu = menu.item(item(
                    "Open Definition",
                    Rc::new(move |this, cx| this.open_definition(server, database.clone(), id, cx)),
                ));
            }
            let name = name.clone();
            menu = menu
                .item(item(
                    "Copy Name",
                    Rc::new(move |_, cx| cx.write_to_clipboard(ClipboardItem::new_string(name.to_string()))),
                ))
                .separator();
        }
        let Some(server) = node.server() else { return menu };
        let database = match node {
            Node::Database(_, db) | Node::Folder(_, db, _) | Node::Object { database: db, .. } => Some(db.clone()),
            _ => None,
        };
        menu = menu.item(item(
            "New Query",
            Rc::new(move |this, cx| this.query(server, database.as_ref(), String::new(), false, cx)),
        ));
        menu = menu.item(item(
            "Refresh",
            Rc::new(move |this, cx| {
                if let Some(catalog) = this.catalog_of(server, cx) {
                    catalog.update(cx, |c, cx| c.refresh(cx));
                }
            }),
        ));
        if let Node::Server(_) = node {
            let event = |make: fn(SavedConnection) -> ExplorerEvent| -> Action {
                Rc::new(move |this, cx| {
                    if let Some(c) = this.connection(server).cloned() {
                        cx.emit(make(c));
                    }
                })
            };
            menu = menu
                .separator()
                .item(item("Edit Connection…", event(ExplorerEvent::EditConnection)))
                .item(item("Forget Connection…", event(ExplorerEvent::ForgetConnection)));
        }
        menu
    }

    fn render_row(&self, ix: usize, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.rows.get(ix).cloned() else { return div().into_any_element() };
        let color = match row.node {
            Node::Server(id) => self.connection(id).and_then(|c| palette::tag(c.color, cx)),
            _ => None,
        };
        let theme = cx.theme();
        let (muted, hover) = (theme.muted_foreground, theme.list_hover);
        let highlight = if focused { theme.selection } else { hover };
        let selected = self.selected.as_ref() == Some(&row.node);
        let chevron = if self.expanded.contains(&row.node) { IconName::ChevronDown } else { IconName::ChevronRight };
        let (this, node, clicked) = (cx.weak_entity(), row.node.clone(), row.clone());
        h_flex()
            .id(("explorer", ix))
            .debug_selector(|| format!("explorer-{ix}"))
            .w_full()
            .h(px(tree::ROW_HEIGHT))
            .pl(px(6. + 14. * row.depth as f32))
            .pr_2()
            .gap_1()
            .text_sm()
            .rounded(px(4.))
            .map(|s| if selected { s.bg(highlight) } else { s.hover(move |s| s.bg(hover)) })
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                this.click(clicked.clone(), event.click_count() == 2, cx)
            }))
            .relative()
            .children(color.map(|color| div().absolute().left_0().top_1().bottom_1().w(px(3.)).rounded_full().bg(color)))
            .child(div().w(px(14.)).flex_shrink_0().text_color(muted).when(row.expandable, |d| d.child(chevron)))
            .children(row.icon.map(|icon| {
                let slot = div().flex_shrink_0().text_color(muted);
                match row.node {
                    _ if row.loading => slot.child(Spinner::new().small()),
                    Node::Server(id) => {
                        slot.child(engine_icon(self.connection(id).map(|c| c.engine).unwrap_or_default()).small())
                    }
                    _ => slot.child(icon),
                }
            }))
            .child(div().truncate().child(row.label.clone()))
            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(muted).child(row.detail.clone()))
            .context_menu(move |menu, _, _| Self::menu(this.clone(), &node, menu))
            .into_any_element()
    }
}

fn branch(node: Node, depth: usize, label: SharedString, detail: String, icon: LucideIcon) -> ExplorerRow {
    ExplorerRow { node, depth, label, detail: detail.into(), icon: Some(icon), expandable: true, loading: false }
}

/// The loaded value. While there is none, the last row, whose contents these are, shows that it is
/// loading or gets a row below it with the error.
fn ready<T: 'static>(load: &Load<T>, rows: &mut Vec<ExplorerRow>, depth: usize) -> Option<Rc<Vec<T>>> {
    match load.peek() {
        Some(Ok(value)) => return Some(value.clone()),
        Some(Err(e)) => rows.push(hint(rows, depth, e.lines().last().unwrap_or("Failed").to_string().into())),
        None => rows.last_mut().into_iter().for_each(|row| row.loading = true),
    }
    None
}

/// A line of text below the last row.
fn hint(rows: &[ExplorerRow], depth: usize, label: SharedString) -> ExplorerRow {
    let parent = Rc::new(rows.last().expect("hints follow a row").node.clone());
    ExplorerRow {
        node: Node::Leaf(parent, None),
        depth,
        label,
        detail: SharedString::default(),
        icon: None,
        expandable: false,
        loading: false,
    }
}

impl Render for Explorer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .p_2()
            .gap_2()
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.filter).small().cleanable(true).prefix(LucideIcon::ListFilter),
                        ),
                    )
                    .child(
                        Button::new("add-connection")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .tooltip("New connection")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ExplorerEvent::AddConnection))),
                    ),
            )
            .when(self.connections.is_empty(), |this| {
                this.child(
                    Button::new("first-connection")
                        .primary()
                        .small()
                        .label("Connect to a server")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ExplorerEvent::AddConnection))),
                )
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(|this, event, _, cx| this.on_key(event, cx)))
                    .vertical_scrollbar(&self.scroll)
                    .child(
                    uniform_list(
                        "explorer-rows",
                        self.rows.len(),
                        cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                            let focused = this.focus.is_focused(window);
                            range.map(|ix| this.render_row(ix, focused, cx)).collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .size_full(),
                ),
            )
    }
}

#[cfg(test)]
impl Explorer {
    /// Clicks the first row with this label.
    pub fn click_label(&mut self, label: &str, double: bool, cx: &mut Context<Self>) {
        let row = self.rows.iter().find(|r| r.label == label).unwrap_or_else(|| panic!("no row {label}")).clone();
        self.click(row, double, cx);
    }

    pub fn selected_label(&self) -> Option<String> {
        self.rows.iter().find(|r| Some(&r.node) == self.selected.as_ref()).map(|r| r.label.to_string())
    }

    pub fn labels(&self) -> Vec<String> {
        self.rows.iter().map(|r| r.label.to_string()).collect()
    }
}
