//! Changed files, the diff of one of them, and committing. Git runs only while the panel is in use.

use std::{path::PathBuf, rc::Rc};

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Textarea, TextareaState},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit_assets::IconName as LucideIcon;

use super::{
    keymap::CommitChanges,
    tree::{self, RowState, Step},
};
use crate::git::{self, Change, Error, Kind, Line, LineKind, Staged, Status};

pub enum GitEvent {
    /// The keyboard goes back to the editor.
    Leave,
    Show(Change),
    /// The changes were read again.
    Refreshed,
    /// The user wants to commit what is staged.
    Commit,
    Committed(String),
    PickFolder,
}

pub struct GitPanel {
    folder: Option<PathBuf>,
    pub status: Option<Result<Rc<Status>, Error>>,
    pub message: Entity<TextareaState>,
    /// Why the last stage or commit failed.
    pub problem: Option<SharedString>,
    selected: Option<String>,
    /// Nothing is read while the panel is hidden.
    visible: bool,
    reading: Option<Task<()>>,
    /// Changing the repository. One at a time, because Git locks it.
    working: Option<Task<()>>,
    scroll: UniformListScrollHandle,
    pub focus: FocusHandle,
}

impl EventEmitter<GitEvent> for GitPanel {}

impl GitPanel {
    pub fn new(folder: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.refresh(cx);
            }
        })
        .detach();
        let message = cx.new(|cx| TextareaState::new(window, cx).rows(3).placeholder("Commit message"));
        cx.observe(&message, |_, _, cx| cx.notify()).detach();
        Self {
            folder,
            status: None,
            message,
            problem: None,
            selected: None,
            visible: false,
            reading: None,
            working: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
        }
    }

    pub fn set_folder(&mut self, folder: Option<PathBuf>, cx: &mut Context<Self>) {
        self.folder = folder;
        self.status = None;
        self.problem = None;
        self.selected = None;
        self.reading = None;
        self.refresh(cx);
        cx.notify();
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.visible = visible;
        self.refresh(cx);
    }

    /// The old list stays until the new one arrives. A newer call replaces one that is still running.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(folder) = self.folder.clone().filter(|_| self.visible) else { return };
        let task = cx.background_spawn(async move { git::status(&folder) });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let status = task.await;
            let _ = this.update(cx, |this, cx| {
                this.status = Some(status.map(Rc::new));
                this.reading = None;
                cx.emit(GitEvent::Refreshed);
                cx.notify();
            });
        }));
    }

    pub fn ready(&self) -> Option<&Rc<Status>> {
        self.status.as_ref()?.as_ref().ok()
    }

    fn changes(&self) -> &[Change] {
        self.ready().map_or(&[], |s| &s.changes)
    }

    pub fn is_working(&self) -> bool {
        self.working.is_some()
    }

    fn work<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&std::path::Path) -> Result<T, Error> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let Some(root) = self.ready().map(|s| s.root.clone()).filter(|_| self.working.is_none()) else { return };
        self.problem = None;
        let folder = self.folder.clone();
        let task = cx.background_spawn(async move { work(&root) });
        self.working = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.working = None;
                match result {
                    Ok(value) => done(this, value, cx),
                    // The user may have opened another folder meanwhile.
                    Err(e) if this.folder == folder => this.problem = Some(e.to_string().into()),
                    Err(_) => {}
                }
                this.refresh(cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn stage(&mut self, changes: Vec<Change>, staged: bool, cx: &mut Context<Self>) {
        self.work(cx, move |root| git::stage(root, &changes, staged), |_, (), _| {});
    }

    /// Stages what is not completely staged yet, or takes it out again.
    fn toggle(&mut self, change: &Change, cx: &mut Context<Self>) {
        self.stage(vec![change.clone()], change.staged != Staged::Yes, cx);
    }

    fn can_commit(&self, cx: &App) -> bool {
        self.working.is_none()
            && self.changes().iter().any(|c| c.staged != Staged::No)
            && !self.message.read(cx).value().trim().is_empty()
    }

    pub fn request_commit(&mut self, cx: &mut Context<Self>) {
        if self.can_commit(cx) {
            cx.emit(GitEvent::Commit);
        }
    }

    pub fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_commit(cx) {
            return;
        }
        let message = self.message.read(cx).value().to_string();
        let sent = message.clone();
        let window = window.window_handle();
        self.work(
            cx,
            move |root| git::commit(root, &message),
            move |this, id, cx| {
                let input = this.message.clone();
                // Deferred because the window is not at hand here. What was typed meanwhile stays.
                cx.defer(move |cx| {
                    let _ = window.update(cx, |_, window, cx| {
                        if input.read(cx).value() == sent {
                            input.update(cx, |input, cx| input.set_value("", window, cx));
                        }
                    });
                });
                cx.emit(GitEvent::Committed(id));
            },
        );
    }

    fn select(&mut self, change: &Change, show: bool, cx: &mut Context<Self>) {
        self.selected = Some(change.path.clone());
        if show {
            cx.emit(GitEvent::Show(change.clone()));
        }
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let changes = self.changes().to_vec();
        let selected = changes.iter().position(|c| Some(&c.path) == self.selected.as_ref());
        if event.keystroke.key == "space" && !event.keystroke.modifiers.modified() {
            if let Some(change) = selected.map(|ix| &changes[ix]).filter(|c| c.kind != Kind::Conflict) {
                self.toggle(change, cx);
            }
            return cx.stop_propagation();
        }
        let flat = |_| RowState { depth: 0, expandable: false, open: false };
        let step = tree::step(&event.keystroke, selected, changes.len(), tree::page(&self.scroll), flat);
        let Some(step) = step else { return };
        cx.stop_propagation();
        match step {
            Step::Select(ix) => {
                self.select(&changes[ix], false, cx);
                tree::reveal(&self.scroll, ix);
            }
            Step::Toggle(ix) | Step::Activate(ix) => self.select(&changes[ix], true, cx),
            Step::Leave => cx.emit(GitEvent::Leave),
        }
    }

    fn render_row(&self, ix: usize, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let Some(change) = self.changes().get(ix).cloned() else { return div().into_any_element() };
        let theme = cx.theme();
        let (muted, hover) = (theme.muted_foreground, theme.list_hover);
        let highlight = if focused { theme.selection } else { hover };
        let selected = self.selected.as_ref() == Some(&change.path);
        let (letter, color) = match change.kind {
            Kind::Added => ("A", theme.success),
            Kind::Modified => ("M", theme.info),
            Kind::Deleted => ("D", theme.danger),
            Kind::Renamed => ("R", theme.info),
            Kind::Conflict => ("!", theme.warning),
        };
        let conflict = change.kind == Kind::Conflict;
        let (folder, name) = change.path.rsplit_once('/').unwrap_or(("", &change.path));
        let (folder, name) = (folder.to_string(), name.to_string());
        let tip = match (conflict, change.staged) {
            (true, _) => "Resolve the conflict, then run git add",
            (_, Staged::Partly) => "Only an earlier version is in the next commit. Click to include the file as it is now.",
            _ => "Include in the next commit",
        };
        let clicked = change.clone();
        h_flex()
            .id(("change", ix))
            .debug_selector(move || format!("change-{ix}"))
            .w_full()
            .h(px(tree::ROW_HEIGHT))
            .px_2()
            .gap_2()
            .text_sm()
            .rounded(px(4.))
            .map(|s| if selected { s.bg(highlight) } else { s.hover(move |s| s.bg(hover)) })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.focus.focus(window, cx);
                this.select(&clicked, true, cx);
            }))
            .child(
                div().debug_selector(move || format!("stage-{ix}")).child(
                Checkbox::new(("stage", ix))
                    .small()
                    .tab_stop(false)
                    .checked(change.staged == Staged::Yes)
                    .indeterminate(change.staged == Staged::Partly)
                    .disabled(conflict)
                    .tooltip(tip)
                    .on_click(cx.listener({
                        let change = change.clone();
                        move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle(&change, cx);
                        }
                    })),
                ),
            )
            .child(div().w(px(12.)).flex_shrink_0().text_color(color).child(letter))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(div().flex_shrink_0().max_w_full().truncate().child(name))
                    .child(div().min_w_0().truncate().text_xs().text_color(muted).child(folder)),
            )
            .into_any_element()
    }

    /// Shown when there is no list of changes.
    fn render_notice(&self, cx: &mut Context<Self>) -> AnyElement {
        let text = |text: String| div().text_sm().text_color(cx.theme().muted_foreground).child(text);
        let notice = v_flex().size_full().p_3().gap_2().items_start();
        let folder = Button::new("git-folder")
            .small()
            .icon(LucideIcon::FolderOpen)
            .label("Open folder…")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(GitEvent::PickFolder)));
        match &self.status {
            _ if self.folder.is_none() => {
                notice.child(text("Open a folder to see its Git changes.".into())).child(folder).into_any_element()
            }
            Some(Err(Error::NoRepository)) => {
                notice.child(text(Error::NoRepository.to_string())).child(folder).into_any_element()
            }
            Some(Err(Error::NotInstalled)) => notice
                .child(text(Error::NotInstalled.to_string()))
                .child(
                    Button::new("get-git")
                        .small()
                        .label("Download Git")
                        .on_click(|_, _, cx| cx.open_url(git::DOWNLOAD)),
                )
                .into_any_element(),
            Some(Err(Error::Failed(message))) => notice
                .child(div().text_sm().text_color(cx.theme().danger).child(message.clone()))
                .child(
                    Button::new("retry-git")
                        .small()
                        .label("Try again")
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
                .into_any_element(),
            _ => notice.child(text("Reading…".into())).into_any_element(),
        }
    }
}

