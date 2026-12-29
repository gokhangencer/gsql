//! Runs against a real SQL Server. Only temp objects are created.
//! Override the server with GSQL_TEST_SERVER; Windows Authentication is used.

mod common;

use std::time::{Duration, Instant};

use common::{Conn, open, row};
use futures::{StreamExt, executor::block_on};
use gsql::db::{Auth, ConnectOptions, Engine, Event, Outcome, Session, catalog::DbColumn};

fn options(server: &str) -> ConnectOptions {
    ConnectOptions {
        engine: Engine::SqlServer,
        server: server.into(),
        database: String::new(),
        auth: Auth::Windows,
        encrypt: true,
        trust_cert: false,
    }
}

fn connect() -> Conn {
    connect_to(&std::env::var("GSQL_TEST_SERVER").unwrap_or(r"(localdb)\MSSQLLocalDB".into()))
}

fn connect_to(server: &str) -> Conn {
    let (conn, connected) = open(options(server)).unwrap();
    let Event::Connected { spid, version, database } = connected else { unreachable!() };
    assert!(spid > 0 && !version.is_empty() && database == "master", "{spid} {version} {database}");
    conn
}

#[test]
fn formats_values_like_the_server() {
    let mut c = connect();
    // Each value is compared with the server's own text conversion where one exists.
    let out = c.run(
        "SELECT CAST(255 AS tinyint), CAST(-5 AS smallint), 7, CAST(-9223372036854775808 AS bigint), CAST(1 AS bit),
                CAST(-0.05 AS decimal(9,2)), CAST(12 AS decimal(38,0)), CAST(-1.5 AS money), CAST(1.5 AS float), CAST(1e300 AS float),
                CAST(0.1 AS real), N'çğıİ', CAST('abc' AS varchar(max)), 0x00FF, CAST('<a>1</a>' AS xml), NULL, '';
         SELECT CAST('2024-02-29' AS date), CAST('0001-01-01' AS date), CAST('9999-12-31' AS date),
                CAST('1753-01-01 23:59:59.997' AS datetime), CAST('2026-12-25 10:11:12.003' AS datetime),
                CAST('2026-12-25 10:11' AS smalldatetime), CAST('10:11:12.1234567' AS time), CAST('2026-03-01 00:00:01.5' AS datetime2(3)),
                CAST('2026-01-01 01:30:00 +03:00' AS datetimeoffset(0)), CAST('2025-12-31 22:00:00 -05:30' AS datetimeoffset(2));
         SELECT CAST('6F9619FF-8B86-D011-B42D-00C04FC964FF' AS uniqueidentifier), CAST(5 AS sql_variant)",
    );
    assert_eq!(out.outcome, Some(Outcome::Success), "{:?}", out.errors);
    let some = |v: &[&'static str]| v.iter().map(|s| Some(*s)).collect::<Vec<_>>();
    let mut first = some(&[
        "255", "-5", "7", "-9223372036854775808", "1", "-0.05", "12", "-1.5000", "1.5", "1e300", "0.1", "çğıİ", "abc",
        "0x00FF", "<a>1</a>",
    ]);
    first.extend([None, Some("")]);
    assert_eq!(row(&out.sets[0], 0), first);
    assert_eq!(
        row(&out.sets[1], 0),
        some(&[
            "2024-02-29", "0001-01-01", "9999-12-31", "1753-01-01 23:59:59.997", "2026-12-25 10:11:12.003",
            "2026-12-25 10:11:00", "10:11:12.1234567", "2026-03-01 00:00:01.500", "2026-01-01 01:30:00 +03:00",
            "2025-12-31 22:00:00.00 -05:30",
        ])
    );
    assert_eq!(row(&out.sets[2], 0), some(&["6F9619FF-8B86-D011-B42D-00C04FC964FF", "5"]));
    assert!(out.sets[0].columns[0].numeric && !out.sets[0].columns[11].numeric);
}

#[test]
fn reports_messages_counts_and_errors() {
    let mut c = connect();
    let out = c.run(
        "CREATE TABLE #t (id int);\nINSERT #t VALUES (1),(2),(3);\nPRINT 'Commit transaction';\nGO\n\
         SELECT 1 AS a;\nSELECT 1/0;\nGO\nSELECT * FROM #t WHERE id > 5;\nSELECT * FROM missing_table;\nGO\nPRINT 'after'",
    );
    assert_eq!(out.outcome, Some(Outcome::Failed));
    assert_eq!(out.info[0], "(3 rows affected)", "{:?}", out.info);
    // PRINT text that looks like a driver event must stay a message.
    assert_eq!(out.info[1], "Commit transaction");
    assert!(out.transactions.is_empty());
    assert_eq!(out.info.last().unwrap(), "after", "later batches still run");
    assert_eq!(out.errors.len(), 2, "{:?}", out.errors);
    assert!(out.errors[0].starts_with("Msg 8134, Level 16, State 1, Line 6\n"), "{}", out.errors[0]);
    assert!(out.errors[1].starts_with("Msg 208, Level 16, State 1, Line 9\n"), "{}", out.errors[1]);
}

#[test]
fn reports_every_error_of_a_batch() {
    let out = connect().run("RAISERROR('one', 16, 1); RAISERROR('two', 16, 1);");
    assert_eq!(out.errors.len(), 2, "{:?}", out.errors);
    assert!(out.errors[0].ends_with("one") && out.errors[1].ends_with("two"), "{:?}", out.errors);
}

#[test]
fn tracks_database_and_transaction() {
    let mut c = connect();
    let out = c.run("USE tempdb;\nGO\nBEGIN TRAN;");
    assert_eq!(out.databases, ["tempdb"]);
    assert_eq!(out.transactions, [true]);
    assert!(out.info.is_empty(), "{:?}", out.info);
    let out = c.run("SELECT @@TRANCOUNT, DB_NAME(); ROLLBACK;");
    assert_eq!(row(&out.sets[0], 0), [Some("1"), Some("tempdb")]);
    assert_eq!(out.transactions, [false]);
}

const ENDLESS_ROWS: &str =
    "SELECT a.object_id, REPLICATE('x', 300) FROM sys.all_columns a CROSS JOIN sys.all_columns b CROSS JOIN sys.all_columns c";

#[test]
fn cancel_keeps_the_session_usable() {
    let mut c = connect();
    c.run("CREATE TABLE #keep (id int); INSERT #keep VALUES (42);");
    // Once while the server is idle in WAITFOR, then repeatedly while rows are streaming.
    for (sql, wait) in [("WAITFOR DELAY '00:01:00'", 300), (ENDLESS_ROWS, 150), (ENDLESS_ROWS, 333), (ENDLESS_ROWS, 511)] {
        c.session.run(sql.into(), 1);
        let cancelled = std::thread::scope(|scope| {
            let session = &c.session;
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(wait));
                session.cancel();
            });
            let started = Instant::now();
            let mut outcome = None;
            while let Some(event) = block_on(c.events.next()) {
                match event {
                    Event::Finished { outcome: o, .. } => {
                        outcome = Some(o);
                        break;
                    }
                    Event::Disconnected(reason) => panic!("lost: {reason}"),
                    _ => {}
                }
            }
            assert!(started.elapsed() < Duration::from_secs(8), "cancel was slow");
            outcome
        });
        assert_eq!(cancelled, Some(Outcome::Cancelled), "{sql}");
        let out = c.run("SELECT id FROM #keep");
        assert_eq!(row(&out.sets[0], 0), [Some("42")], "session state must survive a cancel");
    }
}

