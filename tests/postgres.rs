//! Runs against a real PostgreSQL 11 or later:
//! `GSQL_TEST_PG=host:port GSQL_TEST_PG_PASSWORD=... cargo test --test postgres -- --ignored`

mod common;

use std::time::{Duration, Instant};

use common::{Conn, open, row};
use futures::executor::block_on;
use gsql::db::{
    Auth, ConnectOptions, Engine, Event, Outcome,
    catalog::{Catalog, ObjectKind},
};

fn options() -> ConnectOptions {
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    ConnectOptions {
        engine: Engine::Postgres,
        server: var("GSQL_TEST_PG"),
        database: String::new(),
        auth: Auth::Sql { user: "postgres".into(), password: var("GSQL_TEST_PG_PASSWORD") },
        encrypt: true,
        trust_cert: false,
    }
}

fn connect() -> Conn {
    let (conn, connected) = open(options()).unwrap();
    let Event::Connected { database, spid, version } = connected else { unreachable!() };
    assert!(database == "postgres" && spid > 0 && version.starts_with(|c: char| c.is_ascii_digit()), "{version}");
    conn
}

#[test]
#[ignore = "needs GSQL_TEST_PG"]
fn connects_with_and_without_encryption() {
    let sql = "select ssl::text from pg_stat_ssl where pid = pg_backend_pid()";
    assert_eq!(connect().run(sql).sets[0].cell(0, 0), Some("true"));
    let (mut plain, _) = open(ConnectOptions { encrypt: false, ..options() }).unwrap();
    assert_eq!(plain.run(sql).sets[0].cell(0, 0), Some("false"));

    let failure = |o: ConnectOptions| open(o).err().unwrap();
    let wrong = Auth::Sql { user: "postgres".into(), password: "wrong".into() };
    assert!(failure(ConnectOptions { auth: wrong, ..options() }).contains("28P01"));
    assert!(failure(ConnectOptions { database: "no such db".into(), ..options() }).contains("3D000"));
    assert!(failure(ConnectOptions { server: "127.0.0.1:1".into(), ..options() }).contains("Cannot reach"));
    assert!(failure(ConnectOptions { auth: Auth::Windows, ..options() }).contains("not supported"));
}

#[test]
#[ignore = "needs GSQL_TEST_PG"]
fn shows_values_as_the_server_writes_them() {
    let out = connect().run(
        r#"select 1::int2, -5::int8, 1.50::numeric(9,2), 0.1::float8, true, false, null, '', 'çğıİ', '\x00ff'::bytea,
            '2024-02-29'::date, '2024-02-29 13:14:15.5'::timestamp, array[1,2], '{"a": 1}'::jsonb, 't'::text;
          select 1 as a, 2 as a; select from generate_series(1, 3);"#,
    );
    assert_eq!(out.errors, Vec::<String>::new());
    let expected = [
        "1", "-5", "1.50", "0.1", "true", "false", "NULL", "", "çğıİ", r"\x00ff", "2024-02-29", "2024-02-29 13:14:15.5",
        "{1,2}", "{\"a\": 1}", "t",
    ];
    assert_eq!(row(&out.sets[0], 0).iter().map(|v| v.unwrap_or("NULL")).collect::<Vec<_>>(), expected);
    let numeric: Vec<bool> = out.sets[0].columns.iter().map(|c| c.numeric).collect();
    assert_eq!(numeric[..5], [true, true, true, true, false]);
    assert_eq!(out.sets.len(), 3);
    assert_eq!(out.info, ["(1 row affected)", "(1 row affected)", "(3 rows affected)"]);
}

