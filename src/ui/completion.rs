//! Connects the completion logic to the editor.

use std::{cell::{Cell, RefCell}, ops::Range, rc::Rc, time::Duration};

use anyhow::Result;
use futures::future::join_all;
use gpui::{App, Entity, Task, Window};
use gpui_component::input::{CompletionProvider, Rope, RopeExt as _};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, CompletionTriggerKind, TextEdit,
};

use super::catalog::ServerCatalog;
use crate::complete::{self, SuggestionKind};

/// Where names come from. Shared with the tab, which updates it on connect and `USE`.
#[derive(Default)]
pub struct CompletionSource {
    pub catalog: Option<Entity<ServerCatalog>>,
    pub database: String,
}

pub struct SqlCompletion {
    source: Rc<RefCell<CompletionSource>>,
    /// The next request is for an edit that must close the menu instead of opening it.
    silent: Cell<bool>,
}

impl SqlCompletion {
    pub fn new(source: Rc<RefCell<CompletionSource>>) -> Self {
        Self { source, silent: Cell::new(false) }
    }
}

/// Text looked at on each side of the cursor, so huge scripts stay fast to type in.
const WINDOW: usize = 32 << 10;
/// Names not loaded by then are left out; the next keystroke gets them.
const PATIENCE: Duration = Duration::from_millis(1500);

/// A range of whole lines around the cursor.
fn excerpt(text: &Rope, offset: usize) -> Range<usize> {
    let line_start = |at: usize| text.line_start_offset(text.offset_to_point(at).row);
    let boundary = |mut at: usize| {
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        at
    };
    let start = line_start(boundary(offset.saturating_sub(WINDOW)));
    let end = boundary((offset + WINDOW).min(text.len()));
    // A single enormous line is cut at the window instead.
    if offset - start > 2 * WINDOW { boundary(offset - WINDOW)..end } else { start..end }
}

impl CompletionProvider for SqlCompletion {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        trigger: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let nothing = || Task::ready(Ok(CompletionResponse::Array(Vec::new())));
        if self.silent.take() {
            return nothing();
        }
        let window = excerpt(text, offset);
        let engine = self.source.borrow().catalog.as_ref().map(|c| c.read(cx).source.engine).unwrap_or_default();
        let Some(mut scope) = complete::analyze(engine, &text.slice(window.clone()).to_string(), offset - window.start) else {
            return nothing();
        };
        // Without a prefix the menu opens by itself only where a name is certain to follow.
        let asked = trigger.trigger_kind == CompletionTriggerKind::INVOKED;
        if !asked
            && scope.prefix.is_empty() && scope.qualifier.is_empty() && scope.place == complete::Place::Expression {
            return nothing();
        }
        let position = |at: usize| text.offset_to_position(window.start + at);
        let range = lsp_types::Range::new(position(scope.range.start), position(scope.range.end));
        let (catalog, database) = {
            let source = self.source.borrow();
            (source.catalog.clone(), source.database.clone())
        };
        let objects = catalog
            .as_ref()
            .filter(|_| !database.is_empty())
            .map(|c| c.update(cx, |c, cx| c.objects(&database, cx)));

        // Where a schema takes the place of a database, others are loaded only when they are mentioned.
        let schemas = catalog
            .as_ref()
            .filter(|_| engine.schema_is_database() && !database.is_empty())
            .map(|c| c.update(cx, |c, cx| c.databases(cx)));

        cx.spawn(async move |cx| {
            let deadline = cx.background_executor().timer(PATIENCE);
            if let Some(schemas) = &schemas
                && let futures::future::Either::Left((Ok(names), _)) =
                    futures::future::select(schemas.clone(), cx.background_executor().timer(PATIENCE / 3)).await
            {
                scope.schemas = names.to_vec();
            }
            let load = async {
                let mut objects = match objects {
                    Some(objects) => objects.await.unwrap_or_default(),
                    None => Rc::default(),
                };
                let own = objects.clone();
                if let Some(catalog) = &catalog {
                    let is = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
                    let mut others: Vec<&String> = scope.schemas.iter().filter(|s| !is(s, &database)).collect();
                    let needed = complete::schemas_needed(&scope);
                    others.retain(|s| needed.iter().any(|n| is(n, s)));
                    let loads = others.into_iter().map(|s| catalog.update(cx, |c, cx| c.objects(s, cx)));
                    for more in join_all(loads.collect::<Vec<_>>()).await.into_iter().flatten() {
                        objects = Rc::new(objects.iter().chain(more.iter()).cloned().collect());
                    }
                }
                let resolved: Vec<_> = complete::tables_needed(&scope)
                    .into_iter()
                    .filter_map(|table| Some((table, table.resolve(&objects)?.clone())))
                    .collect();
                let columns = match &catalog {
                    Some(catalog) => {
                        let loads = resolved.iter().map(|(_, object)| {
                            let database =
                                if engine.schema_is_database() { object.schema.to_string() } else { database.clone() };
                            catalog.update(cx, |c, cx| c.columns(&database, object, cx))
                        });
                        join_all(loads.collect::<Vec<_>>()).await
                    }
                    None => Vec::new(),
                };
                // Names of other schemas are only valid after their schema.
                let shown = if scope.qualifier.is_empty() { own } else { objects };
                (shown, resolved, columns)
            };
            futures::pin_mut!(load);
            let suggestions = match futures::future::select(load, deadline).await {
                futures::future::Either::Left(((objects, resolved, columns), _)) => {
                    let columns: Vec<_> = columns.into_iter().map(|c| c.unwrap_or_default()).collect();
                    let known: Vec<_> =
                        resolved.iter().zip(&columns).map(|((table, _), c)| (*table, c.as_slice())).collect();
                    complete::suggest(&scope, &objects, &known)
                }
                futures::future::Either::Right(_) => complete::suggest(&scope, &[], &[]),
            };
            let items = suggestions.into_iter().map(|s| CompletionItem {
                label: s.label,
                detail: Some(s.detail).filter(|d| !d.is_empty()),
                kind: Some(match s.kind {
                    SuggestionKind::Column => CompletionItemKind::FIELD,
                    SuggestionKind::Table => CompletionItemKind::STRUCT,
                    SuggestionKind::Procedure => CompletionItemKind::METHOD,
                    SuggestionKind::Function => CompletionItemKind::FUNCTION,
                    SuggestionKind::Schema => CompletionItemKind::MODULE,
                    SuggestionKind::Variable => CompletionItemKind::VARIABLE,
                    SuggestionKind::Keyword => CompletionItemKind::KEYWORD,
                }),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, s.insert))),
                ..Default::default()
            });
            Ok(CompletionResponse::Array(items.collect()))
        })
    }

    /// Always true, because an answer without items is what closes an open menu.
    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        // Pastes and new lines are not typing a name.
        self.silent.set(new_text.contains('\n') || new_text.chars().count() > 2);
        true
    }
}
