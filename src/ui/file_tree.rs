//! A folder tree, or the files opened and saved last. Folders are read when opened, in the background.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
};

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, IconName, Sizable as _,
    scroll::ScrollableElement as _,
    tab::{Tab, TabBar},
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::{ContextMenuExt as _, PopupMenuItem},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as LucideIcon;

use super::tree::{self, RowState, Step};

pub enum FileTreeEvent {
    /// The keyboard goes back to the editor.
    Leave,
    Open(PathBuf),
    /// From the list of recent files, whose order stays as it is then.
    OpenRecent(PathBuf),
    /// The user picked another root folder or closed it.
    RootChanged(Option<PathBuf>),
    /// Whether the recent files are shown in place of the folder.
    ViewChanged(bool),
    ForgetRecent(PathBuf),
}

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    folder: bool,
}

#[derive(Clone)]
struct FileRow {
    entry: Entry,
    depth: usize,
    name: SharedString,
    /// Tells recent files with the same name apart.
    detail: SharedString,
}

pub struct FileTree {
    pub root: Option<PathBuf>,
    folders: HashMap<PathBuf, Result<Vec<Entry>, SharedString>>,
    expanded: HashSet<PathBuf>,
    rows: Rc<Vec<FileRow>>,
    selected: Option<PathBuf>,
    recent: Vec<PathBuf>,
    show_recent: bool,
    /// The open context menu. No tooltip may cover it.
    menu: Option<EntityId>,
    scroll: UniformListScrollHandle,
    pub focus: FocusHandle,
}

impl EventEmitter<FileTreeEvent> for FileTree {}

/// Extensions of SQL scripts, including those that Oracle tools give to packages and other objects.
const SCRIPTS: &[&str] = &[
    "sql", "ddl", "dml", "psql", "pgsql", "mysql", "plsql", "pls", "plb", "pks", "pkb", "pkg", "pck", "prc", "fnc", "trg", "vw",
];

fn is_script(path: &Path) -> bool {
    path.extension().is_some_and(|e| SCRIPTS.iter().any(|s| e.eq_ignore_ascii_case(s)))
}

/// Folders and SQL scripts. Other files can still be opened with the file dialog.
fn read_folder(path: &Path) -> std::io::Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = std::fs::read_dir(path)?
        .flatten()
        .filter(|e| e.file_name() != ".git")
        .map(|e| Entry { folder: e.path().is_dir(), path: e.path() })
        .filter(|e| e.folder || is_script(&e.path))
        .collect();
    entries.sort_by_cached_key(|e| (!e.folder, name_of(&e.path).to_lowercase()));
    Ok(entries)
}

fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

