//! Runs against a real Oracle database. The user must be allowed to create tables and procedures;
//! everything made is named `SQLNOOK_TEST_*` and dropped again:
//! `SQLNOOK_TEST_ORACLE=host:port/service SQLNOOK_TEST_ORACLE_USER=... SQLNOOK_TEST_ORACLE_PASSWORD=... cargo test --test oracle -- --ignored`

mod common;

use std::time::{Duration, Instant};

use common::{Conn, open, row};
use futures::executor::block_on;
use sqlnook::db::structure::{Content, IndexKind};
use sqlnook::db::{
    Auth, ConnectOptions, Engine, Event, Outcome,
    catalog::{Catalog, ObjectKind},
};

fn options() -> ConnectOptions {
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    ConnectOptions {
        engine: Engine::Oracle,
        server: var("SQLNOOK_TEST_ORACLE"),
        database: String::new(),
        auth: Auth::Sql { user: var("SQLNOOK_TEST_ORACLE_USER"), password: var("SQLNOOK_TEST_ORACLE_PASSWORD") },
        encrypt: false,
        trust_cert: false,
    }
}

/// Returns the connection and its schema.
fn connect() -> (Conn, String) {
    let (conn, connected) = open(options()).unwrap();
    let Event::Connected { database, spid, version } = connected else { unreachable!() };
    assert!(!database.is_empty() && spid > 0 && version.contains('.'), "{version}");
    (conn, database)
}

fn none() -> Vec<String> {
    Vec::new()
}

#[test]
#[ignore = "needs SQLNOOK_TEST_ORACLE"]
fn formats_values() {
    let out = connect().0.run(
        "select 1, -1.50, 12345678901234567890123456789012345678, null, 'çğıİ', hextoraw('00FF'), date '2024-02-29',
            timestamp '2024-02-29 13:14:15.5', to_clob('text'), cast(0.5 as binary_double) from dual",
    );
    assert_eq!(out.errors, none());
    let values: Vec<_> = row(&out.sets[0], 0).iter().map(|v| v.unwrap_or("NULL").to_string()).collect();
    assert_eq!(values[..7], ["1", "-1.5", "12345678901234567890123456789012345678", "NULL", "çğıİ", "00FF", "2024-02-29 00:00:00"]);
    assert!(values[7].starts_with("2024-02-29 13:14:15.5"), "{}", values[7]);
    assert_eq!(values[8..], ["text", "0.5"]);
    assert!(out.sets[0].columns[0].numeric && !out.sets[0].columns[4].numeric);
}

#[test]
#[ignore = "needs SQLNOOK_TEST_ORACLE"]
fn reports_errors_output_and_implicit_transactions() {
    let (mut c, _) = connect();
    let out = c.run("select 1 from dual;\nselect\nnope\nfrom dual;\nselect 2 from dual");
    assert_eq!((out.sets.len(), out.outcome), (1, Some(Outcome::Failed)), "stops at the error");
    assert!(out.errors[0].starts_with("Error ORA-00904, Line 3"), "{:?}", out.errors);

    let out = c.run("begin dbms_output.put_line('one'); dbms_output.put_line('two'); end;\n/\nselect 1 from dual");
    assert_eq!((out.errors.clone(), out.sets.len()), (none(), 1));
    assert!(out.info.contains(&"one\ntwo".to_string()), "{:?}", out.info);

    let table = format!("SQLNOOK_TEST_T{}", std::process::id());
    assert_eq!(c.run(&format!("create table {table} (a int)")).errors, none());
    let insert = c.run(&format!("insert into {table} values (1)"));
    let rollback = c.run("rollback");
    assert_eq!(c.run(&format!("drop table {table} purge")).errors, none());
    assert_eq!((insert.info, insert.transactions), (vec!["(1 row affected)".to_string()], vec![true]));
    assert_eq!(rollback.transactions, [false]);
}

