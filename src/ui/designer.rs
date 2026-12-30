//! Designs a new or an existing table. It only writes the script; running it is up to the user.

use std::rc::Rc;

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    v_flex,
};

use crate::db::{
    Engine,
    design::{self, ColumnDesign, TableDesign},
};

pub type OnScript = Rc<dyn Fn(String, &mut Window, &mut App)>;

const ROW_HEIGHT: f32 = 34.;
const VISIBLE_ROWS: usize = 11;

struct ColumnRow {
    /// What the inputs do not hold is kept here.
    column: ColumnDesign,
    name: Entity<InputState>,
    ty: Entity<InputState>,
    default: Entity<InputState>,
    comment: Entity<InputState>,
}

pub struct Designer {
    engine: Engine,
    /// The table as it is in the database. `None` for a new one.
    old: Option<TableDesign>,
    /// Where the engine has schemas inside a database.
    schema: Option<Entity<InputState>>,
    name: Entity<InputState>,
    columns: Vec<ColumnRow>,
    /// The design as it was when the dialog opened.
    initial: TableDesign,
    scroll: UniformListScrollHandle,
    error: Option<SharedString>,
    on_script: OnScript,
}

fn input(value: &str, placeholder: &'static str, window: &mut Window, cx: &mut Context<Designer>) -> Entity<InputState> {
    cx.new(|cx| {
        let mut state = InputState::new(window, cx).placeholder(placeholder);
        state.set_value(value.to_string(), window, cx);
        state
    })
}

fn common_types(engine: Engine) -> &'static [&'static str] {
    match engine {
        Engine::SqlServer => &[
            "int", "bigint", "smallint", "tinyint", "bit", "decimal(18,2)", "float", "money", "nvarchar(50)", "nvarchar(max)",
            "varchar(50)", "char(10)", "date", "datetime2(0)", "datetime", "time(0)", "uniqueidentifier", "varbinary(max)",
        ],
        Engine::Postgres => &[
            "integer", "bigint", "smallint", "boolean", "numeric(18,2)", "double precision", "text", "varchar(50)", "date",
            "timestamp", "timestamptz", "time", "uuid", "jsonb", "bytea",
        ],
        Engine::MySql => &[
            "int", "bigint", "smallint", "tinyint(1)", "decimal(18,2)", "double", "varchar(50)", "text", "longtext", "date",
            "datetime", "timestamp", "time", "json", "blob",
        ],
        Engine::Oracle => &[
            "NUMBER", "NUMBER(10)", "NUMBER(18,2)", "VARCHAR2(50 CHAR)", "NVARCHAR2(50)", "CHAR(10)", "DATE", "TIMESTAMP(6)",
            "CLOB", "BLOB", "RAW(16)",
        ],
    }
}

impl Designer {
    pub fn new(
        engine: Engine,
        old: Option<TableDesign>,
        on_script: OnScript,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let new_schema = match engine {
            Engine::SqlServer => Some("dbo"),
            Engine::Postgres => Some("public"),
            Engine::MySql | Engine::Oracle => None,
        };
        let schema = new_schema.filter(|_| old.is_none()).map(|schema| input(schema, "Schema", window, cx));
        let name = old.as_ref().map_or("", |t| t.name.as_str());
        let mut this = Self {
            engine,
            schema,
            name: input(name, "Table name", window, cx),
            columns: Vec::new(),
            initial: TableDesign::default(),
            scroll: UniformListScrollHandle::new(),
            error: None,
            on_script,
            old: None,
        };
        match &old {
            Some(table) => table.columns.iter().for_each(|c| this.push(c.clone(), window, cx)),
            None => {
                let ty = match engine {
                    Engine::Postgres => "integer",
                    Engine::Oracle => "NUMBER(10)",
                    _ => "int",
                };
                let id = ColumnDesign { name: "Id".into(), ty: ty.into(), key: Some(1), automatic: true, ..Default::default() };
                let id = if matches!(engine, Engine::Postgres) { ColumnDesign { name: "id".into(), ..id } } else { id };
                let id = if matches!(engine, Engine::Oracle) { ColumnDesign { name: "ID".into(), ..id } } else { id };
                this.push(id, window, cx);
                this.push(blank(), window, cx);
            }
        }
        this.old = old;
        this.initial = this.design(cx);
        this
    }

