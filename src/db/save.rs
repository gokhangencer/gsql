//! Stores edited rows: all of them in one transaction, or none.

use futures::{StreamExt, channel::mpsc};

use super::{
    Event, EventSender, MessageKind, ResultSet, emit,
    engine::Engine,
    script::{Cancel, End},
};

/// One edited row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// Must change exactly one row, or everything is undone.
    pub statement: String,
    /// Reads the row again, because the server may have rounded or completed what was entered.
    /// `None` when there is nothing to read or no way to find the row.
    pub reload: Option<String>,
}

/// Runs single statements on a session.
pub(crate) trait Steps: Send {
    const ENGINE: Engine;

    fn step(&mut self, sql: &str, cancel: &mut Cancel, events: EventSender) -> impl Future<Output = End> + Send;
}

#[derive(Default)]
struct Answer {
    set: Option<ResultSet>,
    affected: Option<u64>,
    info: Option<String>,
    error: Option<String>,
    transaction: Option<bool>,
}

enum Problem {
    /// The connection still works, so the changes can be undone.
    Failed(String),
    Lost(String),
}

const CANCELLED: &str = "Saving was cancelled.";

/// Returns false when the connection is gone, after saying so.
pub(crate) async fn run<S: Steps>(steps: &mut S, changes: &[Change], cancel: &mut Cancel, events: &mut EventSender) -> bool {
    let mut open = false;
    let result = store(steps, changes, cancel, &mut open).await;
    let (result, lost) = match result {
        Ok(rows) => (Ok(rows), None),
        Err(Problem::Failed(reason)) => {
            let undo = match S::ENGINE {
                // An error may have rolled back already.
                Engine::SqlServer => "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;",
                _ => "ROLLBACK",
            };
            match step(steps, undo, &mut cancel.never(), &mut open).await {
                Ok(_) => (Err(format!("{reason}\nNothing was saved.")), None),
                Err(Problem::Failed(e)) => (Err(format!("{reason}\nUndoing the other changes failed too: {e}")), None),
                Err(Problem::Lost(e)) => (Err(format!("{reason}\nNothing was saved.")), Some(e)),
            }
        }
        Err(Problem::Lost(reason)) => (Err(reason.clone()), Some(reason)),
    };
    if open {
        emit(events, Event::Transaction(true)).await;
    }
    emit(events, Event::Saved(result)).await;
    match lost {
        Some(reason) => {
            emit(events, Event::Disconnected(reason)).await;
            false
        }
        None => true,
    }
}

async fn store<S: Steps>(
    steps: &mut S,
    changes: &[Change],
    cancel: &mut Cancel,
    open: &mut bool,
) -> Result<Vec<Option<ResultSet>>, Problem> {
    let begin = match S::ENGINE {
        Engine::SqlServer => Some("BEGIN TRANSACTION;"),
        Engine::Postgres => Some("BEGIN"),
        Engine::MySql => Some("START TRANSACTION"),
        // Every change starts one there.
        Engine::Oracle => None,
    };
    if let Some(begin) = begin {
        step(steps, begin, cancel, open).await?;
    }
    let mut rows = Vec::with_capacity(changes.len());
    for change in changes {
        let mut returned = None;
        let changed = match S::ENGINE {
            Engine::SqlServer => {
                // Asked for explicitly, because SET NOCOUNT ON hides the usual count.
                let answer = step(steps, &format!("{}\nSELECT @@ROWCOUNT;", change.statement), cancel, open).await?;
                answer.set.and_then(|set| set.cell(0, 0)?.parse().ok())
            }
            _ => {
                let answer = step(steps, &change.statement, cancel, open).await?;
                let matched = || {
                    // MySQL does not count a row that already had the new values, but mentions it as
                    // "Rows matched: 1  Changed: 0", in the language of the server.
                    let info = answer.info.as_deref().filter(|_| S::ENGINE == Engine::MySql)?;
                    info.split(|c: char| !c.is_ascii_digit()).find(|n| !n.is_empty())?.parse().ok()
                };
                let changed = answer.affected.filter(|n| *n > 0).or_else(matched);
                // From RETURNING.
                returned = answer.set;
                changed
            }
        };
        match changed {
            Some(1) => {}
            None | Some(0) => {
                return Err(Problem::Failed(format!(
                    "A row no longer exists or has another key now. Run the query again.\n{}",
                    change.statement
                )));
            }
            Some(n) => {
                return Err(Problem::Failed(format!("One change would have affected {n} rows.\n{}", change.statement)));
            }
        }
        rows.push(match &change.reload {
            Some(reload) => step(steps, reload, cancel, open).await?.set,
            None => returned,
        });
    }
    let commit = match S::ENGINE {
        // With SET IMPLICIT_TRANSACTIONS ON there are two to finish.
        Engine::SqlServer => "WHILE @@TRANCOUNT > 0 COMMIT TRANSACTION;",
        _ => "COMMIT",
    };
    if cancel.is_requested() {
        return Err(Problem::Failed(CANCELLED.into()));
    }
    // From here on the outcome belongs to the server; a cancel could leave it unknown.
    step(steps, commit, &mut cancel.never(), open).await.map_err(|problem| match problem {
        Problem::Lost(e) => Problem::Lost(format!(
            "The connection was lost while saving: {e}\nRun the query again to see whether the changes were stored."
        )),
        failed => failed,
    })?;
    Ok(rows)
}

/// Runs one statement and collects what it returns instead of showing it.
async fn step<S: Steps>(steps: &mut S, sql: &str, cancel: &mut Cancel, open: &mut bool) -> Result<Answer, Problem> {
    let (sender, mut receiver) = mpsc::channel(super::EVENT_QUEUE);
    let collect = async {
        let mut answer = Answer::default();
        while let Some(event) = receiver.next().await {
            match event {
                // The last one counts; a trigger may return others before it.
                Event::ResultStarted(columns) => answer.set = Some(ResultSet::new(columns)),
                Event::Rows(chunk) => {
                    answer.set.get_or_insert_default().append(chunk, usize::MAX);
                }
                Event::RowsAffected(rows) => answer.affected = Some(rows),
                // The first one; warnings follow.
                Event::Message { kind: MessageKind::Info, text } => {
                    answer.info.get_or_insert(text);
                }
                Event::Message { kind: MessageKind::Error, text } => {
                    answer.error.get_or_insert(text);
                }
                Event::Transaction(open) => answer.transaction = Some(open),
                _ => {}
            }
        }
        answer
    };
    let (end, answer) = futures::join!(steps.step(sql, cancel, sender), collect);
    *open = answer.transaction.unwrap_or(*open);
    match (end, answer.error) {
        (End::Ok, None) => Ok(Answer { error: None, ..answer }),
        (End::Cancelled, _) => Err(Problem::Failed(CANCELLED.into())),
        (End::Lost { reason, .. }, _) => Err(Problem::Lost(reason)),
        (_, error) => Err(Problem::Failed(format!("{}\n{sql}", error.unwrap_or_else(|| "The statement failed.".into())))),
    }
}
