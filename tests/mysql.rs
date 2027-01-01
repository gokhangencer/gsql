//! Runs against a real MySQL 8 or MariaDB, signing in as root:
//! `SQLNOOK_TEST_MYSQL=host:port SQLNOOK_TEST_MYSQL_PASSWORD=... cargo test --test mysql -- --ignored`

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
        engine: Engine::MySql,
        server: var("SQLNOOK_TEST_MYSQL"),
        database: String::new(),
        auth: Auth::Sql { user: "root".into(), password: var("SQLNOOK_TEST_MYSQL_PASSWORD") },
        encrypt: true,
        trust_cert: false,
    }
}

fn connect() -> Conn {
    let (conn, connected) = open(options()).unwrap();
    let Event::Connected { database, spid, version } = connected else { unreachable!() };
    assert!(database.is_empty() && spid > 0 && version.starts_with(|c: char| c.is_ascii_digit()), "{version}");
    conn
}

/// Creates a database that is dropped again, even when the test fails.
fn with_database(name: &str, test: impl FnOnce(&mut Conn, &str)) {
    let mut c = connect();
    let db = format!("sqlnook_test_{name}`{}", std::process::id());
    let quoted = Engine::MySql.quote(&db);
    assert_eq!(c.run(&format!("create database {quoted}")).errors, Vec::<String>::new());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (mut own, _) = open(ConnectOptions { database: db.clone(), ..options() }).unwrap();
        test(&mut own, &db);
    }));
    assert_eq!(c.run(&format!("drop database {quoted}")).errors, Vec::<String>::new());
    result.unwrap();
}

#[test]
#[ignore = "needs SQLNOOK_TEST_MYSQL"]
fn connects_with_and_without_encryption() {
    let cipher = |c: &mut Conn| c.run("show status like 'Ssl_cipher'").sets[0].cell(0, 1).unwrap().to_string();
    assert_ne!(cipher(&mut connect()), "");
    let (mut plain, _) = open(ConnectOptions { encrypt: false, ..options() }).unwrap();
    assert_eq!(cipher(&mut plain), "");

    let failure = |o: ConnectOptions| open(o).err().unwrap();
    let wrong = Auth::Sql { user: "root".into(), password: "wrong".into() };
    assert!(failure(ConnectOptions { auth: wrong, ..options() }).contains("1045"));
    assert!(failure(ConnectOptions { database: "no such db".into(), ..options() }).contains("1049"));
    assert!(failure(ConnectOptions { server: "127.0.0.1:1".into(), ..options() }).contains("Cannot reach"));
}

#[test]
#[ignore = "needs SQLNOOK_TEST_MYSQL"]
fn formats_values() {
    let out = connect().run(
        "select 1, -5, cast(1.5 as decimal(9,2)), 0.5e0, null, '', 'çğıİ', x'00ff', b'101', date '2024-02-29',
            timestamp '2024-02-29 13:14:15.5', json_object('a', 1), cast('x' as binary);
         select 1 as a, 2 as a;",
    );
    assert_eq!(out.errors, Vec::<String>::new());
    let values: Vec<_> = row(&out.sets[0], 0).iter().map(|v| v.unwrap_or("NULL").to_string()).collect();
    let expected = [
        "1", "-5", "1.50", "0.5", "NULL", "", "çğıİ", "0x00FF", "0x05", "2024-02-29", "2024-02-29 13:14:15.5",
        "{\"a\": 1}", "0x78",
    ];
    assert_eq!(values, expected);
    assert!(out.sets[0].columns[0].numeric && !out.sets[0].columns[6].numeric);
    assert_eq!(out.info, ["(1 row affected)", "(1 row affected)"]);
}