#[test]
fn late_cancel_does_not_hit_the_next_query() {
    let mut c = connect();
    c.run("SELECT 1");
    c.session.cancel();
    assert_eq!(c.run("SELECT 2").outcome, Some(Outcome::Success));
}

#[test]
fn streams_many_rows() {
    let mut c = connect();
    let started = Instant::now();
    let out = c.run(
        "SELECT TOP (300000) ROW_NUMBER() OVER (ORDER BY (SELECT 1)) AS n, a.name FROM sys.all_columns a CROSS JOIN sys.all_columns b",
    );
    let set = &out.sets[0];
    assert_eq!(set.rows(), 300_000);
    assert_eq!(set.cell(299_999, 0), Some("300000"));
    println!("300k rows in {:?}, {} KB kept", started.elapsed(), set.bytes() / 1024);
}

#[test]
fn connect_errors_are_readable() {
    for (server, database, expected) in [
        (r"(localdb)\NoSuchInstance", "", "NoSuchInstance could not be started"),
        (r"(localdb)\MSSQLLocalDB", "no_such_db", "no_such_db"),
        ("tcp:localhost,1", "", "Cannot reach"),
    ] {
        let (_session, mut events) =
            Session::open(ConnectOptions { database: database.into(), ..options(server) });
        match block_on(events.next()) {
            Some(Event::ConnectFailed(message)) => assert!(message.contains(expected), "{server}: {message}"),
            other => panic!("expected a failure, got {other:?}"),
        }
    }
}