    fn push(&mut self, column: ColumnDesign, window: &mut Window, cx: &mut Context<Self>) {
        let row = ColumnRow {
            name: input(&column.name, "Column name", window, cx),
            ty: input(&column.ty, "Type", window, cx),
            default: input(&column.default, "", window, cx),
            comment: input(&column.comment, "", window, cx),
            column,
        };
        self.columns.push(row);
    }

    /// Goes to the empty column at the end, which is added if there is none.
    pub fn add_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.columns.last().is_none_or(|row| !is_blank(row, cx)) {
            self.push(blank(), window, cx);
        }
        let last = self.columns.len() - 1;
        self.scroll.scroll_to_item(last, ScrollStrategy::Bottom);
        self.columns[last].name.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// The table as the dialog shows it, without columns that are still empty.
    pub fn design(&self, cx: &App) -> TableDesign {
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let columns = self.columns.iter().filter(|row| !is_blank(row, cx)).map(|row| ColumnDesign {
            name: text(&row.name).trim().to_string(),
            ty: text(&row.ty),
            default: text(&row.default),
            comment: text(&row.comment),
            ..row.column.clone()
        });
        TableDesign {
            schema: match (&self.schema, &self.old) {
                (Some(schema), _) => text(schema).trim().to_string(),
                (None, Some(old)) => old.schema.clone(),
                (None, None) => String::new(),
            },
            name: text(&self.name).trim().to_string(),
            columns: columns.collect(),
            key_name: self.old.as_ref().map(|t| t.key_name.clone()).unwrap_or_default(),
            key_clustered: self.old.as_ref().is_none_or(|t| t.key_clustered || t.key_name.is_empty()),
        }
    }

    pub fn write_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.design(cx);
        let script = match &self.old {
            Some(old) => design::alter(self.engine, old, &table),
            None => design::create(self.engine, &table),
        };
        match script {
            Ok(script) if script.is_empty() => self.error = Some("Nothing was changed.".into()),
            Ok(script) => {
                window.close_dialog(cx);
                let on_script = self.on_script.clone();
                // Afterwards the dialog gives the focus back, which would take it from the new tab.
                window.defer(cx, move |window, cx| on_script(script, window, cx));
            }
            Err(problem) => self.error = Some(problem.into()),
        }
        cx.notify();
    }

    fn set_key(&mut self, ix: usize, on: bool) {
        let last = self.columns.iter().filter_map(|row| row.column.key).max().unwrap_or(0);
        self.columns[ix].column.key = on.then_some(last + 1);
    }

    fn render_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.columns.get(ix) else { return div().into_any_element() };
        let column = &row.column;
        let ty = row.ty.clone();
        let engine = self.engine;
        // These two cannot turn an existing column into one that numbers rows.
        let fixed = column.original.is_some() && matches!(engine, Engine::SqlServer | Engine::Oracle);
        let flag = |id: &'static str, on: bool, disabled: bool, set: fn(&mut Self, usize, bool)| {
            cell(FLAG).justify_center().child(Checkbox::new((id, ix)).checked(on).disabled(disabled).on_click(cx.listener(
                move |this, on: &bool, _, cx| {
                    set(this, ix, *on);
                    cx.notify();
                },
            )))
        };
        h_flex()
            .w_full()
            .h(px(ROW_HEIGHT))
            .gap_1()
            .child(flag("key", column.key.is_some(), column.computed, Self::set_key))
            .child(grow(1.2).child(Input::new(&row.name).small()))
            .child(
                grow(1.).child(Input::new(&row.ty).small().disabled(column.computed).suffix(
                    Button::new(("types", ix)).ghost().xsmall().icon(IconName::ChevronDown).disabled(column.computed).dropdown_menu(
                        move |menu, _, _| {
                            common_types(engine).iter().fold(menu.scrollable(true).max_h(px(320.)), |menu, name| {
                                let ty = ty.clone();
                                menu.item(PopupMenuItem::new(*name).on_click(move |_, window, cx| {
                                    ty.update(cx, |input, cx| input.set_value(*name, window, cx));
                                }))
                            })
                        },
                    ),
                )),
            )
            .child(flag("nulls", column.nullable && column.key.is_none(), column.key.is_some() || column.computed, |this, ix, on| {
                this.columns[ix].column.nullable = on;
            }))
            .child(flag("auto", column.automatic, fixed || column.computed, |this, ix, on| {
                this.columns[ix].column.automatic = on;
            }))
            .child(grow(1.).child(Input::new(&row.default).small().disabled(column.computed || column.automatic)))
            .child(grow(1.2).child(Input::new(&row.comment).small()))
            .child(
                cell(56.)
                    .when(self.old.is_none(), |d| {
                        d.child(Button::new(("up", ix)).ghost().xsmall().icon(IconName::ArrowUp).disabled(ix == 0).tooltip("Move up").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.columns.swap(ix, ix - 1);
                                cx.notify();
                            }),
                        ))
                    })
                    .justify_end()
                    .child(Button::new(("remove", ix)).ghost().xsmall().icon(IconName::Close).tooltip("Remove column").on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.columns.remove(ix);
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }
}