#[test]
#[ignore = "needs GSQL_TEST_PG"]
fn runs_scripts_statement_by_statement() {
    let mut c = connect();
    let out = c.run(
        "create temp table t (a int);\ninsert into t values (1), (2);\n\
         do $$ begin raise notice 'hi; there'; end $$;\nselect * from t;\n\nselect\n  nope from t;\ninsert into t values (3);",
    );
    assert_eq!(out.outcome, Some(Outcome::Failed));
    assert_eq!(out.info, ["CREATE TABLE", "(2 rows affected)", "NOTICE: hi; there", "DO", "(2 rows affected)"]);
    assert_eq!(out.errors.len(), 1);
    assert!(out.errors[0].starts_with("ERROR 42703, Line 7\n"), "{}", out.errors[0]);
    // The statement after the error did not run, and the earlier ones were kept.
    assert_eq!(c.run("select count(*) from t").sets[0].cell(0, 0), Some("2"));

    let out = c.run("copy t to stdout; copy t from stdin; ");
    assert_eq!((out.sets[0].rows(), out.sets[0].cell(1, 0)), (2, Some("2")));
    assert_eq!(out.outcome, Some(Outcome::Failed), "COPY FROM STDIN is refused");
    assert_eq!(c.run("vacuum; select 1").outcome, Some(Outcome::Success), "not wrapped in a transaction");
}

#[test]
#[ignore = "needs GSQL_TEST_PG"]
fn reports_transactions() {
    let mut c = connect();
    assert_eq!(c.run("begin; select 1").transactions, [true]);
    assert_eq!(c.run("select nope").transactions, Vec::<bool>::new(), "a failed transaction is still open");
    assert_eq!(c.run("rollback").transactions, [false]);
}

#[test]
#[ignore = "needs GSQL_TEST_PG"]
fn cancels_waiting_and_streaming_statements() {
    let mut c = connect();
    for sql in ["select pg_sleep(30); select 1", "select repeat('x', 100) from generate_series(1, 100000000)"] {
        let started = Instant::now();
        c.session.run(sql.into(), 1);
        std::thread::sleep(Duration::from_millis(300));
        c.session.cancel();
        let out = c.collect();
        assert_eq!((out.outcome, out.errors.len()), (Some(Outcome::Cancelled), 0), "{sql}");
        assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
        assert_eq!(c.run("select 7").sets[0].cell(0, 0), Some("7"), "the session is still usable");
    }
}

#[test]
#[ignore = "needs GSQL_TEST_PG"]
fn notices_a_lost_connection() {
    let mut c = connect();
    let mut other = connect();
    c.session.run("select pg_backend_pid(), pg_sleep(0)".into(), 1);
    let pid = c.collect().sets[0].cell(0, 0).unwrap().to_string();
    other.run(&format!("select pg_terminate_backend({pid})"));
    let out = c.run("select 1");
    assert_eq!((out.outcome, out.errors.len()), (Some(Outcome::Failed), 1), "{:?}", out.errors);
}

#[test]
#[ignore = "needs GSQL_TEST_PG"]
fn streams_large_results() {
    let started = Instant::now();
    let out = connect().run("select i, 'row ' || i, now() from generate_series(1, 1000000) i");
    assert_eq!((out.sets[0].rows(), out.sets[0].cell(999_999, 1)), (1_000_000, Some("row 1000000")));
    eprintln!("1M rows in {:?}", started.elapsed());
}