/// Needs a local SQLEXPRESS instance, so it runs only when asked for with `--ignored`.
#[test]
#[ignore]
fn connects_over_shared_memory() {
    let out = connect_to(r"localhost\SQLEXPRESS").run("SELECT net_transport FROM sys.dm_exec_connections WHERE session_id = @@SPID");
    assert_eq!(row(&out.sets[0], 0), [Some("Shared memory")]);
}

#[test]
fn reads_metadata() {
    use gsql::db::catalog::{Catalog, ObjectKind};
    let mut c = connect();
    // A database of its own, since these objects cannot be temporary.
    let db = format!("gsql_test_]{}", std::process::id());
    let quoted = Engine::SqlServer.quote(&db);
    let out = c.run(&format!(
        "CREATE DATABASE {quoted};\nGO\nUSE {quoted};\nGO\nCREATE SCHEMA app;\nGO\n\
         CREATE TABLE app.Item (Id int NOT NULL PRIMARY KEY, Name nvarchar(50) NULL, Price decimal(9,2) NOT NULL, Note varchar(max));\nGO\n\
         CREATE VIEW dbo.Cheap AS SELECT Id FROM app.Item;\nGO\nCREATE PROC dbo.DoIt AS SELECT 1;\nGO\nUSE master;"
    ));
    let result = std::panic::catch_unwind(|| {
        assert_eq!(out.errors, Vec::<String>::new());
        let catalog = Catalog::new(options(r"(localdb)\MSSQLLocalDB"));
        block_on(async {
            assert!(catalog.databases().await.unwrap().contains(&db));
            let (system, objects): (Vec<_>, Vec<_>) =
                catalog.objects(&db).await.unwrap().into_iter().partition(|o| o.system);
            let tables = system.iter().find(|o| &*o.schema == "sys" && &*o.name == "tables").unwrap();
            assert!(!catalog.columns(&db, tables).await.unwrap().is_empty());
            let names: Vec<_> = objects.iter().map(|o| (&*o.schema, &*o.name, o.kind)).collect();
            assert_eq!(
                names,
                [("app", "Item", ObjectKind::Table), ("dbo", "Cheap", ObjectKind::View), ("dbo", "DoIt", ObjectKind::Procedure)]
            );
            let columns = catalog.columns(&db, &objects[0]).await.unwrap();
            let columns: Vec<_> = columns.iter().map(|c| (&*c.name, &*c.ty, c.nullable, c.primary_key)).collect();
            assert_eq!(
                columns,
                [("Id", "int", false, true), ("Name", "nvarchar(50)", true, false), ("Price", "decimal(9,2)", false, false), ("Note", "varchar(max)", true, false)]
            );
            let definition = catalog.definition(&db, &objects[1]).await.unwrap().unwrap();
            assert!(definition.starts_with("ALTER VIEW dbo.Cheap"));
            assert_eq!(catalog.definition(&db, &objects[0]).await.unwrap(), None);
            // An error must not break the connection for the next request.
            assert!(catalog.objects("no such db").await.is_err());
            assert!(catalog.databases().await.is_ok());
        });
    });
    let out = c.run(&format!("ALTER DATABASE {quoted} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {quoted};"));
    assert_eq!(out.outcome, Some(Outcome::Success), "cleanup: {:?}", out.errors);
    result.unwrap();
}