impl Render for GitPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(status) = self.ready().filter(|_| self.folder.is_some()).cloned() else {
            return self.render_notice(cx);
        };
        let theme = cx.theme();
        let count = status.changes.len();
        let staged = status.changes.iter().filter(|c| c.staged != Staged::No).count();
        let all = count > 0 && status.changes.iter().all(|c| c.staged == Staged::Yes);
        let mut branch = if status.branch.is_empty() { "No branch".to_string() } else { status.branch.clone() };
        for (arrow, commits) in [("↑", status.ahead), ("↓", status.behind)] {
            if commits > 0 {
                branch += &format!("  {arrow}{commits}");
            }
        }
        let summary = match count {
            0 => "No changes".to_string(),
            _ => format!("{staged} of {count} in the next commit"),
        };
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        v_flex()
            .size_full()
            .key_context("GitPanel")
            .on_action(cx.listener(|this, _: &CommitChanges, _, cx| this.request_commit(cx)))
            .p_2()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .px_2()
                    .child(div().text_color(muted).child(LucideIcon::GitBranch))
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(branch))
                    .child(
                        Button::new("refresh-git")
                            .ghost()
                            .small()
                            .icon(LucideIcon::RefreshCw)
                            .tooltip("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .px_2()
                    .text_sm()
                    .text_color(muted)
                    .when(count > 0, |row| {
                        row.debug_selector(|| "stage-all".into()).child(
                            Checkbox::new("stage-all")
                                .small()
                                .checked(all)
                                .indeterminate(staged > 0 && !all)
                                .tooltip("Include all")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let changes = this.changes().to_vec();
                                    this.stage(changes, !all, cx);
                                })),
                        )
                    })
                    .child(summary),
            )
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
                            "changes",
                            count,
                            cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                                let focused = this.focus.is_focused(window);
                                range.map(|ix| this.render_row(ix, focused, cx)).collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .size_full(),
                    ),
            )
            .children(self.problem.clone().map(|problem| {
                div()
                    .id("git-problem")
                    .max_h(px(160.))
                    .overflow_y_scroll()
                    .text_sm()
                    .text_color(danger)
                    .child(problem)
            }))
            .child(Textarea::new(&self.message))
            .child(
                Button::new("commit")
                    .primary()
                    .small()
                    .w_full()
                    .label("Commit")
                    .tooltip("Ctrl+Enter")
                    .loading(self.is_working())
                    .disabled(!self.can_commit(cx))
                    .on_click(cx.listener(|this, _, _, cx| this.request_commit(cx))),
            )
            .into_any_element()
    }
}

