//! Loaded metadata of one server, shared by the explorer and all tabs connected to it.

use std::{collections::HashMap, hash::Hash, rc::Rc};

use futures::{FutureExt as _, future::Shared};
use gpui::{Context, SharedString, Task};

use crate::db::{
    ConnectOptions,
    catalog::{Catalog, DbColumn, DbObject},
};

pub type Loaded<T> = Result<Rc<Vec<T>>, SharedString>;
/// Await it for the value, or `peek` to see whether it has arrived.
pub type Load<T> = Shared<Task<Loaded<T>>>;

pub struct ServerCatalog {
    pub source: Catalog,
    databases: HashMap<(), Load<String>>,
    objects: HashMap<String, Load<DbObject>>,
    /// Columns are loaded per object, since a large database has far too many to keep.
    columns: HashMap<(String, i64), Load<DbColumn>>,
}

impl ServerCatalog {
    pub fn new(options: ConnectOptions) -> Self {
        Self {
            source: Catalog::new(options),
            databases: HashMap::new(),
            objects: HashMap::new(),
            columns: HashMap::new(),
        }
    }

    pub fn databases(&mut self, cx: &mut Context<Self>) -> Load<String> {
        let source = self.source.clone();
        load(&mut self.databases, (), async move { source.databases().await }, cx)
    }

    pub fn objects(&mut self, database: &str, cx: &mut Context<Self>) -> Load<DbObject> {
        let (source, db) = (self.source.clone(), database.to_string());
        load(&mut self.objects, database.to_string(), async move { source.objects(&db).await }, cx)
    }

    pub fn columns(&mut self, database: &str, object: &DbObject, cx: &mut Context<Self>) -> Load<DbColumn> {
        let (source, db) = (self.source.clone(), database.to_string());
        let (key, object) = ((database.to_string(), object.id), object.clone());
        load(&mut self.columns, key, async move { source.columns(&db, &object).await }, cx)
    }

    /// Forgets everything; what is still visible loads again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.databases.clear();
        self.objects.clear();
        self.columns.clear();
        cx.notify();
    }
}

/// Returns the running or finished load for `key`, starting it on first use. Failures are retried
/// on the next refresh. Observers are notified when the value arrives.
fn load<K: Eq + Hash, T: 'static>(
    map: &mut HashMap<K, Load<T>>,
    key: K,
    fetch: impl Future<Output = Result<Vec<T>, String>> + 'static,
    cx: &mut Context<ServerCatalog>,
) -> Load<T> {
    map.entry(key)
        .or_insert_with(|| {
            let task = cx.spawn(async move |_, _| fetch.await.map(Rc::new).map_err(SharedString::from)).shared();
            let done = task.clone();
            cx.spawn(async move |this, cx| {
                let _ = done.await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
            task
        })
        .clone()
}