impl FileTree {
    pub fn new(root: Option<PathBuf>, recent: Vec<PathBuf>, show_recent: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            root: None,
            folders: HashMap::new(),
            expanded: HashSet::new(),
            rows: Rc::default(),
            selected: None,
            recent,
            show_recent,
            menu: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
        };
        if let Some(root) = root {
            this.set_root(root, cx);
        }
        this.rebuild(cx);
        // Files often change in another program, such as Git, while this window is in the background.
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.refresh(cx);
            }
        })
        .detach();
        this
    }

    fn set_root(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        self.root = Some(root.clone());
        self.folders.clear();
        self.expanded = HashSet::from([root]);
        self.refresh(cx);
    }

    pub fn set_recent(&mut self, recent: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.recent = recent;
        self.rebuild(cx);
    }

    pub fn set_view(&mut self, show_recent: bool, cx: &mut Context<Self>) {
        self.show_recent = show_recent;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.rebuild(cx);
        cx.emit(FileTreeEvent::ViewChanged(show_recent));
    }

    pub fn toggle_view(&mut self, cx: &mut Context<Self>) {
        self.set_view(!self.show_recent, cx);
    }

    /// Reads all open folders again. The old content stays visible until the new one arrives.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        for folder in self.expanded.iter().cloned().collect::<Vec<_>>() {
            self.read(folder, cx);
        }
    }

    fn read(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        let path = folder.clone();
        let task = cx.background_spawn(async move { read_folder(&path) });
        cx.spawn(async move |this, cx| {
            let entries = task.await.map_err(|e| SharedString::from(e.to_string()));
            let _ = this.update(cx, |this, cx| {
                this.folders.insert(folder, entries);
                this.rebuild(cx);
            });
        })
        .detach();
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let mut rows = Vec::new();
        if self.show_recent {
            rows.extend(self.recent.iter().map(|path| FileRow {
                entry: Entry { path: path.clone(), folder: false },
                depth: 0,
                name: name_of(path).into(),
                detail: path.parent().map(name_of).unwrap_or_default().into(),
            }));
        } else if let Some(root) = &self.root {
            self.push(root, 0, &mut rows);
        }
        self.rows = Rc::new(rows);
        cx.notify();
    }

    fn push(&self, folder: &Path, depth: usize, rows: &mut Vec<FileRow>) {
        for entry in self.folders.get(folder).into_iter().flatten().flatten() {
            rows.push(FileRow {
                depth,
                name: name_of(&entry.path).into(),
                detail: "".into(),
                entry: entry.clone(),
            });
            if entry.folder && self.expanded.contains(&entry.path) {
                self.push(&entry.path, depth + 1, rows);
            }
        }
    }

    pub fn click(&mut self, path: PathBuf, folder: bool, cx: &mut Context<Self>) {
        self.selected = Some(path.clone());
        cx.notify();
        if !folder {
            cx.emit(if self.show_recent { FileTreeEvent::OpenRecent(path) } else { FileTreeEvent::Open(path) });
        } else if self.expanded.remove(&path) {
            self.rebuild(cx);
        } else {
            self.expanded.insert(path.clone());
            self.read(path, cx);
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let rows = self.rows.clone();
        let selected = rows.iter().position(|r| Some(&r.entry.path) == self.selected.as_ref());
        let step = tree::step(&event.keystroke, selected, rows.len(), tree::page(&self.scroll), |ix| {
            let row = &rows[ix];
            RowState { depth: row.depth, expandable: row.entry.folder, open: self.expanded.contains(&row.entry.path) }
        });
        let Some(step) = step else { return };
        cx.stop_propagation();
        match step {
            Step::Select(ix) => {
                self.selected = Some(rows[ix].entry.path.clone());
                tree::reveal(&self.scroll, ix);
                cx.notify();
            }
            Step::Toggle(ix) | Step::Activate(ix) => {
                let entry = rows[ix].entry.clone();
                self.click(entry.path, entry.folder, cx);
            }
            Step::Leave => cx.emit(FileTreeEvent::Leave),
        }
    }

    /// Removes the folder from the panel. Files opened from it stay open.
    pub fn close_root(&mut self, cx: &mut Context<Self>) {
        self.root = None;
        self.folders.clear();
        self.expanded.clear();
        self.rebuild(cx);
        cx.emit(FileTreeEvent::RootChanged(None));
    }

    pub fn collapse_all(&mut self, cx: &mut Context<Self>) {
        self.expanded.retain(|folder| Some(folder) == self.root.as_ref());
        self.rebuild(cx);
    }

    pub fn pick_root(&mut self, cx: &mut Context<Self>) {
        let options = PathPromptOptions { files: false, directories: true, multiple: false, prompt: None };
        let picked = cx.prompt_for_paths(options);
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(root) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| {
                    this.set_root(root.clone(), cx);
                    cx.emit(FileTreeEvent::RootChanged(Some(root)));
                });
            }
        })
        .detach();
    }

    fn render_row(&self, ix: usize, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.rows.get(ix).cloned() else { return div().into_any_element() };
        let theme = cx.theme();
        let (muted, hover) = (theme.muted_foreground, theme.list_hover);
        let highlight = if focused { theme.selection } else { hover };
        let selected = self.selected.as_ref() == Some(&row.entry.path);
        let open = self.expanded.contains(&row.entry.path);
        let chevron = if open { IconName::ChevronDown } else { IconName::ChevronRight };
        let folder = row.entry.folder;
        let icon = match (folder, open) {
            (true, true) => LucideIcon::FolderOpen,
            (true, false) => LucideIcon::Folder,
            _ => LucideIcon::FileText,
        };
        let path = row.entry.path.clone();
        let full_path = SharedString::from(path.to_string_lossy().into_owned());
        let (this, is_file, is_recent) = (cx.weak_entity(), !folder, self.show_recent);
        let (name, detail) = (row.name.clone(), row.detail.clone());
        let line = h_flex()
            .id(("file", ix))
            .debug_selector(|| format!("file-{ix}"))
            .w_full()
            .h(px(tree::ROW_HEIGHT))
            .pl(px(6. + 14. * row.depth as f32))
            .pr_2()
            .gap_1()
            .text_sm()
            .rounded(px(4.))
            .map(|s| if selected { s.bg(highlight) } else { s.hover(move |s| s.bg(hover)) })
            .on_click(cx.listener(move |this, _, _, cx| this.click(row.entry.path.clone(), folder, cx)))
            .child(div().w(px(14.)).flex_shrink_0().text_color(muted).when(folder, |d| d.child(chevron)))
            .child(div().flex_shrink_0().text_color(muted).child(icon))
            .when(is_file && self.menu.is_none(), |line| line.tooltip(move |window, cx| Tooltip::new(full_path.clone()).build(window, cx)))
            .child(div().min_w_0().truncate().child(name))
            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(muted).child(detail));
        if !is_file {
            return line.into_any_element();
        }
        line.context_menu(move |menu, _, cx| {
            let opened = cx.entity();
            let _ = this.update(cx, |tree, cx| {
                tree.menu = Some(opened.entity_id());
                cx.subscribe(&opened, |tree, menu, _: &DismissEvent, cx| {
                    // A menu opened on another row meanwhile is not the one that closes here.
                    if tree.menu == Some(menu.entity_id()) {
                        tree.menu = None;
                        cx.notify();
                    }
                })
                .detach();
                cx.notify();
            });
            let (copied, shown, forgotten, this) = (path.clone(), path.clone(), path.clone(), this.clone());
            menu.item(PopupMenuItem::new("Copy Path").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copied.to_string_lossy().into_owned()));
            }))
            .item(PopupMenuItem::new("Open File Location").on_click(move |_, _, cx| cx.reveal_path(&shown)))
            .when(is_recent, |menu| {
                menu.separator().item(PopupMenuItem::new("Remove from Recent Files").on_click(move |_, _, cx| {
                    let _ = this.update(cx, |_, cx| cx.emit(FileTreeEvent::ForgetRecent(forgotten.clone())));
                }))
            })
        })
        .into_any_element()
    }

    #[cfg(test)]
    pub fn names(&self) -> Vec<String> {
        self.rows.iter().map(|r| r.name.to_string()).collect()
    }
}