#[test]
#[ignore = "needs SQLNOOK_TEST_ORACLE"]
fn cancels_and_keeps_the_connection() {
    let (mut c, _) = connect();
    c.session.run("select count(*) from all_objects a, all_objects b, all_objects c".into(), 1);
    std::thread::sleep(Duration::from_millis(500));
    let started = Instant::now();
    c.session.cancel();
    let out = c.collect();
    assert_eq!((out.outcome, out.errors), (Some(Outcome::Cancelled), none()));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(c.run("select 7 from dual").sets[0].cell(0, 0), Some("7"));
}

#[test]
#[ignore = "needs SQLNOOK_TEST_ORACLE"]
fn streams_many_rows() {
    let started = Instant::now();
    let out = connect().0.run("select level, 'row ' || level from dual connect by level <= 100000");
    assert_eq!((out.errors, out.sets[0].rows()), (none(), 100_000));
    assert_eq!(out.sets[0].cell(99_999, 1), Some("row 100000"));
    println!("100k rows in {:?}", started.elapsed());
}

#[test]
#[ignore = "needs SQLNOOK_TEST_ORACLE"]
fn reads_metadata() {
    let (mut c, schema) = connect();
    let (table, package) = (format!("SQLNOOK_TEST_M{}", std::process::id()), format!("SQLNOOK_TEST_P{}", std::process::id()));
    let made = c.run(&format!(
        "create table {table} (id number(9) primary key, name varchar2(20 char) not null, price number(9,2));
         create package {package} as procedure p; end;\n/
         create package body {package} as procedure p is begin null; end; end;\n/"
    ));
    let broken = c.run(&format!("create or replace package body {package} as\nbroken; end;"));
    let catalog = Catalog::new(options());
    let read = block_on(async {
        let databases = catalog.databases().await?;
        let objects = catalog.objects(&schema).await?;
        let find = |name: &str| objects.iter().find(|o| *o.name == *name).cloned().ok_or(format!("no {name}"));
        let (t, p) = (find(&table)?, find(&package)?);
        let columns = catalog.columns(&schema, &t).await?;
        let source = catalog.definition(&schema, &p).await?;
        Ok::<_, String>((databases, t.kind, p.kind, columns, source))
    });
    let structure = block_on(catalog.structure(&schema, None));
    let dropped = c.run(&format!("drop package {package}; drop table {table} purge;"));
    assert_eq!((made.errors, dropped.errors), (none(), none()));
    assert!(broken.errors[0].contains("compilation errors") && broken.errors[0].contains("line 2"), "{:?}", broken.errors);
    let (databases, table_kind, package_kind, columns, source) = read.unwrap();
    assert_eq!(databases[0], schema);
    assert_eq!((table_kind, package_kind), (ObjectKind::Table, ObjectKind::Package));
    let columns: Vec<_> = columns.iter().map(|c| (&*c.name, &*c.ty, c.nullable, c.primary_key)).collect();
    assert_eq!(columns, [
        ("ID", "NUMBER(9)", false, true),
        ("NAME", "VARCHAR2(20 CHAR)", false, false),
        ("PRICE", "NUMBER(9,2)", true, false)
    ]);
    let structure = structure.unwrap();
    let content = |name: &str| &structure.objects.iter().find(|o| o.name == name).unwrap().content;
    let Content::Table(read) = content(&table) else { panic!("{table} is no table") };
    assert_eq!((read.columns.len(), read.indexes.len(), read.checks.len()), (3, 1, 0), "{read:?}");
    assert_eq!((read.indexes[0].kind, &*read.indexes[0].columns[0].0), (IndexKind::Primary, "ID"));
    let Content::Source(Some(body)) = content(&package) else { panic!("{package} has no source") };
    assert!(body.to_lowercase().contains("package body"), "{body}");
    let source = source.unwrap();
    assert!(source.contains("PACKAGE BODY") && source.trim_end().ends_with("\n/"), "{source}");
}
