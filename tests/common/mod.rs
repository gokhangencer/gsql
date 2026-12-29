//! Drives a session the way a query tab does.
#![allow(dead_code)]

use futures::{StreamExt, channel::mpsc::Receiver, executor::block_on};
use gsql::{
    db::{
        Change, ConnectOptions, Engine, Event, MessageKind, Outcome, ResultSet, Session, catalog::DbColumn, rows_affected,
    },
    edit::{Edit, Target, source},
};

pub struct Conn {
    pub engine: Engine,
    pub session: Session,
    pub events: Receiver<Event>,
}

#[derive(Default)]
pub struct Output {
    pub sets: Vec<ResultSet>,
    pub info: Vec<String>,
    pub errors: Vec<String>,
    pub databases: Vec<String>,
    pub transactions: Vec<bool>,
    pub outcome: Option<Outcome>,
}

/// Connects and returns the `Connected` event too.
pub fn open(options: ConnectOptions) -> Result<(Conn, Event), String> {
    let engine = options.engine;
    let (session, mut events) = Session::open(options);
    match block_on(events.next()) {
        Some(Event::ConnectFailed(message)) => Err(message),
        Some(connected @ Event::Connected { .. }) => Ok((Conn { engine, session, events }, connected)),
        other => panic!("unexpected {other:?}"),
    }
}

impl Conn {
    pub fn run(&mut self, sql: &str) -> Output {
        self.session.run(sql.into(), 1);
        self.collect()
    }

    pub fn collect(&mut self) -> Output {
        let mut out = Output::default();
        while let Some(event) = block_on(self.events.next()) {
            match event {
                Event::ResultStarted(columns) => out.sets.push(ResultSet::new(columns)),
                Event::Rows(chunk) => {
                    out.sets.last_mut().unwrap().append(chunk, usize::MAX);
                }
                Event::Message { kind: MessageKind::Info, text } => out.info.push(text),
                Event::Message { kind: MessageKind::Error, text } => out.errors.push(text),
                Event::RowsAffected(rows) => out.info.push(rows_affected(rows)),
                Event::Database(name) => out.databases.push(name),
                Event::Transaction(open) => out.transactions.push(open),
                Event::Finished { outcome, .. } => {
                    out.outcome = Some(outcome);
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        out
    }
}

pub fn row(set: &ResultSet, row: usize) -> Vec<Option<&str>> {
    (0..set.columns.len()).map(|c| set.cell(row, c)).collect()
}

impl Conn {
    pub fn save(&mut self, changes: Vec<Change>) -> Result<Vec<Option<ResultSet>>, String> {
        assert!(self.session.save(changes));
        match block_on(self.events.next()) {
            Some(Event::Saved(result)) => result,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Copies the first row over the second through the editor's own statements, so every value makes
    /// the way from the screen back into the table. Then checks that a failure changes nothing.
    /// `table` has two rows with the key `id` 1 and 2, the first without NULLs.
    pub fn check_editing(&mut self, table: &str, columns: &[DbColumn]) {
        let engine = self.engine;
        let sql = format!("select * from {table} order by id");
        let out = self.run(&sql);
        assert_eq!(out.errors, Vec::<String>::new());
        let set = out.sets[0].clone();
        assert_eq!(set.rows(), 2);
        let target = Target::new(engine, &source(engine, &sql).unwrap(), columns, &set.columns).unwrap();
        let count = set.columns.len();
        assert_eq!(target.reloaded().count(), count);
        let current = |ix: usize| set.cell(1, ix);
        let edits: Vec<Edit> = (1..count).map(|ix| (ix, set.cell(0, ix))).collect();
        for (ix, value) in &edits {
            assert_eq!(target.refusal(*ix, *value), None, "{}", set.columns[*ix].name);
        }
        let change = target.change(current, &edits).unwrap();
        let stored = self.save(vec![change.clone()]).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(stored.len(), 1);
        assert_eq!(row(stored[0].as_ref().unwrap(), 0)[1..], row(&set, 0)[1..]);
        assert_eq!(row(stored[0].as_ref().unwrap(), 0)[0], Some("2"));
        // Saving what is already there is not an error.
        self.save(vec![change]).unwrap_or_else(|e| panic!("{e}"));
        let after = self.run(&sql);
        assert_eq!(row(&after.sets[0], 1)[1..], row(&set, 0)[1..]);
        assert_eq!(after.transactions, Vec::<bool>::new(), "no transaction stays open");

        // The first statement works, the second does not find its row or violates the key.
        let clear = target.change(current, &(1..count).map(|ix| (ix, None)).collect::<Vec<_>>()).unwrap();
        let gone = target.change(|_| Some("99"), &[(0, Some("98"))]).unwrap();
        let duplicate = target.change(current, &[(0, Some("1"))]).unwrap();
        for bad in [gone, duplicate] {
            let error = self.save(vec![clear.clone(), bad]).unwrap_err();
            assert!(error.contains("Nothing was saved"), "{error}");
            let after = self.run(&sql);
            assert_eq!(row(&after.sets[0], 1)[1..], row(&set, 0)[1..], "{error}");
        }
        let cleared = self.save(vec![clear]).unwrap();
        assert!(row(cleared[0].as_ref().unwrap(), 0)[1..].iter().all(Option::is_none));

        // A new row with all values, one with nothing but its key, and both deleted again.
        let mut values: Vec<Edit> = vec![(0, Some("3"))];
        values.extend((1..count).map(|ix| (ix, set.cell(0, ix))));
        let (full, bare) = (target.insert(&values).unwrap(), target.insert(&[(0, Some("4"))]).unwrap());
        let added = self.save(vec![full, bare]).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(row(added[0].as_ref().unwrap(), 0)[1..], row(&set, 0)[1..]);
        assert_eq!(row(added[1].as_ref().unwrap(), 0)[0], Some("4"));
        let delete = |id: &'static str| target.delete(|_| Some(id)).unwrap();
        assert!(self.save(vec![delete("3"), delete("99")]).is_err());
        assert_eq!(self.run(&sql).sets[0].rows(), 4, "nothing was deleted");
        assert_eq!(self.save(vec![delete("3"), delete("4")]).unwrap().len(), 2);
        assert_eq!(self.run(&sql).sets[0].rows(), 2);
    }
}

impl Conn {
    /// Adds two rows to an empty table `(id <numbered by the server>, name)` and reads back their numbers.
    pub fn check_numbering(&mut self, table: &str, columns: &[DbColumn]) {
        assert!(columns[0].automatic && !columns[1].automatic, "{columns:?}");
        let sql = format!("select * from {table}");
        let set = self.run(&sql).sets[0].clone();
        let target = Target::new(self.engine, &source(self.engine, &sql).unwrap(), columns, &set.columns).unwrap();
        let changes = vec![target.insert(&[(1, Some("a"))]).unwrap(), target.insert(&[]).unwrap()];
        let added = self.save(changes).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(row(added[0].as_ref().unwrap(), 0), [Some("1"), Some("a")]);
        assert_eq!(row(added[1].as_ref().unwrap(), 0), [Some("2"), None]);
        self.save(vec![target.delete(|_| Some("1")).unwrap()]).unwrap();
        assert_eq!(self.run(&sql).sets[0].rows(), 1);
    }
}