#[test]
#[ignore = "needs GSQL_TEST_PG"]
fn reads_metadata_across_databases() {
    let mut c = connect();
    let db = format!("gsql_test_\"{}", std::process::id());
    let quoted = Engine::Postgres.quote(&db);
    assert_eq!(c.run(&format!("create database {quoted}")).errors, Vec::<String>::new());
    let result = std::panic::catch_unwind(|| {
        let (mut own, _) = open(ConnectOptions { database: db.clone(), ..options() }).unwrap();
        let out = own.run(
            "create schema app;
             create table app.\"Item\" (id int primary key, name varchar(50), price numeric(9,2) not null);
             create view cheap as select id from app.\"Item\";
             create procedure do_it() language sql as 'select 1';
             create function many() returns setof int language sql as 'select 1';",
        );
        assert_eq!(out.errors, Vec::<String>::new());
        let catalog = Catalog::new(options());
        assert!(block_on(catalog.databases()).unwrap().contains(&db));
        let (system, objects): (Vec<_>, Vec<_>) =
            block_on(catalog.objects(&db)).unwrap().into_iter().partition(|o| o.system);
        assert!(system.iter().any(|o| &*o.name == "pg_class"));
        let names: Vec<_> = objects.iter().map(|o| (&*o.schema, &*o.name, o.kind)).collect();
        let expected = [
            ("app", "Item", ObjectKind::Table),
            ("public", "cheap", ObjectKind::View),
            ("public", "do_it", ObjectKind::Procedure),
            ("public", "many", ObjectKind::TableFunction),
        ];
        assert_eq!(names, expected);
        let columns = block_on(catalog.columns(&db, &objects[0])).unwrap();
        let columns: Vec<_> = columns.iter().map(|c| (&*c.name, &*c.ty, c.nullable, c.primary_key)).collect();
        let expected = [
            ("id", "integer", false, true),
            ("name", "character varying(50)", true, false),
            ("price", "numeric(9,2)", false, false),
        ];
        assert_eq!(columns, expected);
        // Definitions must run again as they are.
        for object in &objects[1..] {
            let source = block_on(catalog.definition(&db, object)).unwrap().unwrap();
            assert!(source.starts_with("CREATE OR REPLACE"), "{source}");
            assert_eq!(own.run(&source).errors, Vec::<String>::new());
        }
        assert!(block_on(catalog.objects("no such db")).is_err());
        assert!(block_on(catalog.objects("postgres")).unwrap().iter().all(|o| &*o.name != "cheap"));
    });
    // Also ends the idle metadata connection.
    let out = c.run(&format!("drop database {quoted} with (force)"));
    assert_eq!(out.errors, Vec::<String>::new());
    result.unwrap();
}

#[test]
#[ignore = "needs GSQL_TEST_PG"]
fn saves_edited_rows() {
    let mut c = connect();
    let name = format!("gsql_edit_{}", std::process::id());
    let sql = format!(
        "create table {name} (id int primary key, n numeric, f float8, b bool, t text, v varchar(9), by bytea, d date,
             ts timestamp, tz timestamptz, iv interval, u uuid, j jsonb, a int[], r int4range, ip inet);
         insert into {name} values (1, -1.50, 0.1, true, E'O''Neil \\\\ ş\\n', '', '\\x00ff', '2024-02-03', '2024-02-03 10:11:12.123456',
             '2024-02-03 10:11:12+03', '1 day 02:03', '6F9619FF-8B86-D011-B42D-00C04FC964FF', '{{\"a\": \"b\\\\\"}}', '{{1,NULL}}', '[1,5)', '10.0.0.1');
         insert into {name} (id) values (2)"
    );
    assert_eq!(c.run(&sql).errors, Vec::<String>::new());
    let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let catalog = Catalog::new(options());
        let objects = block_on(catalog.objects("postgres")).unwrap();
        let object = objects.iter().find(|o| *o.name == *name).unwrap();
        let columns = block_on(catalog.columns("postgres", object)).unwrap();
        c.check_editing(&name, &columns);
        c.run("set standard_conforming_strings = off");
        c.run(&format!("update {name} set t = 'x' where id = 2"));
        c.check_editing(&name, &columns);

        for kind in ["serial", "int generated always as identity"] {
            let numbered = format!("{name}_n");
            assert_eq!(c.run(&format!("create table {numbered} (id {kind}, name text)")).errors, Vec::<String>::new());
            let catalog = Catalog::new(options());
            let objects = block_on(catalog.objects("postgres")).unwrap();
            let object = objects.iter().find(|o| *o.name == *numbered).unwrap();
            let columns = block_on(catalog.columns("postgres", object)).unwrap();
            c.check_numbering(&numbered, &columns);
            assert_eq!(c.run(&format!("drop table {numbered}")).errors, Vec::<String>::new());
        }
    }));
    assert_eq!(connect().run(&format!("drop table if exists {name}_n; drop table {name}")).errors, Vec::<String>::new());
    check.unwrap();
}
