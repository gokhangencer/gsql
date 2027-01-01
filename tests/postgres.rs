//! Runs against a real PostgreSQL 11 or later:
//! `SQLNOOK_TEST_PG=host:port SQLNOOK_TEST_PG_PASSWORD=... cargo test --test postgres -- --ignored`

mod common;

use std::time::{Duration, Instant};

use common::{Conn, open, row};
use futures::executor::block_on;
use sqlnook::db::{
    Auth, ConnectOptions, Engine, Event, Outcome,
    catalog::{Catalog, ObjectKind},
};

fn options() -> ConnectOptions {
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    ConnectOptions {
        engine: Engine::Postgres,
        server: var("SQLNOOK_TEST_PG"),
        database: String::new(),
        auth: Auth::Sql { user: "postgres".into(), password: var("SQLNOOK_TEST_PG_PASSWORD") },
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
#[ignore = "needs SQLNOOK_TEST_PG"]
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
#[ignore = "needs SQLNOOK_TEST_PG"]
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
#[ignore = "needs SQLNOOK_TEST_PG"]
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
#[ignore = "needs SQLNOOK_TEST_PG"]
fn reports_transactions() {
    let mut c = connect();
    assert_eq!(c.run("begin; select 1").transactions, [true]);
    assert_eq!(c.run("select nope").transactions, Vec::<bool>::new(), "a failed transaction is still open");
    assert_eq!(c.run("rollback").transactions, [false]);
}

#[test]
#[ignore = "needs SQLNOOK_TEST_PG"]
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
#[ignore = "needs SQLNOOK_TEST_PG"]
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
#[ignore = "needs SQLNOOK_TEST_PG"]
fn streams_large_results() {
    let started = Instant::now();
    let out = connect().run("select i, 'row ' || i, now() from generate_series(1, 1000000) i");
    assert_eq!((out.sets[0].rows(), out.sets[0].cell(999_999, 1)), (1_000_000, Some("row 1000000")));
    eprintln!("1M rows in {:?}", started.elapsed());
}

#[test]
#[ignore = "needs SQLNOOK_TEST_PG"]
fn reads_metadata_across_databases() {
    let mut c = connect();
    let db = format!("sqlnook_test_\"{}", std::process::id());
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
#[ignore = "needs SQLNOOK_TEST_PG"]
fn saves_edited_rows() {
    let mut c = connect();
    let name = format!("sqlnook_edit_{}", std::process::id());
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

#[test]
#[ignore = "needs SQLNOOK_TEST_PG"]
fn scripts_recreate_a_database_and_designs_change_tables() {
    use sqlnook::db::{ddl::ScriptOptions, design::{self, ColumnDesign}};
    let mut c = connect();
    let names = ["a", "b"].map(|n| format!("sqlnook_ddl_{n}_{}", std::process::id()));
    for db in &names {
        assert_eq!(c.run(&format!("create database {db}")).errors, Vec::<String>::new());
    }
    let result = std::panic::catch_unwind(|| {
        let [mut a, mut b] = names.each_ref().map(|db| open(ConnectOptions { database: db.clone(), ..options() }).unwrap().0);
        let out = a.run(
            r#"create schema app; create type app.mood as enum ('happy', 'it''s'); create domain code as varchar(9) not null check (value <> '');
             create type pair as (x int, "Y" text); create sequence numbers as bigint start with 5 increment by 2 cache 3 cycle;
             create function tax(x numeric) returns numeric language sql immutable as 'select x * 0.2';
             create table keeper (id serial primary key, boss int references keeper, name text collate "C" not null unique);
             create table app."Animal" (id bigint generated by default as identity (start with 7), part int, mood app.mood default 'happy', c code,
                keeper int references keeper on delete set null deferrable, price numeric(9,2) default tax(5) constraint positive check (price > 0),
                twice numeric generated always as (price * 2) stored, tags text[] default '{}', n bigint default nextval('numbers'),
                constraint pk_animal primary key (part, id));
             create index on app."Animal" (lower(c::text)) where price > 1;
             comment on table app."Animal" is 'It''s'; comment on column app."Animal".price is 'Price ş';
             create table parted (id int not null, d date not null, primary key (id, d)) partition by range (d);
             create table parted_1 partition of parted for values from ('2024-01-01') to ('2025-01-01');
             create index parted_d on parted (d);
             create view b_first as select id, price from app."Animal"; create view a_second as select id from b_first;
             create materialized view stored as select id from a_second; create unique index on stored (id);
             create function touch() returns trigger language plpgsql as $$ begin return new; end $$;
             create trigger on_animal before insert on app."Animal" for each row execute function touch();
             create function cheap(max int default 5, out id bigint) returns setof bigint language sql as 'select id from app."Animal" where price < max';
             create procedure feed(a int, inout total int) language plpgsql as $$ begin total := 1; end $$;"#,
        );
        assert_eq!(out.errors, Vec::<String>::new());
        let catalog = Catalog::new(options());
        let script = |db: &str, drop| {
            block_on(async {
                let objects: Vec<_> = catalog.objects(db).await.unwrap().into_iter().filter(|o| !o.system).collect();
                assert_eq!(objects.len(), 15, "{objects:?}");
                catalog.script(db, &objects, ScriptOptions { create: true, drop, schemas: true }).await.unwrap()
            })
        };
        let first = script(&names[0], false);
        assert!(first.contains("IDENTITY (START WITH 7)"), "{first}");
        assert_eq!(b.run(&first).errors, Vec::<String>::new(), "{first}");
        assert_eq!(script(&names[1], false), first);
        let find = |db: &str, name: &str| block_on(catalog.objects(db)).unwrap().into_iter().find(|o| &*o.name == name).unwrap();
        for (name, expected) in [("feed", "a integer false, total integer false"), ("cheap", "max integer false")] {
            let parameters = block_on(catalog.parameters(&names[0], &find(&names[0], name))).unwrap();
            let parameters: Vec<_> = parameters.iter().map(|p| format!("{} {} {}", p.name, p.ty, p.output)).collect();
            assert_eq!(parameters.join(", "), expected);
        }

        // The table of the designer.
        let column = |name: &str, ty: &str| ColumnDesign { name: name.into(), ty: ty.into(), nullable: true, ..Default::default() };
        let table = design::TableDesign {
            schema: "public".into(),
            name: "pet".into(),
            columns: vec![
                ColumnDesign { key: Some(1), automatic: true, ..column("id", "integer") },
                ColumnDesign { default: "'7'".into(), comment: "It's".into(), ..column("nick", "varchar(9)") },
                ColumnDesign { key: Some(2), ..column("kind", "integer") },
                column("old", "integer"),
            ],
            ..Default::default()
        };
        let sql = design::create(Engine::Postgres, &table).unwrap();
        assert_eq!(a.run(&sql).errors, Vec::<String>::new(), "{sql}");
        assert_eq!(a.run("insert into pet (kind) values (3)").errors, Vec::<String>::new());
        let read = |name: &str| block_on(catalog.design(&names[0], &find(&names[0], name))).unwrap();
        let old = read("pet");
        let mut new = old.clone();
        new.name = "Animal 2".into();
        new.columns.truncate(3);
        new.columns[1] = ColumnDesign { name: "Nick".into(), ty: "integer".into(), default: "8".into(), nullable: false, comment: String::new(), ..new.columns[1].clone() };
        new.columns[2] = ColumnDesign { ty: "bigint".into(), key: None, nullable: true, ..new.columns[2].clone() };
        new.columns.push(ColumnDesign { default: "1".into(), nullable: false, ..column("age", "integer") });
        let sql = design::alter(Engine::Postgres, &old, &new).unwrap();
        assert_eq!(a.run(&sql).errors, Vec::<String>::new(), "{sql}");
        let now = read("Animal 2");
        let columns: Vec<_> = now.columns.iter().map(|c| (&*c.name, &*c.ty, c.nullable, c.key, &*c.default, &*c.comment)).collect();
        assert_eq!(columns, [
            ("id", "integer", false, Some(1), "", ""),
            ("Nick", "integer", false, None, "8", ""),
            ("kind", "bigint", true, None, "", ""),
            ("age", "integer", false, None, "1", ""),
        ]);
        assert!(now.columns[0].automatic);
        assert_eq!(a.run("select \"Nick\", kind, age from \"Animal 2\"").sets[0].cell(0, 0), Some("7"));

        // Replaces everything, whatever depends on what.
        let again = script(&names[1], true);
        assert_eq!(b.run(&again).errors, Vec::<String>::new(), "{again}");
        assert_eq!(script(&names[1], false), first);

        // The left one has the table of the designer in addition.
        let other = Catalog::new(options());
        let compare = || common::differences((&catalog, &names[0], None), (&other, &names[1], None));
        assert_eq!(compare(), ["Animal 2 OnlyLeft"]);
        let changed = b.run(
            r#"alter table app."Animal" alter part type bigint, alter mood drop default, add extra int;
             create index extra on app."Animal" (extra desc); alter table keeper alter name type varchar(20);
             create function feed(a text, b int) returns int language sql as 'select b'; drop materialized view stored;"#,
        );
        assert_eq!(changed.errors, Vec::<String>::new());
        assert_eq!(compare(), [
            "Animal Different",
            "  part integer | part bigint",
            "  mood DEFAULT 'happy'::app.mood | mood",
            "   | extra integer NULL",
            "   | extra INDEX (extra DESC)",
            "Animal 2 OnlyLeft",
            "keeper Different",
            "  name text COLLATE \"C\" | name character varying(20)",
            "stored OnlyLeft",
            "feed(a text, b integer) OnlyRight",
        ]);
        // The scripts undo the changes.
        assert_eq!(common::synchronize((&catalog, &names[0], None), (&other, &names[1], None), &mut b), Vec::<String>::new());
        assert_eq!(compare(), Vec::<String>::new());
        // One schema is compared with one of another name.
        let schemas = b.run("create schema one; create schema two; create table one.t (id int); create table two.t (id int);
             create view one.v as select id from one.t; create view two.v as select id from two.t;");
        assert_eq!(schemas.errors, Vec::<String>::new());
        let one = common::differences((&other, &names[1], Some("one")), (&other, &names[1], Some("two")));
        assert_eq!(one, Vec::<String>::new());
    });
    for db in &names {
        assert_eq!(c.run(&format!("drop database {db} with (force)")).errors, Vec::<String>::new());
    }
    result.unwrap();
}

#[test]
#[ignore = "needs SQLNOOK_TEST_PG"]
fn changes_the_isolation_level() {
    connect().check_isolation();
}