fn blank() -> ColumnDesign {
    ColumnDesign { nullable: true, ..Default::default() }
}

fn is_blank(row: &ColumnRow, cx: &App) -> bool {
    row.column.original.is_none() && [&row.name, &row.ty].iter().all(|input| input.read(cx).value().trim().is_empty())
}

const FLAG: f32 = 44.;

fn cell(width: f32) -> Div {
    h_flex().w(px(width)).flex_shrink_0()
}

fn grow(share: f32) -> Div {
    let mut cell = div().min_w_0().flex_basis(px(0.));
    cell.style().flex_grow = Some(share);
    cell
}

impl Render for Designer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let automatic = if self.engine == Engine::MySql { "Auto" } else { "Identity" };
        let shown = self.columns.len().clamp(4, VISIBLE_ROWS);
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .children(self.schema.as_ref().map(|schema| div().w(px(160.)).child(Input::new(schema))))
                    .child(div().flex_1().child(Input::new(&self.name))),
            )
            .child(
                v_flex()
                    .child(
                        h_flex()
                            .pr_3()
                            .pb_1()
                            .gap_1()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(cell(FLAG).justify_center().child("Key"))
                            .child(grow(1.2).child("Name"))
                            .child(grow(1.).child("Type"))
                            .child(cell(FLAG).justify_center().child("Nulls"))
                            .child(cell(FLAG).justify_center().child(automatic))
                            .child(grow(1.).child("Default"))
                            .child(grow(1.2).child("Description"))
                            .child(cell(56.)),
                    )
                    .child(
                        div().relative().h(px(ROW_HEIGHT * shown as f32)).vertical_scrollbar(&self.scroll).child(
                            uniform_list(
                                "design-columns",
                                self.columns.len(),
                                cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                                    range.map(|ix| this.render_row(ix, cx)).collect::<Vec<_>>()
                                }),
                            )
                            .track_scroll(&self.scroll)
                            .pr_3()
                            .size_full(),
                        ),
                    ),
            )
            .children(self.error.clone().map(|error| div().text_sm().text_color(cx.theme().danger).child(error)))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("add-column")
                            .small()
                            .icon(IconName::Plus)
                            .label("Add column")
                            .on_click(cx.listener(|this, _, window, cx| this.add_column(window, cx))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("The script opens in a new tab. Nothing changes until you run it."),
                    )
                    .child(Button::new("cancel-design").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        div().debug_selector(|| "write-script".into()).child(
                            Button::new("write-script")
                                .primary()
                                .label("Create Script")
                                .on_click(cx.listener(|this, _, window, cx| this.write_script(window, cx))),
                        ),
                    ),
            )
    }
}

pub fn open_dialog(designer: Entity<Designer>, window: &mut Window, cx: &mut App) {
    let title = designer.read(cx).old.as_ref().map_or("New table".to_string(), |t| format!("Design {}", t.name));
    let name = designer.read(cx).name.clone();
    window.open_dialog(cx, move |dialog, window, _| {
        let (on_enter, on_cancel) = (designer.clone(), designer.clone());
        dialog
            .title(title.clone())
            .w((window.viewport_size().width - px(48.)).min(px(1040.)))
            .overlay_closable(false)
            .child(designer.clone())
            .on_ok(move |_, window, cx| {
                on_enter.update(cx, |d, cx| d.add_column(window, cx));
                false
            })
            // Escape must not throw work away.
            .on_cancel(move |_, _, cx| {
                on_cancel.update(cx, |d, cx| {
                    let unchanged = d.design(cx) == d.initial;
                    if !unchanged {
                        d.error = Some("Choose Cancel to give up the changes.".into());
                        cx.notify();
                    }
                    unchanged
                })
            })
    });
    window.defer(cx, move |window, cx| name.update(cx, |input, cx| input.focus(window, cx)));
}