#[test]
#[ignore = "needs SQLNOOK_TEST_MYSQL"]
fn runs_scripts_with_routines() {
    with_database("script", |c, db| {
        let out = c.run(
            "create table t (a int, b bit(4));\ninsert into t values (1, b'0101'), (2, null);\nDELIMITER $$\n\
             create procedure p() begin select a from t; select 'x;y'; end$$\nDELIMITER ;\ncall p();\nselect b from t;",
        );
        assert_eq!((out.errors, out.outcome), (vec![], Some(Outcome::Success)));
        assert_eq!(out.sets.iter().map(|s| s.rows()).collect::<Vec<_>>(), [2, 1, 2]);
        assert_eq!((out.sets[2].cell(0, 0), out.sets[2].cell(1, 0)), (Some("5"), None));

        let out = c.run("select 1;\n\nselect *\nfrom\n;\ndelete from t;");
        assert_eq!((out.outcome, out.errors.len()), (Some(Outcome::Failed), 1));
        assert!(out.errors[0].starts_with("Error 1064 (42000), Line "), "{}", out.errors[0]);
        let out = c.run("select count(*) from t; select 1/0;");
        assert_eq!(out.sets[0].cell(0, 0), Some("2"), "nothing ran after the error");
        assert!(out.info.iter().any(|m| m.contains("Warning 1365") || m.contains("Division by 0")), "{:?}", out.info);

        let out = c.run(&format!("use mysql; use {}", Engine::MySql.quote(db)));
        assert_eq!(out.databases, ["mysql", db]);
    });
}

#[test]
#[ignore = "needs SQLNOOK_TEST_MYSQL"]
fn reports_transactions() {
    let mut c = connect();
    assert_eq!(c.run("start transaction; select 1").transactions, [true]);
    assert_eq!(c.run("select nope").transactions, Vec::<bool>::new());
    assert_eq!(c.run("rollback").transactions, [false]);
}