#[test]
fn saves_edited_rows() {
    let types = [
        ("tiny", "tinyint", "255"), ("big", "bigint", "-9223372036854775808"), ("bit", "bit", "1"),
        ("dec", "decimal(38,10)", "-1234567890123456789.0123456789"), ("money", "money", "-1.5"),
        ("float", "float", "1e300"), ("real", "real", "0.1"), ("vc", "varchar(20)", "'O''Neil \\ --'"),
        ("nvc", "nvarchar(max)", "N'çğıİ' + nchar(13) + nchar(10) + N'x'"), ("ch", "char(5)", "'a'"),
        ("txt", "text", "'long'"), ("ntxt", "ntext", "N'ş'"), ("xml", "xml", "'<a>1</a>'"),
        ("guid", "uniqueidentifier", "'6F9619FF-8B86-D011-B42D-00C04FC964FF'"), ("vb", "varbinary(9)", "0x00FF"),
        ("d", "date", "'20240203'"), ("t", "time(7)", "'10:11:12.1234567'"), ("dt", "datetime", "'20240203 10:11:12.997'"),
        ("dt2", "datetime2(7)", "'20240203 10:11:12.1234567'"), ("sdt", "smalldatetime", "'20240203 10:11'"),
        ("dto", "datetimeoffset(3)", "'20240203 10:11:12.123 +03:00'"),
    ];
    let mut c = connect();
    let list: Vec<String> = types.iter().map(|(name, ty, _)| format!("[{name}] {ty} NULL")).collect();
    let values: Vec<&str> = types.iter().map(|(_, _, value)| *value).collect();
    let sql = format!(
        "CREATE TABLE #edit (id int PRIMARY KEY, {}); INSERT #edit VALUES (1, {}); INSERT #edit (id) VALUES (2);",
        list.join(", "),
        values.join(", ")
    );
    assert_eq!(c.run(&sql).errors, Vec::<String>::new());
    let column = |name: &str, ty: &str, key| DbColumn { name: name.into(), ty: ty.into(), nullable: !key, primary_key: key, automatic: false };
    let mut columns = vec![column("id", "int", true)];
    columns.extend(types.iter().map(|(name, ty, _)| column(name, ty, false)));
    // Settings of the session that change how dates are read, counts are sent and transactions start.
    for settings in ["SET LANGUAGE Turkish", "SET DATEFORMAT dmy; SET NOCOUNT ON", "SET XACT_ABORT ON", "SET IMPLICIT_TRANSACTIONS ON"] {
        c.run(settings);
        if settings.contains("IMPLICIT") {
            break;
        }
        c.check_editing("#edit", &columns);
    }
    c.run("SET IMPLICIT_TRANSACTIONS OFF; CREATE TABLE #n (id bigint identity NOT NULL, name varchar(255))");
    let id = DbColumn { automatic: true, ..column("id", "bigint", false) };
    c.check_numbering("#n", &[id, column("name", "varchar(255)", false)]);
    c.run("SET IMPLICIT_TRANSACTIONS ON");
    // Reading a table opens a transaction with this setting, which saving has to finish.
    let change = gsql::db::Change {
        statement: "UPDATE #edit SET tiny = 7 WHERE id = 2".into(),
        reload: Some("SELECT tiny FROM #edit WHERE id = 2".into()),
    };
    assert_eq!(c.save(vec![change]).unwrap()[0].as_ref().unwrap().cell(0, 0), Some("7"));
    assert_eq!(c.run("SELECT @@TRANCOUNT").sets[0].cell(0, 0), Some("0"));
}