pub enum DiffEvent {
    Close,
    Open(PathBuf),
}

/// One changed file next to its last committed version.
pub struct DiffView {
    root: PathBuf,
    pub change: Change,
    /// An error says why there is nothing to show.
    pub lines: Option<Result<Rc<Vec<Line>>, SharedString>>,
    /// The longest line, which decides how far the view scrolls sideways.
    widest: usize,
    reading: Option<Task<()>>,
    scroll: UniformListScrollHandle,
}

impl EventEmitter<DiffEvent> for DiffView {}

/// Characters shown of a line.
const LINE_LIMIT: usize = 2_000;

impl DiffView {
    pub fn new(root: PathBuf, change: Change, cx: &mut Context<Self>) -> Self {
        let scroll = UniformListScrollHandle::new();
        let mut this = Self { root, change: change.clone(), lines: None, widest: 0, reading: None, scroll };
        this.read(change, cx);
        this
    }

    /// Reads the file again. The old lines stay until then.
    pub fn read(&mut self, change: Change, cx: &mut Context<Self>) {
        self.change = change.clone();
        let root = self.root.clone();
        let task = cx.background_spawn(async move {
            let mut lines = git::diff(&root, &change)?;
            for line in &mut lines {
                line.text = line.text.chars().take(LINE_LIMIT).collect::<String>().replace('\t', "    ");
            }
            let widest = (0..lines.len()).max_by_key(|ix| lines[*ix].text.chars().count()).unwrap_or(0);
            Ok::<_, String>((lines, widest))
        });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.lines = Some(match result {
                    Ok((lines, widest)) => {
                        this.widest = widest;
                        Ok(Rc::new(lines))
                    }
                    Err(e) => Err(e.into()),
                });
                cx.notify();
            });
        }));
    }

    fn render_line(line: &Line, ix: usize, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (mark, color) = match line.kind {
            LineKind::Same => (" ", None),
            LineKind::Added => ("+", Some(theme.success)),
            LineKind::Removed => ("-", Some(theme.danger)),
            LineKind::Gap => {
                return h_flex()
                    .h(px(LINE_HEIGHT))
                    .w_full()
                    .px_4()
                    .bg(theme.table_even)
                    .text_color(theme.muted_foreground)
                    .child("⋯")
                    .into_any_element();
            }
        };
        let number = |n: Option<usize>| {
            div()
                .w(px(48.))
                .flex_shrink_0()
                .text_right()
                .text_color(theme.muted_foreground)
                .child(n.map_or(String::new(), |n| n.to_string()))
        };
        h_flex()
            .id(ix)
            .h(px(LINE_HEIGHT))
            .min_w_full()
            .pr_4()
            .whitespace_nowrap()
            .when_some(color, |row, color| row.bg(color.opacity(0.14)))
            .child(number(line.old))
            .child(number(line.new))
            .child(div().w(px(28.)).flex_shrink_0().text_center().text_color(color.unwrap_or(theme.foreground)).child(mark))
            .child(div().flex_shrink_0().child(line.text.clone()))
            .into_any_element()
    }
}