#[test]
#[ignore = "needs SQLNOOK_TEST_MYSQL"]
fn cancels_waiting_and_streaming_statements() {
    let mut c = connect();
    let endless = "with recursive n as (select 1 i union all select i + 1 from n where i < 1000)
        select a.i, repeat('x', 100) from n a, n b, n c";
    for sql in ["select sleep(30); select 1", endless] {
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
#[ignore = "needs SQLNOOK_TEST_MYSQL"]
fn streams_large_results() {
    let started = Instant::now();
    let out = connect().run(
        "with recursive n as (select 0 i union all select i + 1 from n where i < 999)
         select a.i * 1000 + b.i, 'some text', now() from n a, n b",
    );
    assert_eq!(out.sets[0].rows(), 1_000_000);
    eprintln!("1M rows in {:?}", started.elapsed());
}

#[test]
#[ignore = "needs SQLNOOK_TEST_MYSQL"]
fn reads_metadata() {
    with_database("meta", |c, db| {
        let out = c.run(
            "create table Item (id int primary key, name varchar(50), price decimal(9,2) not null);
             create view cheap as select id from Item;
             DELIMITER //
             create procedure do_it() begin select 1; end//
             create function uno() returns int deterministic return 1//",
        );
        assert_eq!(out.errors, Vec::<String>::new());
        let catalog = Catalog::new(options());
        assert!(block_on(catalog.databases()).unwrap().iter().any(|d| d == db));
        let objects = block_on(catalog.objects(db)).unwrap();
        let find = |name: &str| objects.iter().find(|o| o.name.eq_ignore_ascii_case(name)).unwrap();
        let kinds = ["item", "cheap", "do_it", "uno"].map(|n| find(n).kind);
        let expected =
            [ObjectKind::Table, ObjectKind::View, ObjectKind::Procedure, ObjectKind::ScalarFunction];
        assert_eq!((objects.len(), kinds), (4, expected));
        let columns = block_on(catalog.columns(db, find("item"))).unwrap();
        let columns: Vec<_> = columns.iter().map(|c| (&*c.name, &*c.ty, c.nullable, c.primary_key)).collect();
        let expected =
            [("id", "int", false, true), ("name", "varchar(50)", true, false), ("price", "decimal(9,2)", false, false)];
        assert_eq!(columns, expected);
        // Definitions must run again as they are.
        for name in ["cheap", "do_it", "uno"] {
            let source = block_on(catalog.definition(db, find(name))).unwrap().unwrap();
            let out = c.run(&source);
            assert_eq!(out.errors, Vec::<String>::new(), "{source}");
        }
        assert_eq!(c.run("call do_it(); select uno()").sets.len(), 2);
    });
}

#[test]
#[ignore = "needs SQLNOOK_TEST_MYSQL"]
fn saves_edited_rows() {
    with_database("edit", |c, db| {
        let out = c.run(
            "create table e (id int primary key, n decimal(20,5), f double, u bigint unsigned, y year, bi bit(9), t text, v varchar(9),
                 bl blob, vb varbinary(9), d date, ts datetime(6), tm time, en enum('a','b'), j json);
             insert into e values (1, -1.5, 0.1, 18446744073709551615, 2024, 257, 'O''Neil \\\\ ş\\n', '', 0x00ff, '', '2024-02-03',
                 '2024-02-03 10:11:12.123456', '-10:11:12', 'b', '{\"a\": \"b\\\\\\\\\"}');
             insert into e (id) values (2)",
        );
        assert_eq!(out.errors, Vec::<String>::new());
        let catalog = Catalog::new(options());
        let objects = block_on(catalog.objects(db)).unwrap();
        let columns = block_on(catalog.columns(db, &objects[0])).unwrap();
        c.check_editing("e", &columns);
        c.run("set sql_mode = 'NO_BACKSLASH_ESCAPES,ANSI_QUOTES,STRICT_ALL_TABLES'");
        c.check_editing("e", &columns);

        c.run("create table n (id int auto_increment primary key, name text)");
        let catalog = Catalog::new(options());
        let objects = block_on(catalog.objects(db)).unwrap();
        let columns = block_on(catalog.columns(db, objects.iter().find(|o| &*o.name == "n").unwrap())).unwrap();
        c.check_numbering("n", &columns);
    });
}

#[test]
#[ignore = "needs SQLNOOK_TEST_MYSQL"]
fn scripts_recreate_a_database_and_designs_change_tables() {
    use sqlnook::db::{ddl::ScriptOptions, design::{self, ColumnDesign}};
    with_database("ddl_a", |a, from| {
        with_database("ddl_b", |b, to| {
            let out = a.run(
                "create table zoo (id int primary key);
                 create table animal (id int auto_increment primary key, zoo int, price decimal(9,2) not null default 1.5, name varchar(50) default 'it''s;',
                    twice decimal(9,2) as (price * 2) stored, key (name), constraint fk_zoo foreign key (zoo) references zoo (id)) comment 'x';
                 create view b_first as select id from animal; create view a_second as select id from b_first;
                 DELIMITER //
                 create procedure feed(in a int, out total int) begin set total = 1; end//
                 create function tax(x int) returns int deterministic begin return x; end//
                 create trigger on_animal before insert on animal for each row begin set new.zoo = null; end//",
            );
            assert_eq!(out.errors, Vec::<String>::new());
            let catalog = Catalog::new(options());
            let script = |db: &str, drop| {
                let objects = block_on(catalog.objects(db)).unwrap();
                assert_eq!(objects.len(), 6);
                block_on(catalog.script(db, &objects, ScriptOptions { create: true, drop, schemas: true })).unwrap()
            };
            let first = script(from, false);
            assert!(!first.contains(from.split('`').next().unwrap()), "{first}");
            assert_eq!(b.run(&first).errors, Vec::<String>::new(), "{first}");
            assert_eq!(script(to, false), first);
            let again = script(to, true);
            assert_eq!(b.run(&again).errors, Vec::<String>::new(), "{again}");
            assert_eq!(script(to, false), first);
            let compare = || common::differences((&catalog, from, None), (&catalog, to, None));
            assert_eq!(compare(), Vec::<String>::new());
            let changed = b.run(
                "alter table animal modify price decimal(9,3) not null default 1.5, drop key name, add key name (name(5));
                 create or replace view b_first as select id, zoo from animal; drop function tax;",
            );
            assert_eq!(changed.errors, Vec::<String>::new());
            assert_eq!(compare(), [
                "animal Different",
                "  price decimal(9,2) | price decimal(9,3)",
                "  name (name) | name (name(5))",
                "b_first Different",
                "tax OnlyLeft",
            ]);
            // The scripts undo the changes.
            assert_eq!(common::synchronize((&catalog, from, None), (&catalog, to, None), b), Vec::<String>::new());
            assert_eq!(compare(), Vec::<String>::new());
            let find = |name: &str| block_on(catalog.objects(from)).unwrap().into_iter().find(|o| &*o.name == name).unwrap();
            let parameters = block_on(catalog.parameters(from, &find("feed"))).unwrap();
            let parameters: Vec<_> = parameters.iter().map(|p| (&*p.name, &*p.ty, p.output)).collect();
            assert_eq!(parameters, [("a", "int", false), ("total", "int", true)]);
        });

        let column = |name: &str, ty: &str| ColumnDesign { name: name.into(), ty: ty.into(), nullable: true, ..Default::default() };
        let table = design::TableDesign {
            name: "pet".into(),
            columns: vec![
                ColumnDesign { key: Some(1), automatic: true, ..column("id", "int") },
                ColumnDesign { default: "'it''s'".into(), comment: "It's \\".into(), ..column("nick", "varchar(9)") },
                ColumnDesign { key: Some(2), ..column("kind", "int") },
                column("old", "int"),
                ColumnDesign { default: "CURRENT_TIMESTAMP".into(), extra: "on update CURRENT_TIMESTAMP".into(), ..column("at", "datetime") },
                ColumnDesign { default: "(concat('a','b'))".into(), extra: "COLLATE utf8mb4_bin".into(), ..column("uid", "varchar(36)") },
            ],
            ..Default::default()
        };
        let sql = design::create(Engine::MySql, &table).unwrap();
        assert_eq!(a.run(&sql).errors, Vec::<String>::new(), "{sql}");
        assert_eq!(a.run("insert into pet (kind) values (3)").errors, Vec::<String>::new());
        let catalog = Catalog::new(options());
        let read = |name: &str| {
            let object = block_on(catalog.objects(from)).unwrap().into_iter().find(|o| &*o.name == name).unwrap();
            block_on(catalog.design(from, &object)).unwrap()
        };
        let old = read("pet");
        let mut new = old.clone();
        new.name = "beast".into();
        new.columns.remove(3);
        new.columns[1].name = "nick name".into();
        new.columns[1].ty = "varchar(20)".into();
        new.columns[2] = ColumnDesign { key: None, ..new.columns[2].clone() };
        new.columns[3].name = "changed".into();
        new.columns[4].comment = "id".into();
        new.columns.push(ColumnDesign { default: "1".into(), nullable: false, ..column("age", "int") });
        let sql = design::alter(Engine::MySql, &old, &new).unwrap();
        assert_eq!(a.run(&sql).errors, Vec::<String>::new(), "{sql}");
        let now = read("beast");
        for (now, wanted) in now.columns.iter().zip(&new.columns) {
            assert_eq!(*now, ColumnDesign { original: Some(wanted.name.clone()), ..wanted.clone() });
        }
        assert_eq!((now.columns.len(), &*now.columns[1].default, &*now.columns[1].comment), (6, "'it\\'s'", "It's \\"));
        assert_eq!(a.run("select `nick name` from beast").sets[0].cell(0, 0), Some("it's"));
    });
}

#[test]
#[ignore = "needs SQLNOOK_TEST_MYSQL"]
fn changes_the_isolation_level() {
    connect().check_isolation();
}
