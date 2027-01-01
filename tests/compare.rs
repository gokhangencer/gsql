//! Compares databases of different engines. Needs `(localdb)\MSSQLLocalDB` and the servers of the other tests.

mod common;

use common::{Conn, differences, open, synchronize};
use sqlnook::db::{Auth, ConnectOptions, Engine, catalog::Catalog};

fn options(engine: Engine, database: &str) -> ConnectOptions {
    let login = |server: &str, user: &str, password: &str| {
        let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
        (var(server), Auth::Sql { user: user.into(), password: var(password) })
    };
    let (server, auth) = match engine {
        Engine::Postgres => login("SQLNOOK_TEST_PG", "postgres", "SQLNOOK_TEST_PG_PASSWORD"),
        Engine::MySql => login("SQLNOOK_TEST_MYSQL", "root", "SQLNOOK_TEST_MYSQL_PASSWORD"),
        _ => (r"(localdb)\MSSQLLocalDB".into(), Auth::Windows),
    };
    ConnectOptions { engine, server, database: database.into(), auth, encrypt: true, trust_cert: true }
}

fn run(c: &mut Conn, sql: &str) {
    assert_eq!(c.run(sql).errors, Vec::<String>::new(), "{sql}");
}

#[test]
#[ignore = "needs SQLNOOK_TEST_PG and SQLNOOK_TEST_MYSQL"]
fn the_same_tables_in_three_engines() {
    let db = format!("sqlnook_cross_{}", std::process::id());
    let engines = [
        (
            Engine::SqlServer,
            "CREATE TABLE Owner (Id int IDENTITY PRIMARY KEY, Name nvarchar(50) NOT NULL, Born date);
             CREATE TABLE Pet (Id bigint NOT NULL PRIMARY KEY, OwnerId int NOT NULL CONSTRAINT FK REFERENCES Owner (Id) ON DELETE CASCADE,
                Price decimal(9,2) NOT NULL DEFAULT 1.5, Alive bit NOT NULL DEFAULT 1, Made datetime2 DEFAULT getdate(), Note varchar(max),
                Code char(3) CONSTRAINT UQ_Code UNIQUE, Data varbinary(max), CHECK (Price > 0));
             CREATE INDEX IX_Made ON Pet (Made DESC);\nGO\nCREATE VIEW Names AS SELECT Name FROM Owner;",
        ),
        (
            Engine::Postgres,
            "create table owner (id serial primary key, name varchar(50) not null, born date);
             create table pet (id bigint not null primary key, ownerid int not null references owner on delete cascade,
                price numeric(9,2) not null default 1.5, alive boolean not null default true, made timestamp default now(), note text,
                code char(3) unique, data bytea, check (price > 0));
             create index on pet (made desc); create view names as select name from owner;",
        ),
        (
            Engine::MySql,
            "create table owner (id int auto_increment primary key, name varchar(50) not null, born date);
             create table pet (id bigint not null primary key, ownerid int not null, price decimal(9,2) not null default 1.5,
                alive tinyint(1) not null default 1, made datetime default current_timestamp, note longtext, code char(3) unique, data longblob,
                constraint fk foreign key (ownerid) references owner (id) on delete cascade, check (price > 0));
             create index made on pet (made desc); create view names as select name from owner;",
        ),
    ];
    let mut admins = engines.map(|(engine, _)| open(options(engine, "")).unwrap().0);
    for admin in &mut admins {
        run(admin, &format!("create database {db}"));
    }
    let result = std::panic::catch_unwind(|| {
        let catalogs = engines.map(|(engine, sql)| {
            let (mut c, _) = open(options(engine, &db)).unwrap();
            run(&mut c, sql);
            Catalog::new(options(engine, &db))
        });
        for (l, r) in [(0, 1), (1, 0), (0, 2), (2, 1)] {
            let (left, right) = (&catalogs[l], &catalogs[r]);
            let found = differences((left, &db, None), (right, &db, None));
            assert_eq!(found, ["names NotCompared"].map(|n| if l == 0 { n.replace("names", "Names") } else { n.into() }), "{l} and {r}");
        }
        // Every engine gets the tables of every other one.
        for (l, r) in [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)] {
            let engine = engines[r].0;
            let copy = format!("{db}_{l}");
            run(&mut open(options(engine, &db)).unwrap().0, &format!("create database {copy}"));
            let (mut c, _) = open(options(engine, &copy)).unwrap();
            let other = Catalog::new(options(engine, &copy));
            let (left, right) = ((&catalogs[l], db.as_str(), None), (&other, copy.as_str(), None));
            assert_eq!(synchronize(left, right, &mut c), Vec::<String>::new(), "{l} to {r}");
            let view = if l == 0 { "Names OnlyLeft" } else { "names OnlyLeft" };
            assert_eq!(differences(left, right), [view], "{l} to {r}");
        }
        let (mut c, _) = open(options(Engine::Postgres, &db)).unwrap();
        run(&mut c, "alter table pet alter price type numeric(10,2), alter price set default 2, drop constraint pet_ownerid_fkey; drop view names;");
        assert_eq!(differences((&catalogs[0], &db, Some("dbo")), (&catalogs[1], &db, Some("public"))), [
            "Pet Different",
            "  Price decimal(9,2) DEFAULT ((1.5)) | price numeric(10,2) DEFAULT 2",
            "  FK (OwnerId) → Owner (Id) ON DELETE CASCADE | ",
            "Names OnlyLeft",
        ]);
        let (left, right) = ((&catalogs[0], db.as_str(), Some("dbo")), (&catalogs[1], db.as_str(), Some("public")));
        assert_eq!(synchronize(left, right, &mut c), Vec::<String>::new());
        assert_eq!(differences(left, right), ["Names OnlyLeft"]);
    });
    for (l, r) in [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)] {
        let copy = format!("{db}_{l}");
        // What is missing after a failure is no problem here.
        admins[r].run(&match engines[r].0 {
            Engine::SqlServer => format!("alter database {copy} set single_user with rollback immediate; drop database {copy};"),
            Engine::Postgres => format!("drop database if exists {copy} with (force)"),
            _ => format!("drop database if exists {copy}"),
        });
    }
    run(&mut admins[0], &format!("alter database {db} set single_user with rollback immediate; drop database {db};"));
    run(&mut admins[1], &format!("drop database {db} with (force)"));
    run(&mut admins[2], &format!("drop database {db}"));
    result.unwrap();
}