const LINE_HEIGHT: f32 = 20.;

impl Render for DiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let lines = match &self.lines {
            Some(Ok(lines)) => lines.clone(),
            _ => Rc::default(),
        };
        let count = |kind| lines.iter().filter(|l| l.kind == kind).count();
        let (added, removed) = (count(LineKind::Added), count(LineKind::Removed));
        let title = match &self.change.old_path {
            Some(old) => format!("{old} → {}", self.change.path),
            None => self.change.path.clone(),
        };
        let notice = match &self.lines {
            None => Some("Reading…".into()),
            Some(Err(reason)) => Some(reason.clone()),
            Some(Ok(_)) => None,
        };
        let path = self.root.join(&self.change.path);
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .h(px(36.))
                    .px_3()
                    .gap_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().min_w_0().truncate().child(title))
                    .child(div().text_color(theme.success).child(format!("+{added}")))
                    .child(div().text_color(theme.danger).child(format!("−{removed}")))
                    .child(div().flex_1())
                    .when(self.change.kind != Kind::Deleted, |row| {
                        row.child(
                            Button::new("open-changed")
                                .ghost()
                                .small()
                                .label("Open file")
                                .on_click(cx.listener(move |_, _, _, cx| cx.emit(DiffEvent::Open(path.clone())))),
                        )
                    })
                    .child(
                        Button::new("close-diff")
                            .ghost()
                            .small()
                            .icon(LucideIcon::X)
                            .tooltip("Back to the query (Esc)")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DiffEvent::Close))),
                    ),
            )
            .child(match notice {
                Some(notice) => {
                    div().p_4().text_color(theme.muted_foreground).child(notice).into_any_element()
                }
                None => div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(theme.mono_font_size)
                    .vertical_scrollbar(&self.scroll)
                    .child(
                        uniform_list("diff-lines", lines.len(), move |range, _, cx| {
                            range.map(|ix| Self::render_line(&lines[ix], ix, cx)).collect::<Vec<_>>()
                        })
                        .with_width_from_item(Some(self.widest))
                        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                        .track_scroll(&self.scroll)
                        .size_full(),
                    )
                    .into_any_element(),
            })
    }
}