impl Render for FileTree {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_recent = self.show_recent;
        let error = self.root.as_ref().filter(|_| !show_recent).and_then(|r| self.folders.get(r)?.as_ref().err().cloned());
        let title = self.root.as_deref().map_or("Open folder…".to_string(), name_of);
        v_flex()
            .size_full()
            .p_2()
            .gap_2()
            .child(
                TabBar::new("files-view")
                    .segmented()
                    .small()
                    .selected_index(show_recent as usize)
                    .child(Tab::new().label("Folder").flex_1())
                    .child(Tab::new().label("Recent").flex_1())
                    .on_click(cx.listener(|this, ix: &usize, _, cx| this.set_view(*ix == 1, cx))),
            )
            .when(show_recent && self.recent.is_empty(), |panel| {
                let hint = "Files that you open or save appear here.";
                panel.child(div().text_sm().text_color(cx.theme().muted_foreground).child(hint))
            })
            .when(!show_recent, |panel| panel.child(
                h_flex()
                    .justify_between()
                    .child(
                        Button::new("pick-folder")
                            .ghost()
                            .small()
                            .icon(LucideIcon::FolderOpen)
                            .label(title)
                            .tooltip("Choose folder")
                            .on_click(cx.listener(|this, _, _, cx| this.pick_root(cx))),
                    )
                    .when(self.root.is_some(), |bar| {
                        let button = |id, icon, tip| Button::new(id).ghost().small().icon(icon).tooltip(tip);
                        bar.child(
                            h_flex()
                                .flex_shrink_0()
                                .child(
                                    button("collapse-files", LucideIcon::ChevronsDownUp, "Collapse all")
                                        .on_click(cx.listener(|this, _, _, cx| this.collapse_all(cx))),
                                )
                                .child(
                                    button("refresh-files", LucideIcon::RefreshCw, "Refresh")
                                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                                )
                                .child(
                                    button("close-folder", LucideIcon::X, "Close folder")
                                        .on_click(cx.listener(|this, _, _, cx| this.close_root(cx))),
                                ),
                        )
                    }),
            ))
            .children(error.map(|e| div().text_sm().text_color(cx.theme().danger).child(e)))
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
                        "file-rows",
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
