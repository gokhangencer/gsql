//! Chooses objects of a database and writes one script for them.

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit_assets::IconName as LucideIcon;

use super::{
    designer::OnScript,
    explorer::{FOLDERS, Folder, folder_of},
};
use crate::db::{
    catalog::{Catalog, DbObject},
    ddl::{ScriptOptions, script_name},
};

const ROW_HEIGHT: f32 = 26.;

#[derive(Clone, Copy)]
enum Line {
    Folder(Folder, &'static str),
    Object(usize),
}

pub struct ScriptDialog {
    catalog: Catalog,
    database: String,
    objects: Vec<DbObject>,
    chosen: Vec<bool>,
    /// The visible lines. Rebuilt when the filter changes.
    lines: Vec<Line>,
    filter: Entity<InputState>,
    options: ScriptOptions,
    scroll: UniformListScrollHandle,
    running: Option<Task<()>>,
    error: Option<SharedString>,
    on_script: OnScript,
    _subscription: Subscription,
}

impl ScriptDialog {
    /// `folder` is the one whose objects are chosen at first; without it all are.
    pub fn new(
        catalog: Catalog,
        database: String,
        objects: Vec<DbObject>,
        folder: Option<Folder>,
        on_script: OnScript,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter objects"));
        let subscription = cx.subscribe(&filter, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.rebuild(cx);
            }
        });
        let chosen = objects.iter().map(|o| folder.is_none_or(|f| folder_of(o.kind) == f)).collect();
        let mut this = Self {
            catalog,
            database,
            objects,
            chosen,
            lines: Vec::new(),
            filter,
            options: ScriptOptions { create: true, drop: false, schemas: true },
            scroll: UniformListScrollHandle::new(),
            running: None,
            error: None,
            on_script,
            _subscription: subscription,
        };
        this.rebuild(cx);
        this
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let filter = self.filter.read(cx).value().trim().to_lowercase();
        self.lines.clear();
        for (folder, title) in FOLDERS {
            let matches = self.objects.iter().enumerate().filter(|(_, o)| {
                folder_of(o.kind) == folder && (filter.is_empty() || o.name.to_lowercase().contains(&filter))
            });
            let found: Vec<_> = matches.map(|(ix, _)| Line::Object(ix)).collect();
            if !found.is_empty() {
                self.lines.push(Line::Folder(folder, title));
                self.lines.extend(found);
            }
        }
        cx.notify();
    }

    /// The visible objects of a folder.
    fn members(&self, folder: Folder) -> impl Iterator<Item = usize> + '_ {
        self.lines.iter().filter_map(move |line| match line {
            Line::Object(ix) if folder_of(self.objects[*ix].kind) == folder => Some(*ix),
            _ => None,
        })
    }

    pub fn choose_folder(&mut self, folder: Folder, on: bool) {
        for ix in self.members(folder).collect::<Vec<_>>() {
            self.chosen[ix] = on;
        }
    }

    pub fn write_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let objects: Vec<DbObject> =
            self.objects.iter().zip(&self.chosen).filter(|(_, on)| **on).map(|(o, _)| o.clone()).collect();
        if objects.is_empty() || self.running.is_some() {
            return;
        }
        self.error = None;
        let (catalog, database, options) = (self.catalog.clone(), self.database.clone(), self.options);
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let script = catalog.script(&database, &objects, options).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.running = None;
                match script {
                    Ok(script) => {
                        window.close_dialog(cx);
                        let on_script = this.on_script.clone();
                        window.defer(cx, move |window, cx| on_script(script, window, cx));
                    }
                    Err(e) => this.error = Some(e.into()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn render_line(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(line) = self.lines.get(ix).copied() else { return div().into_any_element() };
        let row = h_flex().w_full().h(px(ROW_HEIGHT)).gap_2().text_sm();
        match line {
            Line::Folder(folder, title) => {
                let (all, on) = self.members(folder).fold((0, 0), |(all, on), ix| (all + 1, on + usize::from(self.chosen[ix])));
                row.child(
                    Checkbox::new(("folder", ix)).checked(on == all).indeterminate(on > 0 && on < all).on_click(cx.listener(
                        move |this, _: &bool, _, cx| {
                            this.choose_folder(folder, on < all);
                            cx.notify();
                        },
                    )),
                )
                .child(title)
                .child(div().text_xs().text_color(cx.theme().muted_foreground).child(format!("{on} of {all}")))
                .into_any_element()
            }
            Line::Object(object) => row
                .pl_6()
                .child(
                    Checkbox::new(("object", object))
                        .label(SharedString::from(script_name(self.catalog.engine, &self.objects[object])))
                        .checked(self.chosen[object])
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            this.chosen[object] = *on;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        }
    }
}

impl Render for ScriptDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.chosen.iter().filter(|on| **on).count();
        let running = self.running.is_some();
        let option = |id: &'static str, label: &'static str, on: bool, set: fn(&mut ScriptOptions, bool)| {
            Checkbox::new(id).label(label).checked(on).on_click(cx.listener(move |this, on: &bool, _, cx| {
                set(&mut this.options, *on);
                cx.notify();
            }))
        };
        v_flex()
            .gap_3()
            .child(Input::new(&self.filter).small().cleanable(true).prefix(LucideIcon::ListFilter))
            .child(
                div()
                    .relative()
                    .h(px(ROW_HEIGHT * 14.))
                    .p_2()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .vertical_scrollbar(&self.scroll)
                    .child(
                        uniform_list(
                            "script-objects",
                            self.lines.len(),
                            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                                range.map(|ix| this.render_line(ix, cx)).collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .size_full(),
                    ),
            )
            .child(option("drop-first", "Drop the objects first if they exist (tables lose their rows)", self.options.drop, |o, on| {
                o.drop = on;
            }))
            .when(!self.catalog.engine.schema_is_database(), |this| {
                this.child(option("schemas", "Create missing schemas", self.options.schemas, |o, on| o.schemas = on))
            })
            .children(self.error.clone().map(|error| div().text_sm().text_color(cx.theme().danger).child(error)))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("The script opens in a new tab and has no rows of the tables."),
                    )
                    .child(Button::new("cancel-script").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("generate")
                            .primary()
                            .label(if running { "Reading…".to_string() } else { format!("Script {count} objects") })
                            .loading(running)
                            .disabled(count == 0)
                            .on_click(cx.listener(|this, _, window, cx| this.write_script(window, cx))),
                    ),
            )
    }
}

pub fn open_dialog(form: Entity<ScriptDialog>, window: &mut Window, cx: &mut App) {
    let title = format!("Generate scripts for {}", form.read(cx).database);
    let filter = form.read(cx).filter.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        let on_enter = form.clone();
        dialog.title(title.clone()).w(px(600.)).child(form.clone()).on_ok(move |_, window, cx| {
            on_enter.update(cx, |form, cx| form.write_script(window, cx));
            false
        })
    });
    window.defer(cx, move |window, cx| filter.update(cx, |input, cx| input.focus(window, cx)));
}
