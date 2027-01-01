//! Drives the real window with simulated keystrokes. Queries run against LocalDB.

use std::{sync::Arc, time::Duration};

use gpui::{AppContext as _, Entity, KeyUpEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, TestAppContext, VisualTestContext};
use gpui_component::{Root, WindowExt as _};

use super::{Link, QueryTab, Workspace, connect::ConnectForm, keymap};
use crate::{
    git::{Staged, tests::Repository},
    db::{Auth, ConnectOptions, Engine, MessageKind},
    store::{SavedConnection, Store},
};

fn open(store: &Arc<Store>, cx: &mut TestAppContext) -> (Entity<Workspace>, VisualTestContext) {
    // Keeps the developer's own keymap out of the tests.
    unsafe { std::env::set_var("SQLNOOK_DATA_DIR", std::env::temp_dir().join("sqlnook-no-such-dir")) };
    cx.update(|cx| {
        gpui_component::init(cx);
        assert_eq!(keymap::load(cx), None);
    });
    let store = store.clone();
    let mut workspace = None;
    let window = cx.add_window(|window, cx| {
        let w = cx.new(|cx| Workspace::new(store, window, cx));
        workspace = Some(w.clone());
        Root::new(w, window, cx)
    });
    let cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    (workspace.unwrap(), cx)
}

fn active(w: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<QueryTab> {
    w.read_with(cx, |w, _| w.active_tab().unwrap().clone())
}

fn text(w: &Entity<Workspace>, cx: &mut VisualTestContext) -> String {
    let tab = active(w, cx);
    tab.read_with(cx, |t, cx| t.text(cx))
}

/// Waits for the database thread, which the deterministic test executor does not control.
fn wait(cx: &mut VisualTestContext, what: &str, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

fn connect(w: &Entity<Workspace>, cx: &mut VisualTestContext) {
    // Lets the database thread wake tasks of the test executor.
    cx.executor().allow_parking();
    let tab = active(w, cx);
    let options = ConnectOptions {
        engine: Engine::SqlServer,
        server: r"(localdb)\MSSQLLocalDB".into(),
        database: String::new(),
        auth: Auth::Windows,
        encrypt: true,
        trust_cert: false,
    };
    tab.update_in(cx, |t, window, cx| t.connect(options, window, cx));
    wait(cx, "connection", |cx| tab.read_with(cx, |t, _| t.link == Link::Online));
}

fn run(w: &Entity<Workspace>, keys: &str, cx: &mut VisualTestContext) -> Entity<QueryTab> {
    let tab = active(w, cx);
    cx.simulate_keystrokes(keys);
    // `elapsed` is cleared by a new run and set when it ends.
    wait(cx, "query", |cx| tab.read_with(cx, |t, _| !t.is_running() && t.elapsed.is_some()));
    tab
}

fn cell(tab: &Entity<QueryTab>, result: usize, cx: &mut VisualTestContext) -> Option<String> {
    tab.read_with(cx, |t, cx| {
        let set = &t.results[result].read(cx).delegate().set;
        set.cell(0, 0).map(str::to_string)
    })
}

#[gpui::test]
fn unsaved_text_survives_a_restart(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut vcx) = open(&store, cx);
    vcx.simulate_input("select 'first'");
    vcx.simulate_keystrokes("ctrl-n");
    vcx.simulate_input("select 'second'");
    // Only the autosave timer runs here, as in a crash without a clean shutdown.
    vcx.executor().advance_clock(Duration::from_secs(1));
    vcx.run_until_parked();
    let saved: Vec<String> = store.load_tabs().unwrap().into_iter().map(|t| t.text).collect();
    assert_eq!(saved, ["select 'first'", "select 'second'"]);
    drop(w);

    let (w, mut vcx) = open(&store, cx);
    assert_eq!(text(&w, &mut vcx), "select 'second'", "the active tab is restored");
    vcx.simulate_keystrokes("ctrl-tab");
    assert_eq!(text(&w, &mut vcx), "select 'first'");
    vcx.simulate_keystrokes("ctrl-n");
    assert_eq!(active(&w, &mut vcx).read_with(&vcx, |t, _| t.title.to_string()), "Query 3");
}

#[gpui::test]
fn closed_tab_goes_to_history_and_can_be_reopened(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    cx.simulate_input("select 'draft'");
    click("tab-0", MouseButton::Middle, Modifiers::default(), 1, &mut cx);
    assert_eq!(text(&w, &mut cx), "select 'draft'", "asks before closing changed text");
    cx.simulate_keystrokes("escape");
    // The editor gets the focus back when the dialog has faded out.
    cx.executor().advance_clock(Duration::from_secs(1));
    assert_eq!(text(&w, &mut cx), "select 'draft'", "Escape keeps the tab");
    cx.simulate_keystrokes("ctrl-f4");
    assert_eq!(text(&w, &mut cx), "select 'draft'");
    // Cancel has the focus, so a stray Enter closes nothing.
    press_enter(&mut cx);
    assert_eq!(text(&w, &mut cx), "select 'draft'");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.simulate_keystrokes("ctrl-f4 tab");
    press_enter(&mut cx);
    assert_eq!(text(&w, &mut cx), "");
    let history = store.search_history("draft", 10).unwrap();
    assert_eq!((history.len(), history[0].outcome.as_str()), (1, "draft"));
    cx.simulate_keystrokes("ctrl-shift-t");
    assert_eq!(text(&w, &mut cx), "select 'draft'");
}

#[gpui::test]
fn editing_shortcuts(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    cx.simulate_input("select a");
    cx.simulate_keystrokes("ctrl-k ctrl-c");
    assert_eq!(text(&w, &mut cx), "--select a");
    cx.simulate_keystrokes("ctrl-k ctrl-u");
    assert_eq!(text(&w, &mut cx), "select a");
    cx.simulate_keystrokes("ctrl-a ctrl-shift-u");
    assert_eq!(text(&w, &mut cx), "SELECT A");
    cx.simulate_keystrokes("ctrl-shift-l");
    assert_eq!(text(&w, &mut cx), "select a");
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(text(&w, &mut cx), "SELECT A", "each edit is one undo step");
}

#[gpui::test]
fn runs_script_selection_and_records_history(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    connect(&w, cx);
    assert_eq!(store.connections().unwrap().len(), 1, "a working connection is remembered");

    cx.simulate_input("select 11 select 22");
    let tab = run(&w, "f5", cx);
    assert_eq!((cell(&tab, 0, cx), cell(&tab, 1, cx)), (Some("11".into()), Some("22".into())));
    assert_eq!(tab.read_with(cx, |t, _| t.active_result), 0, "the first result is shown");

    // Select the last nine characters and run only those.
    cx.simulate_keystrokes("shift-ctrl-left shift-ctrl-left");
    let tab = run(&w, "ctrl-e", cx);
    assert_eq!(tab.read_with(cx, |t, _| t.results.len()), 1);
    assert_eq!(cell(&tab, 0, cx), Some("22".into()));

    let history: Vec<String> = store.search_history("", 10).unwrap().into_iter().map(|e| e.sql).collect();
    assert_eq!(history, ["select 22", "select 11 select 22"]);

    let shown = |cx: &mut VisualTestContext| tab.read_with(cx, |t, _| t.show_results);
    assert!(shown(cx));
    cx.simulate_keystrokes("ctrl-r");
    assert!(!shown(cx));
}

#[gpui::test]
fn cancel_and_open_transaction(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    connect(&w, cx);
    cx.simulate_input("begin tran waitfor delay '00:01'");
    let tab = active(&w, cx);
    cx.simulate_keystrokes("f5");
    assert!(tab.read_with(cx, |t, _| t.is_running()));
    std::thread::sleep(Duration::from_millis(500));
    cx.simulate_keystrokes("shift-f5");
    wait(cx, "cancel", |cx| tab.read_with(cx, |t, _| !t.is_running()));
    assert_eq!(store.search_history("", 1).unwrap()[0].outcome, "cancelled");
    assert!(tab.read_with(cx, |t, _| t.link == Link::Online && t.transaction));

    // An open transaction must not be lost by a stray Ctrl+F4.
    cx.simulate_keystrokes("ctrl-f4");
    assert_eq!(active(&w, cx), tab);
}

#[gpui::test]
fn suggestions_come_from_the_connected_database(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    connect(&w, &mut cx);
    let tab = active(&w, &mut cx);
    let items = |cx: &mut VisualTestContext| {
        tab.read_with(cx, |t, cx| {
            let menu = t.editor.read(cx).completion_menu_state();
            menu.items.iter().filter(|_| menu.open).map(|i| i.label.clone()).collect::<Vec<_>>()
        })
    };
    cx.simulate_input("sel");
    wait(&mut cx, "keyword", |cx| items(cx) == ["SELECT"]);
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&w, &mut cx), "select");

    // msdb always exists and has user tables of its own.
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("use msdb");
    run(&w, "f5", &mut cx);
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("select * from sqlnook_none g where g.x = 1 ");
    assert_eq!(items(&mut cx), Vec::<String>::new());
    cx.simulate_keystrokes("ctrl-space");
    wait(&mut cx, "menu on request", |cx| items(cx).contains(&"AND".to_string()));
    cx.simulate_keystrokes("escape");
    assert_eq!(items(&mut cx), Vec::<String>::new());
}

#[gpui::test]
fn explorer_browses_and_completes_a_database(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    connect(&w, &mut cx);
    let db = format!("sqlnook_ui_{}", std::process::id());
    let explorer = w.read_with(&cx, |w, _| w.explorer.clone());
    let click = |label: &str, double: bool, cx: &mut VisualTestContext| {
        explorer.update(cx, |e, cx| e.click_label(label, double, cx));
        cx.run_until_parked();
    };
    let sees = |label: &str, cx: &mut VisualTestContext| {
        wait(cx, label, |cx| explorer.read_with(cx, |e, _| e.labels().iter().any(|l| l == label)));
    };
    let script = |sql: &str, cx: &mut VisualTestContext| {
        cx.simulate_keystrokes("ctrl-a");
        let tab = active(&w, cx);
        tab.update_in(cx, |t, window, cx| t.editor.update(cx, |e, cx| e.replace(sql.to_string(), window, cx)));
        let tab = run(&w, "f5", cx);
        tab.read_with(cx, |t, _| t.messages.iter().map(|m| m.1.to_string()).collect::<Vec<_>>().join("\n"))
    };

    script(&format!("CREATE DATABASE {db};"), &mut cx);
    let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        script(&format!("USE {db};\nGO\nCREATE TABLE Pet (PetId int PRIMARY KEY, Nick varchar(9));\nGO\nINSERT Pet VALUES (7, 'x');"), &mut cx);
        click(r"(localdb)\MSSQLLocalDB", false, &mut cx);
        sees(&db, &mut cx);
        click(&db, false, &mut cx);
        sees("Tables", &mut cx);
        click("Tables", false, &mut cx);
        click("dbo.Pet", false, &mut cx);
        sees("Nick", &mut cx);

        // A schema change shows up without a manual refresh.
        script("CREATE TABLE Owner (Id int);", &mut cx);
        sees("dbo.Owner", &mut cx);

        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("select p.ni from Pet p");
        for _ in 0.." from Pet p".len() {
            cx.simulate_keystrokes("left");
        }
        cx.simulate_keystrokes("ctrl-space");
        let tab = active(&w, &mut cx);
        wait(&mut cx, "column", |cx| {
            tab.read_with(cx, |t, cx| t.editor.read(cx).completion_menu_state().open)
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(text(&w, &mut cx), "select p.Nick from Pet p");
        click("PetId", true, &mut cx);
        assert_eq!(text(&w, &mut cx), "select p.NickPetId from Pet p");

        // Opens its own tab in the object's database.
        let saved = w.read_with(&cx, |w, _| w.connections[0].clone());
        explorer.update(&mut cx, |_, cx| {
            cx.emit(super::ExplorerEvent::Query { connection: saved, database: Some(db.clone()), sql: "SELECT * FROM dbo.Pet".into(), run: true })
        });
        cx.run_until_parked();
        let tab = active(&w, &mut cx);
        wait(&mut cx, "rows", |cx| tab.read_with(cx, |t, _| t.elapsed.is_some()));
        assert_eq!(cell(&tab, 0, &mut cx).as_deref(), Some("7"));
    }));
    let left = script(&format!("USE master; ALTER DATABASE {db} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {db}; SELECT DB_ID('{db}');"), &mut cx);
    if let Err(panic) = check {
        eprintln!("cleanup: {left}");
        std::panic::resume_unwind(panic);
    }
    let tab = active(&w, &mut cx);
    assert_eq!(cell(&tab, 0, &mut cx).as_deref(), None, "dropped: {left}");
}

#[gpui::test]
fn cells_are_edited_and_saved(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    connect(&w, cx);
    let db = format!("sqlnook_edit_{}", std::process::id());
    let script = |sql: &str, cx: &mut VisualTestContext| {
        let tab = active(&w, cx);
        tab.update_in(cx, |t, window, cx| {
            t.editor.update(cx, |e, cx| e.set_value(sql.to_string(), window, cx));
            t.editor.update(cx, |e, cx| e.focus(window, cx));
        });
        run(&w, "f5", cx)
    };
    let shown = |tab: &Entity<QueryTab>, row: usize, col: usize, cx: &mut VisualTestContext| {
        tab.read_with(cx, |t, cx| t.results[0].read(cx).delegate().value(row, col).map(str::to_string))
    };
    let select = |tab: &Entity<QueryTab>, row: usize, col: usize, cx: &mut VisualTestContext| {
        tab.update_in(cx, |t, window, cx| {
            t.results[0].update(cx, |g, cx| g.set_selected_cell(row, col + 1, cx));
            t.focus_results(window, cx);
        });
        cx.run_until_parked();
    };
    let edits = |tab: &Entity<QueryTab>, cx: &mut VisualTestContext| {
        tab.read_with(cx, |t, cx| t.results[0].read(cx).delegate().edits.len())
    };
    let editing = |tab: &Entity<QueryTab>, cx: &mut VisualTestContext| {
        tab.read_with(cx, |t, cx| t.results[0].read(cx).delegate().editor.is_some())
    };

    script(&format!("CREATE DATABASE {db};"), cx);
    let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        script(&format!("USE {db};\nGO\nCREATE TABLE Pet (Id int PRIMARY KEY, Nick varchar(9) NULL, Price decimal(9,2) NOT NULL);\nGO\nINSERT Pet VALUES (1, 'a', 1), (2, NULL, 2);"), cx);
        let tab = script("SELECT * FROM Pet", cx);

        // F2 edits, Escape takes back, Enter keeps.
        select(&tab, 0, 1, cx);
        cx.simulate_keystrokes("f2");
        wait(cx, "editor", |cx| editing(&tab, cx));
        cx.simulate_input("zzz");
        cx.simulate_keystrokes("escape");
        assert!(!editing(&tab, cx));
        assert_eq!((shown(&tab, 0, 1, cx).as_deref(), edits(&tab, cx)), (Some("a"), 0));
        cx.simulate_keystrokes("enter");
        assert!(editing(&tab, cx));
        cx.simulate_input("O'x");
        cx.simulate_keystrokes("enter");
        assert_eq!((shown(&tab, 0, 1, cx).as_deref(), edits(&tab, cx)), (Some("O'x"), 1));

        // An untouched NULL stays NULL.
        select(&tab, 1, 1, cx);
        cx.simulate_keystrokes("enter");
        assert!(editing(&tab, cx));
        cx.simulate_keystrokes("enter");
        assert_eq!((shown(&tab, 1, 1, cx), edits(&tab, cx)), (None, 1));
        select(&tab, 1, 2, cx);
        cx.simulate_keystrokes("f2");
        cx.simulate_input("3.456");
        // Saves with the editor still open.
        cx.simulate_keystrokes("ctrl-s");
        assert_eq!(edits(&tab, cx), 2);
        cx.run_until_parked();
        press_enter(cx);
        wait(cx, "save", |cx| tab.read_with(cx, |t, _| t.saving.is_none()) && edits(&tab, cx) == 0);
        assert_eq!(shown(&tab, 1, 2, cx).as_deref(), Some("3.46"), "what the server made of it");
        assert!(store.search_history("UPDATE Pet", 9).unwrap()[0].sql.contains("O''x"));
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();

        // A second change must find the row by its present values. NULL only where allowed.
        tab.update_in(cx, |t, window, cx| {
            t.set_null(0, 1, window, cx);
            t.set_null(0, 2, window, cx);
        });
        assert_eq!((shown(&tab, 0, 1, cx), edits(&tab, cx)), (None, 1));

        // Running again asks first.
        tab.update_in(cx, |t, window, cx| t.run(window, cx));
        cx.run_until_parked();
        assert!(!tab.read_with(cx, |t, _| t.is_running()));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_keystrokes("escape");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(edits(&tab, cx), 1);

        // An error keeps the change and says what happened.
        tab.update_in(cx, |t, _, cx| {
            t.set_value(0, 1, "much too long".into(), cx);
            t.store_changes(cx);
        });
        wait(cx, "error", |cx| tab.read_with(cx, |t, _| t.saving.is_none()));
        assert_eq!(edits(&tab, cx), 1);
        tab.read_with(cx, |t, _| assert!(t.messages.last().unwrap().1.contains("Nothing was saved")));
        tab.update_in(cx, |t, _, cx| t.discard_edits(cx));

        let tab = script("SELECT * FROM Pet", cx);
        assert_eq!(
            (shown(&tab, 0, 1, cx).as_deref(), shown(&tab, 1, 1, cx), shown(&tab, 1, 2, cx).as_deref()),
            (Some("O'x"), None, Some("3.46"))
        );
        // An empty table whose numbers come from the server, without a primary key.
        script("CREATE TABLE Test (Id bigint IDENTITY NOT NULL, Name varchar(255), Note varchar(9));", cx);
        let tab = script("-- all\nSELECT * FROM dbo.Test", cx);
        let rows = |cx: &mut VisualTestContext| tab.read_with(cx, |t, cx| t.results[0].read(cx).delegate().shown_rows());
        let changes = |cx: &mut VisualTestContext| tab.read_with(cx, |t, cx| t.results[0].read(cx).delegate().change_count());
        let save = |cx: &mut VisualTestContext| {
            tab.update_in(cx, |t, _, cx| t.store_changes(cx));
            wait(cx, "save", |cx| tab.read_with(cx, |t, _| t.saving.is_none()));
        };
        tab.update_in(cx, |t, window, cx| t.add_row(window, cx));
        wait(cx, "new row", |cx| editing(&tab, cx));
        // Tab goes on to the next column, and Insert to the next row.
        cx.simulate_input("one");
        cx.simulate_keystrokes("tab");
        cx.simulate_input("n1");
        cx.simulate_keystrokes("enter insert");
        assert!(editing(&tab, cx));
        cx.simulate_input("two");
        cx.simulate_keystrokes("shift-tab");
        assert!(!editing(&tab, cx), "the first column belongs to the server");
        assert_eq!((rows(cx), changes(cx)), (2, 2));
        save(cx);
        assert_eq!(changes(cx), 0);
        assert_eq!((shown(&tab, 0, 0, cx).as_deref(), shown(&tab, 0, 2, cx).as_deref()), (Some("1"), Some("n1")));
        assert_eq!((shown(&tab, 1, 0, cx).as_deref(), shown(&tab, 1, 2, cx)), (Some("2"), None));

        // Saved rows can be edited at once. A deleted one goes away when saved.
        select(&tab, 1, 1, cx);
        cx.simulate_keystrokes("f2");
        cx.simulate_input("TWO");
        cx.simulate_keystrokes("enter");
        select(&tab, 0, 1, cx);
        cx.simulate_keystrokes("delete");
        assert_eq!((rows(cx), changes(cx)), (2, 2));
        cx.simulate_keystrokes("delete");
        assert_eq!(changes(cx), 1, "Delete again keeps the row");
        cx.simulate_keystrokes("delete");
        save(cx);
        assert_eq!((rows(cx), changes(cx)), (1, 0));
        // The line on the screen is now another row than its number says.
        select(&tab, 0, 1, cx);
        cx.simulate_keystrokes("f2");
        cx.simulate_input("2");
        cx.simulate_keystrokes("enter");
        assert_eq!(shown(&tab, 1, 1, cx).as_deref(), Some("2"));
        // A new row that is not wanted after all.
        cx.simulate_keystrokes("insert escape delete");
        assert_eq!((rows(cx), changes(cx)), (1, 1));
        save(cx);
        let tab = script("SELECT * FROM dbo.Test", cx);
        assert_eq!((shown(&tab, 0, 0, cx).as_deref(), shown(&tab, 0, 1, cx).as_deref()), (Some("2"), Some("2")));
        assert_eq!(shown(&tab, 1, 0, cx), None);

        // Not a plain table.
        let tab = script("SELECT Id, COUNT(*) FROM Pet GROUP BY Id", cx);
        select(&tab, 0, 1, cx);
        cx.simulate_keystrokes("f2");
        wait(cx, "refusal", |cx| tab.read_with(cx, |t, _| matches!(t.origin.target, Some(Err(_)))));
        assert!(!editing(&tab, cx));
    }));
    let tab = active(&w, cx);
    tab.update(cx, |t, cx| t.discard_edits(cx));
    cx.executor().advance_clock(Duration::from_secs(1));
    let tab = script(&format!("USE master; ALTER DATABASE {db} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {db}; SELECT DB_ID('{db}');"), cx);
    let left = cell(&tab, 0, cx);
    if let Err(panic) = check {
        eprintln!("cleanup left: {left:?}");
        std::panic::resume_unwind(panic);
    }
    assert_eq!(left, None);
}

#[gpui::test]
fn file_tree_opens_folders_and_files(cx: &mut TestAppContext) {
    let root = std::env::temp_dir().join(format!("sqlnook-files-{}", std::process::id()));
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("b.sql"), "select 'b'").unwrap();
    std::fs::write(root.join("C.PKB"), "").unwrap();
    std::fs::write(root.join("notes.txt"), "not a script").unwrap();
    std::fs::write(root.join("sql"), "no extension").unwrap();
    std::fs::write(root.join("sub").join("a.sql"), "select 'a'").unwrap();
    let store = Arc::new(Store::in_memory().unwrap());
    store.set_setting(super::FOLDER, &root.to_string_lossy()).unwrap();
    let (w, mut cx) = open(&store, cx);
    let tree = w.read_with(&cx, |w, _| w.file_tree.clone());
    assert_eq!(tree.read_with(&cx, |t, _| t.names()), ["sub", "b.sql", "C.PKB"]);
    tree.update(&mut cx, |t, cx| t.click(root.join("sub"), true, cx));
    cx.run_until_parked();
    assert_eq!(tree.read_with(&cx, |t, _| t.names()), ["sub", "a.sql", "b.sql", "C.PKB"]);
    tree.update(&mut cx, |t, cx| t.click(root.join("sub").join("a.sql"), false, cx));
    cx.run_until_parked();
    assert_eq!(text(&w, &mut cx), "select 'a'");

    tree.update(&mut cx, |t, cx| t.collapse_all(cx));
    assert_eq!(tree.read_with(&cx, |t, _| t.names()), ["sub", "b.sql", "C.PKB"]);
    tree.update(&mut cx, |t, cx| t.close_root(cx));
    cx.run_until_parked();
    assert!(tree.read_with(&cx, |t, _| t.names()).is_empty());
    assert_eq!(text(&w, &mut cx), "select 'a'", "open files stay open");
    assert_eq!(store.setting(super::FOLDER).unwrap().as_deref(), Some(""), "stays closed after a restart");
    std::fs::remove_dir_all(&root).unwrap();
}

#[gpui::test]
fn opened_and_saved_files_are_listed_as_recent(cx: &mut TestAppContext) {
    let root = std::env::temp_dir().join(format!("sqlnook-recent-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    for name in ["a.sql", "b.sql", "c.sql"] {
        std::fs::write(root.join(name), name).unwrap();
    }
    let store = Arc::new(Store::in_memory().unwrap());
    store.set_setting(super::FOLDER, &root.to_string_lossy()).unwrap();
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    let tree = w.read_with(cx, |w, _| w.file_tree.clone());
    let names = |cx: &mut VisualTestContext| tree.read_with(cx, |t, _| t.names());
    cx.simulate_keystrokes("ctrl-alt-f");
    for name in ["a.sql", "b.sql"] {
        tree.update(cx, |t, cx| t.click(root.join(name), false, cx));
        cx.run_until_parked();
    }
    assert_eq!(names(cx), ["a.sql", "b.sql", "c.sql"], "the folder does not change");

    // The same keys again switch to the recent files, once the panel has the keyboard.
    cx.simulate_keystrokes("ctrl-alt-f");
    assert_eq!(names(cx), ["a.sql", "b.sql", "c.sql"]);
    cx.simulate_keystrokes("ctrl-alt-f");
    assert_eq!(names(cx), ["b.sql", "a.sql"]);
    assert_eq!(store.setting(super::SHOW_RECENT).unwrap().as_deref(), Some("1"), "stays so after a restart");

    let row = cx.debug_bounds("file-1").unwrap().center();
    cx.simulate_click(row, Modifiers::default());
    assert_eq!(text(&w, cx), "a.sql");
    assert_eq!(names(cx), ["b.sql", "a.sql"], "rows do not move under the pointer");
    cx.simulate_keystrokes("ctrl-s");
    assert_eq!(names(cx), ["a.sql", "b.sql"], "saving moves the file up");
    cx.simulate_keystrokes("ctrl-alt-f down enter");
    assert_eq!(text(&w, cx), "b.sql");

    w.update_in(cx, |w, window, cx| w.open_path(root.join("missing.sql"), window, cx));
    tree.update(cx, |_, cx| cx.emit(super::FileTreeEvent::ForgetRecent(root.join("b.sql"))));
    cx.run_until_parked();
    assert_eq!(names(cx), ["a.sql"]);
    assert_eq!(store.recent_files().unwrap().len(), 1);
    std::fs::remove_dir_all(&root).unwrap();
}

#[gpui::test]
fn git_panel_shows_stages_and_commits(cx: &mut TestAppContext) {
    let repo = Repository::new("ui");
    repo.write("a.sql", "select 1\r\nselect 2\r\n");
    repo.write("sub/b.sql", "select 'b'");
    let store = Arc::new(Store::in_memory().unwrap());
    store.set_setting(super::FOLDER, &repo.0.to_string_lossy()).unwrap();
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    let git = w.read_with(cx, |w, _| w.git.clone());
    assert!(git.read_with(cx, |g, _| g.status.is_none()), "Git does not run while the panel is hidden");
    let staged = || repo.states().into_iter().map(|s| s.2).collect::<Vec<_>>();
    let diff = |cx: &mut VisualTestContext| w.read_with(cx, |w, _| w.diff.clone());

    cx.simulate_keystrokes("ctrl-alt-g");
    cx.run_until_parked();
    assert_eq!(git.read_with(cx, |g, _| g.ready().unwrap().changes.len()), 2);

    // Space includes a file, Enter shows it.
    cx.simulate_keystrokes("down space");
    cx.run_until_parked();
    assert_eq!(staged(), [Staged::Yes, Staged::No]);
    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    assert_eq!(staged(), [Staged::No, Staged::No]);
    cx.simulate_keystrokes("space enter");
    cx.run_until_parked();
    let view = diff(cx).unwrap();
    assert_eq!(view.read_with(cx, |d, _| d.lines.clone().unwrap().unwrap().len()), 2);

    // The box stages without opening the file.
    w.update(cx, |w, cx| {
        w.diff = None;
        cx.notify();
    });
    click("stage-1", MouseButton::Left, Modifiers::default(), 1, cx);
    assert_eq!(staged(), [Staged::Yes, Staged::Yes]);
    click("stage-1", MouseButton::Left, Modifiers::default(), 1, cx);
    assert_eq!(staged(), [Staged::Yes, Staged::No]);
    assert!(diff(cx).is_none());
    git.update_in(cx, |g, _, cx| cx.emit(super::GitEvent::Show(g.ready().unwrap().changes[0].clone())));

    // Ctrl+Enter commits here instead of running the query behind it.
    git.update_in(cx, |g, window, cx| g.message.update(cx, |m, cx| m.focus(window, cx)));
    cx.simulate_keystrokes("ctrl-enter");
    assert_eq!(repo.states().len(), 2, "not without a message");
    cx.simulate_input("first");
    cx.simulate_keystrokes("ctrl-enter");
    cx.run_until_parked();
    assert_eq!(repo.states().len(), 1);
    git.read_with(cx, |g, cx| {
        assert_eq!((g.problem.clone(), g.message.read(cx).value().to_string()), (None, String::new()));
        assert!(!g.is_working());
    });
    assert!(diff(cx).is_none(), "a committed file has no difference any more");

    // Unsaved text is not in the commit, which is worth a question.
    w.update_in(cx, |w, window, cx| w.open_path(repo.0.join("a.sql"), window, cx));
    cx.simulate_input("-- x");
    cx.simulate_keystrokes("ctrl-s");
    cx.run_until_parked();
    let changes = git.read_with(cx, |g, _| g.ready().unwrap().changes.clone());
    assert_eq!(changes.len(), 2, "saving refreshes the panel");
    git.update(cx, |g, cx| g.stage(changes, true, cx));
    cx.run_until_parked();
    cx.simulate_input("y");
    click("change-0", MouseButton::Left, Modifiers::default(), 1, cx);
    assert!(diff(cx).is_some());
    // F5 shows the hidden query instead of running it.
    cx.simulate_keystrokes("f5");
    cx.run_until_parked();
    assert!(diff(cx).is_none());
    assert!(active(&w, cx).read_with(cx, |t, _| !t.is_running()));
    git.update_in(cx, |g, window, cx| {
        g.message.update(cx, |m, cx| m.set_value("second", window, cx));
        g.request_commit(cx);
    });
    cx.run_until_parked();
    assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
    assert_eq!(repo.states().len(), 2);
    cx.simulate_keystrokes("tab");
    press_enter(cx);
    cx.run_until_parked();
    assert_eq!(repo.states(), []);
}

#[gpui::test]
fn bookmarks_navigate_follow_edits_and_survive_closing(cx: &mut TestAppContext) {
    let file = std::env::temp_dir().join(format!("sqlnook-bookmarks-{}.sql", std::process::id()));
    std::fs::write(&file, "a\nb\nc\nd\ne").unwrap();
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut vcx) = open(&store, cx);
    let line = |w: &Entity<Workspace>, cx: &mut VisualTestContext| {
        active(w, cx).read_with(cx, |t, cx| t.editor.read(cx).cursor_position().line)
    };
    let rows = |w: &Entity<Workspace>, cx: &mut VisualTestContext| active(w, cx).read_with(cx, |t, _| t.bookmarks.rows());

    w.update_in(&mut vcx, |w, window, cx| w.open_path(file.clone(), window, cx));
    vcx.run_until_parked();
    vcx.simulate_keystrokes("ctrl-home down ctrl-f2 down down ctrl-f2 f2");
    assert_eq!(line(&w, &mut vcx), 1, "F2 wraps to the first bookmark");
    vcx.simulate_keystrokes("shift-f2");
    assert_eq!(line(&w, &mut vcx), 3, "Shift+F2 wraps to the last one");
    vcx.simulate_keystrokes("ctrl-home enter");
    assert_eq!(rows(&w, &mut vcx), [2, 4]);
    vcx.simulate_keystrokes("ctrl-z");
    assert_eq!(rows(&w, &mut vcx), [1, 3]);
    vcx.simulate_keystrokes("f2 ctrl-f2");
    assert_eq!(rows(&w, &mut vcx), [3], "Ctrl+F2 on a bookmark removes it");

    // Closing the file and opening it later.
    vcx.simulate_keystrokes("ctrl-f4 tab");
    press_enter(&mut vcx);
    assert_eq!(active(&w, &mut vcx).read_with(&vcx, |t, _| t.path.clone()), None, "the file is closed");
    w.update_in(&mut vcx, |w, window, cx| w.open_path(file.clone(), window, cx));
    vcx.run_until_parked();
    assert_eq!(rows(&w, &mut vcx), [3]);

    // An unsaved query, after restarting the program.
    vcx.simulate_keystrokes("ctrl-n x enter y ctrl-f2");
    vcx.executor().advance_clock(Duration::from_secs(1));
    vcx.run_until_parked();
    drop(w);
    let (w, mut vcx) = open(&store, cx);
    assert_eq!(rows(&w, &mut vcx), [1]);
    std::fs::remove_file(&file).unwrap();
}

fn click(selector: &'static str, button: MouseButton, modifiers: Modifiers, count: usize, cx: &mut VisualTestContext) {
    cx.run_until_parked();
    let position = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not visible")).center();
    for click_count in 1..=count {
        cx.simulate_event(MouseDownEvent { position, button, modifiers, click_count, first_mouse: false });
        cx.simulate_event(MouseUpEvent { position, button, modifiers, click_count });
    }
    cx.run_until_parked();
}

/// Buttons react when the key is released, which `simulate_keystrokes` leaves out.
fn press_enter(cx: &mut VisualTestContext) {
    cx.simulate_keystrokes("enter");
    cx.simulate_event(KeyUpEvent { keystroke: Keystroke::parse("enter").unwrap() });
    cx.run_until_parked();
}

#[gpui::test]
fn history_click_previews_and_double_click_keeps(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    for sql in ["select 'old'", "select 'new'"] {
        let entry = crate::store::HistoryEntry {
            id: 0,
            executed_at: 0,
            server: String::new(),
            database: String::new(),
            sql: sql.into(),
            duration_ms: 0,
            rows: 0,
            outcome: "ok".into(),
        };
        store.add_history(&entry).unwrap();
    }
    let (w, mut cx) = open(&store, cx);
    let titles = |cx: &mut VisualTestContext| {
        w.read_with(cx, |w, cx| w.tabs.iter().map(|t| t.read(cx).title.to_string()).collect::<Vec<_>>())
    };
    let none = Modifiers::default();
    cx.simulate_keystrokes("ctrl-alt-h");
    click("history-0", MouseButton::Left, none, 1, &mut cx);
    assert_eq!(text(&w, &mut cx), "select 'new'");
    click("history-1", MouseButton::Left, none, 1, &mut cx);
    assert_eq!(text(&w, &mut cx), "select 'old'");
    assert_eq!(titles(&mut cx), ["Query 1", "History"], "single clicks share one tab");

    click("history-0", MouseButton::Left, none, 2, &mut cx);
    assert_eq!(titles(&mut cx), ["Query 1", "Query 2"], "a double-click keeps it");
    click("history-1", MouseButton::Left, none, 1, &mut cx);
    assert_eq!(titles(&mut cx), ["Query 1", "Query 2", "History"]);

    // Typing makes it the user's own, so the next click must not overwrite it.
    cx.simulate_input("-- mine");
    click("history-0", MouseButton::Left, none, 1, &mut cx);
    assert_eq!(titles(&mut cx), ["Query 1", "Query 2", "Query 3", "History"]);

    click("tab-1", MouseButton::Middle, none, 1, &mut cx);
    assert_eq!(titles(&mut cx), ["Query 1", "Query 3", "History"]);
}

#[gpui::test]
fn connect_dialog_follows_the_engine_and_reports_what_is_missing(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (_w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    cx.executor().allow_parking();
    let form = cx.update(|window, cx| cx.new(|cx| ConnectForm::new(SavedConnection::default(), &[], window, cx)));
    let values = |cx: &mut VisualTestContext| form.read_with(cx, |f, cx| f.values(cx));
    form.update_in(cx, |f, window, cx| f.set_engine(Engine::Postgres, window, cx));
    assert_eq!(values(cx), (Engine::Postgres, "localhost".into(), "postgres".into()));
    form.update_in(cx, |f, window, cx| f.set_engine(Engine::Oracle, window, cx));
    assert_eq!(values(cx), (Engine::Oracle, "".into(), "".into()), "Oracle has no usual service or user");
    form.update_in(cx, |f, window, cx| f.set_engine(Engine::MySql, window, cx));
    assert_eq!(values(cx), (Engine::MySql, "localhost".into(), "root".into()));

    // Port 1 never has a server.
    form.update_in(cx, |f, window, cx| f.set_server("127.0.0.1:1", window, cx));
    wait(cx, "the check", |cx| form.read_with(cx, |f, _| f.missing().is_some()));
    let url = form.read_with(cx, |f, _| f.missing().unwrap().url);
    assert!(url.starts_with("https://dev.mysql.com/"), "{url}");

    form.update_in(cx, |f, window, cx| f.set_engine(Engine::SqlServer, window, cx));
    assert_eq!(values(cx).2, "", "root is not a SQL Server login");
    assert!(form.read_with(cx, |f, _| f.missing().is_none()));
}

#[gpui::test]
fn connect_dialog_tests_the_connection(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (_w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    cx.executor().allow_parking();
    let form = cx.update(|window, cx| cx.new(|cx| ConnectForm::new(SavedConnection::default(), &[], window, cx)));
    let outcome = |cx: &mut VisualTestContext| form.read_with(cx, |f, cx| f.test_outcome(cx));
    form.update_in(cx, |f, window, cx| {
        f.set_server("", window, cx);
        f.test_connection(cx);
    });
    assert_eq!(outcome(cx), None, "nothing to test without a server");

    form.update_in(cx, |f, window, cx| {
        f.set_server(r"(localdb)\MSSQLLocalDB", window, cx);
        f.test_connection(cx);
    });
    wait(cx, "the test", |cx| outcome(cx).is_some());
    let text = outcome(cx).unwrap().unwrap();
    assert!(text.starts_with("Connected to SQL Server ") && text.contains("database master"), "{text}");

    form.update_in(cx, |f, window, cx| f.set_database("sqlnook_no_such_db", window, cx));
    assert_eq!(outcome(cx), None, "the outcome was for another database");
    form.update_in(cx, |f, _, cx| f.test_connection(cx));
    wait(cx, "the failing test", |cx| outcome(cx).is_some());
    assert!(outcome(cx).unwrap().unwrap_err().contains("sqlnook_no_such_db"));
    assert_eq!(store.connections().unwrap().len(), 0, "a test saves nothing");
}

#[gpui::test]
fn a_failed_connect_keeps_the_dialog_and_an_edit_keeps_the_connection(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    cx.executor().allow_parking();
    let shown = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
    let labels = |cx: &mut VisualTestContext| w.read_with(cx, |w, cx| w.explorer.read(cx).labels());

    let form = w.update_in(cx, |w, window, cx| w.open_connect(None, window, cx));
    cx.run_until_parked();
    form.update_in(cx, |f, window, cx| {
        f.set_name("Local", window, cx);
        f.set_server(r"(localdb)\MSSQLLocalDB", window, cx);
        f.set_database("sqlnook_no_such_db", window, cx);
    });
    cx.simulate_keystrokes("enter");
    assert!(form.read_with(cx, |f, cx| f.is_connecting(cx)), "Enter connects and the button shows it");
    wait(cx, "the failure", |cx| form.read_with(cx, |f, cx| f.test_outcome(cx).is_some()));
    assert!(shown(cx), "the form stays for another try");
    assert_eq!(store.connections().unwrap().len(), 0);

    form.update_in(cx, |f, window, cx| {
        f.set_database("", window, cx);
        f.connect(cx);
    });
    wait(cx, "the connection", |cx| !shown(cx));
    let tab = active(&w, cx);
    assert!(tab.read_with(cx, |t, _| t.link == Link::Online));
    let first = store.connections().unwrap().remove(0);
    assert_eq!((first.name.as_str(), tab.read_with(cx, |t, _| t.connection_id)), ("Local", Some(first.id)));
    assert_eq!(labels(cx), ["Local"]);

    let form = w.update_in(cx, |w, window, cx| w.open_connect(Some(first.clone()), window, cx));
    cx.run_until_parked();
    form.update_in(cx, |f, window, cx| {
        f.set_name("Renamed", window, cx);
        f.set_database("msdb", window, cx);
        f.save(cx);
    });
    cx.run_until_parked();
    assert!(!shown(cx));
    let edited = SavedConnection { name: "Renamed".into(), database: "msdb".into(), ..first };
    assert_eq!(store.connections().unwrap(), [edited.clone()]);
    assert_eq!(labels(cx), ["Renamed"]);
    assert!(tab.read_with(cx, |t, _| t.link == Link::Online), "saving does not touch open sessions");

    // Two entries for the same database would be the same connection.
    let other = SavedConnection { id: 0, name: "Other".into(), database: "master".into(), ..edited.clone() };
    let id = store.save_connection(&other, 0).unwrap();
    w.update(cx, |w, cx| w.set_connections(store.connections().unwrap(), cx));
    let form = w.update_in(cx, |w, window, cx| w.open_connect(Some(SavedConnection { id, ..other }), window, cx));
    form.update_in(cx, |f, window, cx| {
        f.set_database("msdb", window, cx);
        f.save(cx);
    });
    cx.run_until_parked();
    assert!(shown(cx), "refused with a reason");
    assert_eq!(store.connections().unwrap().len(), 2);
}

#[gpui::test]
fn the_keyboard_walks_through_the_trees(cx: &mut TestAppContext) {
    let root = std::env::temp_dir().join(format!("sqlnook-keys-{}", std::process::id()));
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub").join("a.sql"), "select 'a'").unwrap();
    let store = Arc::new(Store::in_memory().unwrap());
    store.set_setting(super::FOLDER, &root.to_string_lossy()).unwrap();
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    let tree = w.read_with(cx, |w, _| w.file_tree.clone());
    cx.simulate_keystrokes("ctrl-alt-f down right");
    cx.run_until_parked();
    assert_eq!(tree.read_with(cx, |t, _| t.names()), ["sub", "a.sql"]);
    cx.simulate_keystrokes("left");
    assert_eq!(tree.read_with(cx, |t, _| t.names()), ["sub"]);
    cx.simulate_keystrokes("escape");
    cx.simulate_input("x");
    assert_eq!(text(&w, cx), "x", "Escape returns to the editor");
    cx.simulate_keystrokes("backspace ctrl-alt-f right");
    // The folder has to be read before Right can go into it.
    cx.run_until_parked();
    cx.simulate_keystrokes("right enter");
    cx.run_until_parked();
    assert_eq!(text(&w, cx), "select 'a'");
    std::fs::remove_dir_all(&root).unwrap();

    cx.executor().allow_parking();
    connect(&w, cx);
    let explorer = w.read_with(cx, |w, _| w.explorer.clone());
    let labels = |cx: &mut VisualTestContext| explorer.read_with(cx, |e, _| e.labels());
    cx.simulate_keystrokes("f8 down right");
    wait(cx, "databases", |cx| labels(cx).iter().any(|l| l == "master"));
    cx.simulate_keystrokes("right");
    assert_ne!(explorer.read_with(cx, |e, _| e.selected_label()), Some(labels(cx)[0].clone()));
    cx.simulate_keystrokes("end home left");
    assert_eq!(labels(cx).len(), 1);
}

#[gpui::test]
fn the_bar_switches_connection_and_database(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let saved = |name: &str, database: &str| SavedConnection {
        id: 0,
        name: name.into(),
        engine: Engine::SqlServer,
        server: r"(localdb)\MSSQLLocalDB".into(),
        database: database.into(),
        user: String::new(),
        encrypt: true,
        trust_cert: false,
        color: 0,
    };
    let first = store.save_connection(&saved("First", "master"), 1).unwrap();
    let second = store.save_connection(&saved("Second", "msdb"), 2).unwrap();
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    cx.executor().allow_parking();
    let finished = |cx: &mut VisualTestContext| {
        let tab = active(&w, cx);
        wait(cx, "query", |cx| tab.read_with(cx, |t, _| !t.is_running() && t.elapsed.is_some()));
        tab
    };
    let list = |cx: &mut VisualTestContext| w.read_with(cx, |w, _| w.target.connection.clone());
    let shown = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        w.read_with(cx, |w, cx| {
            let database = w.target.database.read(cx).selected_value().cloned();
            (w.target.connection.read(cx).selected_value().copied(), database)
        })
    };

    // F5 without a connection opens the list, not the dialog, and runs after the choice.
    cx.simulate_input("select db_name()");
    cx.simulate_keystrokes("f5");
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
    cx.simulate_input("Second");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    let tab = finished(cx);
    assert_eq!(cell(&tab, 0, cx).as_deref(), Some("msdb"));
    assert_eq!(shown(cx), (Some(second), Some("msdb".into())));

    // The mouse opens a list too.
    wait(cx, "database names", |cx| w.read_with(cx, |w, _| w.target.has_databases()));
    click("target-database", MouseButton::Left, Modifiers::default(), 1, cx);
    cx.run_until_parked();
    cx.simulate_input("tempdb");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    wait(cx, "a click and a name", |cx| tab.read_with(cx, |t, _| t.database == "tempdb"));
    w.update_in(cx, |w, window, cx| w.pick_database("msdb".into(), window, cx));
    wait(cx, "msdb", |cx| tab.read_with(cx, |t, _| t.database == "msdb"));

    // A click in the tree opens a row and gives the tree the keyboard.
    let explorer = w.read_with(cx, |w, _| w.explorer.clone());
    click("explorer-0", MouseButton::Left, Modifiers::default(), 1, cx);
    wait(cx, "databases", |cx| explorer.read_with(cx, |e, _| e.labels().iter().any(|l| l == "master")));
    cx.simulate_keystrokes("left");
    assert_eq!(explorer.read_with(cx, |e, _| e.labels().len()), 2, "Left closes what the click opened");
    cx.simulate_keystrokes("escape");

    // Another database keeps the session, so temp tables survive.
    w.update_in(cx, |w, window, cx| w.pick_database("tempdb".into(), window, cx));
    wait(cx, "tempdb", |cx| tab.read_with(cx, |t, _| t.database == "tempdb"));
    assert!(tab.read_with(cx, |t, _| t.link == Link::Online));
    let tab = run(&w, "f5", cx);
    assert_eq!(cell(&tab, 0, cx).as_deref(), Some("tempdb"));
    assert_eq!(shown(cx).1.as_deref(), Some("tempdb"));
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(store.load_tabs().unwrap()[0].database, "tempdb", "kept for the next start");
    assert_eq!(store.search_history("", 10).unwrap().len(), 2, "the switch itself is not in the history");

    // An open transaction is not thrown away without asking.
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("begin tran");
    run(&w, "f5", cx);
    list(cx).update(cx, |_, cx| cx.emit(gpui_component::select::SelectEvent::Confirm(Some(first))));
    cx.run_until_parked();
    assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
    assert!(tab.read_with(cx, |t, _| t.transaction && t.connection_id == Some(second)));
    cx.simulate_keystrokes("tab");
    press_enter(cx);
    wait(cx, "the other connection", |cx| {
        tab.read_with(cx, |t, _| t.link == Link::Online && t.connection_id == Some(first) && !t.transaction)
    });
    assert_eq!(shown(cx), (Some(first), Some("master".into())));
}

/// Needs `SQLNOOK_TEST_MYSQL` and `SQLNOOK_TEST_MYSQL_PASSWORD`. Oracle takes the same path: a schema is a database there.
#[gpui::test]
#[ignore]
fn schemas_switch_and_complete_across(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    cx.executor().allow_parking();
    let options = ConnectOptions {
        engine: Engine::MySql,
        server: std::env::var("SQLNOOK_TEST_MYSQL").expect("SQLNOOK_TEST_MYSQL"),
        database: String::new(),
        auth: Auth::Sql { user: "root".into(), password: std::env::var("SQLNOOK_TEST_MYSQL_PASSWORD").unwrap_or_default() },
        encrypt: true,
        trust_cert: false,
    };
    let tab = active(&w, cx);
    tab.update_in(cx, |t, window, cx| t.connect(options, window, cx));
    wait(cx, "connection", |cx| tab.read_with(cx, |t, _| t.link == Link::Online));
    let replace = |sql: &str, cx: &mut VisualTestContext| {
        tab.update_in(cx, |t, window, cx| {
            t.focus_editor(window, cx);
            let text = sql.to_string();
            t.editor.update(cx, |e, cx| e.set_value(text, window, cx))
        });
    };
    let (a, b) = (format!("sqlnook_test_ui_a{}", std::process::id()), format!("sqlnook_test_ui_b{}", std::process::id()));
    replace(
        &format!("CREATE DATABASE {a}; CREATE DATABASE {b}; CREATE TABLE {a}.pet (nick int); CREATE TABLE {b}.owner (surname int);"),
        cx,
    );
    run(&w, "f5", cx);
    let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tab.update_in(cx, |t, window, cx| t.switch_database(&a, window, cx));
        wait(cx, "the schema", |cx| tab.read_with(cx, |t, _| t.database == a));
        let items = |cx: &mut VisualTestContext| {
            tab.read_with(cx, |t, cx| {
                let menu = t.editor.read(cx).completion_menu_state();
                menu.items.iter().filter(|_| menu.open).map(|i| i.label.clone()).collect::<Vec<_>>()
            })
        };
        let suggests = |sql: &str, name: &str, cx: &mut VisualTestContext| {
            replace("", cx);
            cx.simulate_input(sql);
            // Names that are still loading are left out of the first list.
            wait(cx, name, |cx| {
                cx.simulate_keystrokes("ctrl-space");
                items(cx).iter().any(|i| i == name)
            });
            let found = items(cx);
            cx.simulate_keystrokes("escape");
            found
        };
        let own = suggests("select * from ", "pet", cx);
        assert!(own.contains(&b) && !own.contains(&"owner".to_string()), "{own:?}");
        suggests(&format!("select * from {b}."), "owner", cx);
        let columns = suggests(&format!("select * from {b}.owner o where o."), "surname", cx);
        assert!(!columns.contains(&"nick".to_string()), "{columns:?}");
    }));
    replace(&format!("DROP DATABASE {a}; DROP DATABASE {b};"), cx);
    run(&w, "f5", cx);
    let left = tab.read_with(cx, |t, _| t.messages.iter().map(|m| m.1.to_string()).collect::<Vec<_>>().join("\n"));
    if let Err(panic) = check {
        eprintln!("cleanup: {left}");
        std::panic::resume_unwind(panic);
    }
}

#[gpui::test]
fn cells_are_selected_and_copied(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    connect(&w, cx);
    cx.simulate_input("select * from (values (1, 'a', 0.5), (2, null, 1.25), (3, 'c', 2)) t (id, nick, price)");
    let tab = run(&w, "f5", cx);
    cx.run_until_parked();
    let copied = |keys: &str, cx: &mut VisualTestContext| {
        cx.simulate_keystrokes(keys);
        cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default()
    };
    let none = Modifiers::default();
    let left = |selector, modifiers, cx: &mut VisualTestContext| click(selector, MouseButton::Left, modifiers, 1, cx);
    let selected = |cx: &mut VisualTestContext| tab.read_with(cx, |t, _| t.selected.clone());

    // One cell is copied as it is, and clicking it again changes nothing.
    left("cell-0-2", none, cx);
    left("cell-0-2", none, cx);
    assert_eq!(copied("ctrl-c", cx), "a");
    assert_eq!(copied("ctrl-shift-c", cx), "nick\r\na\r\n");
    assert_eq!(selected(cx), None);

    // Dragging, also upwards, and the button is up afterwards.
    let at = |selector, cx: &mut VisualTestContext| cx.debug_bounds(selector).unwrap().center();
    let (from, to, away) = (at("cell-2-3", cx), at("cell-1-2", cx), at("cell-0-1", cx));
    let (button, modifiers) = (MouseButton::Left, none);
    cx.simulate_event(MouseDownEvent { position: from, button, modifiers, click_count: 1, first_mouse: false });
    cx.simulate_event(MouseMoveEvent { position: to, pressed_button: Some(button), modifiers });
    cx.simulate_event(MouseUpEvent { position: to, button, modifiers, click_count: 1 });
    cx.simulate_event(MouseMoveEvent { position: away, pressed_button: None, modifiers });
    assert_eq!(copied("ctrl-c", cx), "NULL\t1.25\r\nc\t2.00\r\n");
    assert_eq!(selected(cx).as_deref(), Some("4 cells selected · Sum 3.25"));

    // Shift extends from the first cell, with the mouse and the keyboard.
    left("cell-0-1", none, cx);
    left("cell-1-2", Modifiers { shift: true, ..none }, cx);
    assert_eq!(copied("ctrl-c", cx), "1\ta\r\n2\tNULL\r\n");
    assert_eq!(copied("shift-down shift-left ctrl-c", cx), "1\r\n2\r\n3\r\n");
    assert_eq!(copied("shift-down ctrl-c", cx), "1\r\n2\r\n3\r\n", "ends at the last row");
    assert_eq!(copied("up ctrl-c", cx), "2", "an arrow alone moves on from the current cell");

    // Rows by number, columns by header, and Ctrl for some more.
    left("cell-0-0", none, cx);
    left("cell-2-0", Modifiers { control: true, ..none }, cx);
    assert_eq!(copied("ctrl-shift-c", cx), "id\tnick\tprice\r\n1\ta\t0.50\r\n3\tc\t2.00\r\n");
    left("header-3", none, cx);
    assert_eq!(copied("ctrl-c", cx), "0.50\r\n1.25\r\n2.00\r\n");
    left("cell-0-1", Modifiers { control: true, ..none }, cx);
    assert_eq!(copied("ctrl-c", cx), "1\t0.50\r\n\t1.25\r\n\t2.00\r\n");

    let all = "1\ta\t0.50\r\n2\tNULL\t1.25\r\n3\tc\t2.00\r\n";
    assert_eq!(copied("ctrl-a ctrl-c", cx), all);
    left("cell-1-1", none, cx);
    left("header-0", none, cx);
    assert_eq!(copied("ctrl-c", cx), all);

    // A right click keeps a selection it is part of, and otherwise selects.
    left("cell-0-1", none, cx);
    left("cell-1-1", Modifiers { shift: true, ..none }, cx);
    click("cell-1-1", MouseButton::Right, none, 1, cx);
    // The first Escape closes the menu, not the selection.
    cx.simulate_keystrokes("escape");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(copied("ctrl-c", cx), "1\r\n2\r\n");
    click("cell-2-2", MouseButton::Right, none, 1, cx);
    cx.simulate_keystrokes("escape");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(copied("ctrl-c", cx), "c");

    // Escape takes the selection away, and the arrow keys start again.
    cx.simulate_keystrokes("escape");
    assert_eq!(copied("ctrl-c", cx), "c", "nothing new is copied");
    assert!(tab.read_with(cx, |t, cx| t.results[0].read(cx).delegate().selection.head().is_none()));
    cx.simulate_keystrokes("down");
    assert!(tab.read_with(cx, |t, cx| t.results[0].read(cx).delegate().selection.head().is_some()));
}

#[gpui::test]
fn dragging_out_of_the_grid_scrolls(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    connect(&w, cx);
    cx.simulate_input("select top 500 row_number() over (order by a.object_id) from sys.all_objects a");
    let tab = run(&w, "f5", cx);
    cx.run_until_parked();
    let from = cx.debug_bounds("cell-1-1").unwrap().center();
    let bounds = tab.read_with(cx, |t, cx| t.results[0].read(cx).delegate().bounds.get());
    let below = gpui::point(from.x, bounds.bottom() + gpui::px(30.));
    let (button, modifiers) = (MouseButton::Left, Modifiers::default());
    let lines = |cx: &mut VisualTestContext| {
        tab.read_with(cx, |t, cx| t.results[0].read(cx).delegate().selected_rows().len())
    };
    cx.simulate_event(MouseDownEvent { position: from, button, modifiers, click_count: 1, first_mouse: false });
    cx.simulate_event(MouseMoveEvent { position: below, pressed_button: Some(button), modifiers });
    for _ in 0..300 {
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
    assert_eq!(lines(cx), 499, "from the second row to the last one");
    cx.simulate_event(MouseUpEvent { position: below, button, modifiers, click_count: 1 });
    cx.executor().advance_clock(Duration::from_secs(1));
    assert!(cx.debug_bounds("cell-499-1").is_some(), "the last row is on the screen");
}

#[gpui::test]
fn a_connection_has_a_color_and_tabs_say_where_they_are(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let saved = SavedConnection {
        name: "Prod".into(),
        engine: Engine::Oracle,
        server: "nowhere.invalid:1521/x".into(),
        database: "APP".into(),
        user: "sqlnook_no_such_user".into(),
        ..Default::default()
    };
    // The form looks for missing software on another thread.
    cx.executor().allow_parking();
    let id = store.save_connection(&saved, 1).unwrap();
    store.save_connection(&SavedConnection { name: "Test".into(), server: "other.invalid".into(), color: 2, ..saved.clone() }, 0).unwrap();
    store.save_tabs(&[crate::store::SavedTab { title: "Query 1".into(), connection: Some(id), ..Default::default() }]).unwrap();
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    let form = w.update_in(cx, |w, window, cx| w.open_connect(Some(SavedConnection { id, ..saved.clone() }), window, cx));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    click("color-1", MouseButton::Left, Modifiers::default(), 1, cx);
    // Belongs to the other connection.
    click("color-2", MouseButton::Left, Modifiers::default(), 1, cx);
    form.update(cx, |f, cx| f.save(cx));
    cx.run_until_parked();
    let colors: Vec<_> = store.connections().unwrap().into_iter().map(|c| (c.name, c.color)).collect();
    assert_eq!(colors, [("Prod".to_string(), 1), ("Test".to_string(), 2)]);
    let tab = active(&w, cx);
    let lines = w.read_with(cx, |w, cx| w.describe_tab(tab.read(cx)));
    let text: Vec<String> = lines.into_iter().map(|(label, value)| format!("{label}: {value}")).collect();
    assert_eq!(
        text,
        ["Connection: Prod", "Server: nowhere.invalid:1521/x (Oracle)", "Schema: APP", "User: sqlnook_no_such_user", "State: Not connected"]
    );
}

#[gpui::test]
fn objects_are_scripted_and_designed(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let saved = SavedConnection { server: r"(localdb)\MSSQLLocalDB".into(), encrypt: true, ..Default::default() };
    let saved = SavedConnection { id: store.save_connection(&saved, 1).unwrap(), ..saved };
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    connect(&w, cx);
    let explorer = w.read_with(cx, |w, _| w.explorer.clone());
    let db = format!("sqlnook_menu_{}", std::process::id());
    let script = |sql: &str, cx: &mut VisualTestContext| {
        w.update_in(cx, |w, window, cx| drop(w.new_query("", window, cx)));
        wait(cx, "connection", |cx| active(&w, cx).read_with(cx, |t, _| t.link == Link::Online));
        cx.simulate_keystrokes("ctrl-a");
        active(&w, cx).update_in(cx, |t, window, cx| t.editor.update(cx, |e, cx| e.replace(sql.to_string(), window, cx)));
        run(&w, "f5", cx).read_with(cx, |t, _| t.messages.iter().map(|m| m.1.to_string()).collect::<Vec<_>>().join("\n"))
    };
    // The script of the next action.
    let opened = |start: &str, cx: &mut VisualTestContext| {
        wait(cx, start, |cx| text(&w, cx).starts_with(start));
        let tab = active(&w, cx);
        assert_eq!(tab.read_with(cx, |t, _| t.options.clone().unwrap().database), db);
        text(&w, cx)
    };
    script(&format!("CREATE DATABASE {db};\nGO\nUSE {db};\nGO\nCREATE TABLE Pet (Id int PRIMARY KEY);\nGO\nCREATE PROC Feed @n int AS SELECT 1;"), cx);
    let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for label in [saved.server.as_str(), &db, "Tables", "Procedures"] {
            wait(cx, label, |cx| explorer.read_with(cx, |e, _| e.labels().iter().any(|l| l == label)));
            explorer.update(cx, |e, cx| e.click_label(label, false, cx));
        }
        wait(cx, "objects", |cx| explorer.read_with(cx, |e, _| e.labels().iter().any(|l| l == "dbo.Feed")));

        explorer.update(cx, |e, cx| e.open_script("dbo.Pet", true, false, cx));
        assert!(opened("CREATE TABLE dbo.Pet", cx).contains("Id int NOT NULL"));
        explorer.update(cx, |e, cx| e.open_script("dbo.Pet", false, true, cx));
        assert_eq!(opened("DROP", cx), "DROP TABLE dbo.Pet;\n");
        explorer.update(cx, |e, cx| e.open_call("dbo.Feed", cx));
        assert_eq!(opened("EXEC", cx), "EXEC dbo.Feed\n    @n = <@n, int>;\n");

        // Everything is chosen at first; Enter writes the script.
        explorer.update_in(cx, |e, window, cx| e.open_generator("dbo.Pet", window, cx));
        wait(cx, "dialog", |cx| cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_keystrokes("enter");
        let all = opened("CREATE TABLE dbo.Pet", cx);
        assert!(all.contains("CREATE PROC Feed"), "{all}");
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));

        // The name has the focus; Enter adds a column whose name is typed next.
        explorer.update_in(cx, |e, window, cx| e.open_design("dbo.Pet", window, cx));
        wait(cx, "dialog", |cx| cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.simulate_input("Nick");
        // Escape does not throw this away.
        cx.simulate_keystrokes("escape");
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_keystrokes("tab");
        cx.simulate_input("varchar(9)");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let button = cx.debug_bounds("write-script").expect("the button").center();
        cx.simulate_click(button, Modifiers::default());
        assert_eq!(opened("ALTER", cx), "ALTER TABLE dbo.Pet ADD Nick varchar(9) NULL;\n");
        let tab = run(&w, "f5", cx);
        assert!(tab.read_with(cx, |t, _| !t.messages.iter().any(|m| m.0 == crate::db::MessageKind::Error)));
    }));
    let left = script(&format!("USE master; ALTER DATABASE {db} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {db};"), cx);
    if let Err(panic) = check {
        eprintln!("cleanup: {left}");
        std::panic::resume_unwind(panic);
    }
}

/// The page, the loaded rows, whether there are more, and the first and last value on the page.
fn page(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> (usize, usize, bool, String, String) {
    tab.read_with(cx, |t, cx| {
        let grid = t.results[t.active_result].read(cx).delegate();
        let value = |line| grid.value(grid.row_at(line), 0).unwrap_or_default().to_string();
        (grid.page(), grid.total_rows(), grid.more, value(0), value(grid.shown_rows() - 1))
    })
}

fn turn(tab: &Entity<QueryTab>, keys: &str, cx: &mut VisualTestContext) {
    tab.update_in(cx, |t, window, cx| t.focus_results(window, cx));
    cx.simulate_keystrokes(keys);
    wait(cx, "page", |cx| tab.read_with(cx, |t, _| !t.is_running()));
}

fn replace_text(tab: &Entity<QueryTab>, sql: &str, cx: &mut VisualTestContext) {
    let sql = sql.to_string();
    tab.update_in(cx, |t, window, cx| {
        t.editor.update(cx, |e, cx| e.set_value(sql, window, cx));
        t.focus_editor(window, cx);
    });
}

const NUMBERS: &str = "from sys.all_columns a cross join sys.all_columns b cross join sys.all_columns c";

#[gpui::test]
fn results_are_read_and_shown_in_pages(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    connect(&w, cx);
    // Far too many rows to read them all.
    let tab = active(&w, cx);
    replace_text(&tab, &format!("select row_number() over (order by (select 1)) n {NUMBERS}"), cx);
    run(&w, "f5", cx);
    let (ix, loaded, more, first, last) = page(&tab, cx);
    assert_eq!((ix, more, first.as_str(), last.as_str()), (0, true, "1", "500"));
    assert!(loaded % 500 == 0 && loaded < 20_000, "{loaded}");
    tab.read_with(cx, |t, _| {
        assert_eq!(t.active_result, 0);
        assert!(t.messages.iter().all(|m| m.0 == MessageKind::Info && !m.1.contains("cancelled")), "{:?}", t.messages);
    });
    let history = store.search_history("", 10).unwrap();
    assert_eq!((history.len(), history[0].outcome.as_str()), (1, "ok"));

    turn(&tab, "alt-pagedown", cx);
    // Turning may have read more already, when the first run was stopped after a single page.
    let (ix, loaded, _, first, last) = page(&tab, cx);
    assert_eq!((ix, first.as_str(), last.as_str()), (1, "501", "1000"));
    turn(&tab, "alt-pageup", cx);
    assert_eq!(page(&tab, cx).0, 0);
    // Past what is loaded, the query runs again, which is not another entry in the history.
    tab.update(cx, |t, cx| t.show_page(loaded / 500, cx));
    assert!(tab.read_with(cx, |t, _| t.is_running()));
    wait(cx, "more rows", |cx| tab.read_with(cx, |t, _| !t.is_running()));
    let (ix, now, more, first, _) = page(&tab, cx);
    assert_eq!((ix, more, first), (loaded / 500, true, (loaded + 1).to_string()));
    assert!(now > loaded);
    assert_eq!(store.search_history("", 10).unwrap().len(), 1);

    // A result that ends is read to its end, also in an open transaction, which stopping could undo.
    replace_text(&tab, "select top 1203 row_number() over (order by (select 1)) n from sys.all_columns", cx);
    run(&w, "f5", cx);
    // One at a time: a key pressed while more rows are read does nothing.
    for _ in 0..3 {
        turn(&tab, "alt-pagedown", cx);
    }
    assert_eq!(page(&tab, cx), (2, 1203, false, "1001".into(), "1203".into()));
    // The buttons below the grid.
    let none = Modifiers::default();
    for (button, page_now) in [("first-page", 0), ("next-page", 1), ("last-page", 2), ("next-page", 2), ("previous-page", 1)] {
        click(button, MouseButton::Left, none, 1, cx);
        cx.run_until_parked();
        assert_eq!(page(&tab, cx).0, page_now, "{button}");
    }
    replace_text(&tab, "begin tran", cx);
    run(&w, "f5", cx);
    replace_text(&tab, "select top 30000 row_number() over (order by (select 1)) n from sys.all_columns a cross join sys.all_columns b", cx);
    run(&w, "f5", cx);
    let (_, loaded, more, ..) = page(&tab, cx);
    assert_eq!((loaded, more), (30_000, false));
    replace_text(&tab, "select @@trancount; rollback", cx);
    run(&w, "f5", cx);
    assert_eq!(cell(&tab, 0, cx).as_deref(), Some("1"));
}

#[gpui::test]
fn rows_on_other_pages_are_edited_and_exported(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    connect(&w, cx);
    let db = format!("sqlnook_test_pages{}", std::process::id());
    let tab = active(&w, cx);
    let script = |sql: &str, cx: &mut VisualTestContext| {
        replace_text(&tab, sql, cx);
        run(&w, "f5", cx);
    };
    script(&format!("CREATE DATABASE {db};"), cx);
    let file = std::env::temp_dir().join(format!("{db}.csv"));
    let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        script(&format!("USE {db};"), cx);
        script(
            "CREATE TABLE T (Id int PRIMARY KEY, Name varchar(20));
            INSERT T SELECT TOP 30000 ROW_NUMBER() OVER (ORDER BY (SELECT 1)), 'x' FROM sys.all_columns a CROSS JOIN sys.all_columns b;",
            cx,
        );
        script("SELECT * FROM T ORDER BY Id", cx);
        assert!(page(&tab, cx).2);
        turn(&tab, "alt-pagedown", cx);
        // The third line of the second page.
        tab.update(cx, |t, cx| t.results[0].update(cx, |g, cx| g.set_selected_cell(2, 2, cx)));
        cx.simulate_keystrokes("f2");
        wait(cx, "editor", |cx| tab.read_with(cx, |t, cx| t.results[0].read(cx).delegate().editor.is_some()));
        cx.simulate_input("changed");
        cx.simulate_keystrokes("enter");
        // Reading more would lose the change.
        tab.update(cx, |t, cx| t.show_page(1000, cx));
        assert!(tab.read_with(cx, |t, cx| !t.is_running() && t.has_edits(cx)));
        tab.update(cx, |t, cx| t.store_changes(cx));
        wait(cx, "save", |cx| tab.read_with(cx, |t, _| !t.is_running()));
        assert!(!tab.read_with(cx, |t, cx| t.has_edits(cx)));

        // An export has all rows, not only those that were read.
        tab.update_in(cx, |t, window, cx| t.export(crate::export::Format::Csv, window, cx));
        wait(cx, "all rows", |cx| cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| Some(file.clone()));
        wait(cx, "export", |cx| tab.read_with(cx, |t, _| t.exporting.is_none()));
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 30_001);
        assert!(text.contains("503,changed"));
        assert_eq!(page(&tab, cx).1, 30_000);
        script("SELECT Id FROM T WHERE Name = 'changed'", cx);
        assert_eq!(cell(&tab, 0, cx).as_deref(), Some("503"));
    }));
    let _ = std::fs::remove_file(&file);
    tab.update(cx, |t, cx| t.discard_edits(cx));
    script(&format!("USE master; ALTER DATABASE {db} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {db};"), cx);
    if let Err(panic) = check {
        std::panic::resume_unwind(panic);
    }
}

/// Stopping early goes through another connection in these engines. Needs the variables of the other tests.
#[gpui::test]
#[ignore]
fn other_engines_stop_after_the_first_pages(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    cx.executor().allow_parking();
    let tab = active(&w, cx);
    let series = "with recursive n (i) as (select 1 union all select i + 1 from n where i < 900)";
    for (engine, variable, user) in [(Engine::Postgres, "SQLNOOK_TEST_PG", "postgres"), (Engine::MySql, "SQLNOOK_TEST_MYSQL", "root")] {
        let password = std::env::var(format!("{variable}_PASSWORD")).unwrap_or_default();
        let options = ConnectOptions {
            engine,
            server: std::env::var(variable).expect(variable),
            database: String::new(),
            auth: Auth::Sql { user: user.into(), password },
            encrypt: false,
            trust_cert: false,
        };
        tab.update_in(cx, |t, window, cx| t.connect(options, window, cx));
        wait(cx, "connection", |cx| tab.read_with(cx, |t, _| t.link == Link::Online));
        // The common table expression has a column list, which could be a call, so this one is read to the end.
        replace_text(&tab, &format!("{series} select i from n order by i"), cx);
        run(&w, "f5", cx);
        assert_eq!(page(&tab, cx), (0, 900, false, "1".into(), "500".into()), "{engine:?}");
        let numbers = "with recursive n as (select 1 i union all select i + 1 from n where i < 900)";
        replace_text(&tab, &format!("{numbers} select a.i from n a cross join n b cross join n c"), cx);
        run(&w, "f5", cx);
        let (_, loaded, more, ..) = page(&tab, cx);
        assert!(more && loaded < 50_000, "{engine:?} {loaded}");
        tab.read_with(cx, |t, _| {
            assert!(t.link == Link::Online, "{engine:?}");
            assert!(t.messages.iter().all(|m| m.0 == MessageKind::Info), "{engine:?} {:?}", t.messages);
        });
        tab.update(cx, |t, cx| t.show_page(loaded / 500, cx));
        wait(cx, "more rows", |cx| tab.read_with(cx, |t, _| !t.is_running()));
        assert_eq!(page(&tab, cx).0, loaded / 500, "{engine:?}");
    }
}

#[gpui::test]
fn tabs_that_do_not_fit_are_in_a_menu(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    let settle = |cx: &mut VisualTestContext| {
        for _ in 0..4 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
    };
    settle(cx);
    assert!(cx.debug_bounds("all-tabs").is_none());
    for _ in 0..30 {
        cx.simulate_keystrokes("ctrl-n");
    }
    settle(cx);
    let last = w.read_with(cx, |w, _| w.active);
    assert!(last >= 30);
    // The active tab is in sight, left of the button.
    let sees = |ix: usize, cx: &mut VisualTestContext| {
        let button = cx.debug_bounds("all-tabs").expect("the button");
        let tab = cx.debug_bounds(Box::leak(format!("tab-{ix}").into_boxed_str())).unwrap();
        tab.left() >= gpui::px(0.) && tab.right() <= button.left() + gpui::px(1.) && tab.left() < button.left()
    };
    assert!(sees(last, cx) && !sees(0, cx));
    click("all-tabs", MouseButton::Left, Modifiers::default(), 1, cx);
    settle(cx);
    // The list must not move under the pointer.
    let position = cx.debug_bounds("all-tabs-3").unwrap().center();
    cx.simulate_event(MouseMoveEvent { position, pressed_button: None, modifiers: Modifiers::default() });
    settle(cx);
    assert!(cx.debug_bounds("all-tabs-3").unwrap().contains(&position));
    click("all-tabs-0", MouseButton::Left, Modifiers::default(), 1, cx);
    settle(cx);
    assert_eq!(w.read_with(cx, |w, _| w.active), 0);
    assert!(sees(0, cx) && !sees(last, cx));
    // The button goes when the tabs fit again.
    for _ in 0..30 {
        cx.simulate_keystrokes("ctrl-w");
    }
    settle(cx);
    assert!(cx.debug_bounds("all-tabs").is_none());
}

#[gpui::test]
fn two_databases_are_compared(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let names = ["l", "r"].map(|side| format!("sqlnook_test_compare_{side}{}", std::process::id()));
    let saved = |database: &str, name: &str| SavedConnection {
        engine: Engine::SqlServer,
        server: r"(localdb)\MSSQLLocalDB".into(),
        database: database.into(),
        encrypt: true,
        name: name.into(),
        ..Default::default()
    };
    let right = store.save_connection(&saved("", "Right"), 1).unwrap();
    let left = store.save_connection(&saved(&names[0], "Left"), 2).unwrap();
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    connect(&w, cx);
    let mut script = names.iter().map(|db| format!("create database {db};\ngo\n")).collect::<String>();
    script += &format!(
        "use {};\ngo\ncreate table pet (id int primary key, name varchar(20)); create table same (id int); create table gone (id int);\ngo
         create view v as select 1 as a;\ngo\nuse {};\ngo
         create table pet (id int primary key, name varchar(30), age int); create table same (id int);\ngo\ncreate view v as select 2 as a;",
        names[0], names[1]
    );
    replace_text(&active(&w, cx), &script, cx);
    let tab = run(&w, "f5", cx);
    let made = tab.read_with(cx, |t, _| t.messages.iter().all(|m| m.0 != MessageKind::Error));

    let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert!(made);
        tab.update(cx, |t, _| (t.connection_id, t.database) = (Some(left), names[0].clone()));
        cx.simulate_keystrokes("ctrl-alt-d");
        let view = w.read_with(cx, |w, _| w.compare.clone().unwrap());
        view.update_in(cx, |v, window, cx| v.pick_connection(1, right, Some(names[1].clone()), window, cx));
        wait(cx, "names", |cx| view.read_with(cx, |v, _| v.is_idle_and_ready()));
        // F5 compares instead of running the query behind it.
        cx.simulate_keystrokes("f5");
        wait(cx, "comparison", |cx| view.read_with(cx, |v, _| v.is_idle_and_ready()));
        assert_eq!(view.read_with(cx, |v, _| v.problem()), None);
        use crate::db::compare::Status::*;
        let listed = |cx: &mut VisualTestContext| view.read_with(cx, |v, _| v.listed());
        let named = |all: &[(&str, crate::db::compare::Status)]| all.iter().map(|(n, s)| (n.to_string(), *s)).collect::<Vec<_>>();
        assert_eq!(listed(cx), named(&[("gone", OnlyLeft), ("pet", Different), ("v", Different)]));
        // The mouse and the keyboard select what is shown below.
        click("compared-0", MouseButton::Left, Modifiers::default(), 1, cx);
        assert_eq!(view.read_with(cx, |v, _| v.changed_lines()), 1);
        cx.simulate_keystrokes("down");
        assert_eq!(view.read_with(cx, |v, _| v.changed_lines()), 2, "a changed column and a new one");
        // Both scripts, and the one for the right side in a query on that database.
        click("show-scripts", MouseButton::Left, Modifiers::default(), 1, cx);
        let [to_left, to_right] = view.read_with(cx, |v, cx| v.shown_scripts(cx));
        assert!(to_left.contains("ALTER TABLE dbo.pet ADD age int NULL;"), "{to_left}");
        assert!(to_right.contains("ALTER TABLE dbo.pet DROP COLUMN age;"), "{to_right}");
        click("open-script-1", MouseButton::Left, Modifiers::default(), 1, cx);
        let script = active(&w, cx);
        wait(cx, "connection", |cx| script.read_with(cx, |t, _| t.link == Link::Online));
        assert!(!w.read_with(cx, |w, _| w.show_compare));
        assert_eq!(script.read_with(cx, |t, cx| (t.database.clone(), t.text(cx))), (names[1].clone(), to_right));
        run(&w, "f5", cx);
        w.update_in(cx, |w, window, cx| w.activate(0, window, cx));
        // The tab of the comparison is behind the queries.
        click("compare-tab", MouseButton::Left, Modifiers::default(), 1, cx);
        cx.simulate_keystrokes("f5");
        wait(cx, "comparison", |cx| view.read_with(cx, |v, _| v.is_idle_and_ready()));
        assert_eq!(listed(cx), named(&[("gone", OnlyLeft), ("v", Different)]));
        view.update(cx, |v, cx| v.swap(cx));
        assert_eq!(listed(cx)[0], ("gone".to_string(), OnlyRight));
        view.update(cx, |v, cx| v.set_view(super::compare_view::View::Only(Same), cx));
        assert_eq!(listed(cx), named(&[("pet", Same), ("same", Same)]));

        // It stays when a query is shown, and is gone once closed.
        cx.simulate_keystrokes("escape");
        assert!(w.read_with(cx, |w, _| !w.show_compare && w.compare.is_some()));
        cx.simulate_keystrokes("ctrl-alt-d");
        assert_eq!(listed(cx).len(), 2);
        let close = cx.debug_bounds("close-compare").unwrap().center();
        cx.simulate_click(close, Modifiers::default());
        assert!(w.read_with(cx, |w, _| !w.show_compare && w.compare.is_none()));
    }));
    let drop = names.iter().map(|db| format!("alter database {db} set single_user with rollback immediate; drop database {db};\n"));
    replace_text(&tab, &format!("use master;\ngo\n{}", drop.collect::<String>()), cx);
    w.update_in(cx, |w, window, cx| w.activate(0, window, cx));
    run(&w, "f5", cx);
    let left = tab.read_with(cx, |t, _| t.messages.iter().filter(|m| m.0 == MessageKind::Error).map(|m| m.1.to_string()).collect::<Vec<_>>());
    if let Err(panic) = check {
        eprintln!("cleanup: {left:?}");
        std::panic::resume_unwind(panic);
    }
    assert_eq!(left, Vec::<String>::new());
}

#[gpui::test]
fn two_queries_are_side_by_side(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    connect(&w, cx);
    let left = active(&w, cx);
    replace_text(&left, "select 'left'", cx);
    cx.simulate_keystrokes("ctrl-alt-n");
    let right = active(&w, cx);
    assert!(left != right);
    // The new one has a session of its own on the same server.
    wait(cx, "connection", |cx| right.read_with(cx, |t, _| t.link == Link::Online));
    replace_text(&right, "select 'right'", cx);
    let center = |pane: &'static str, cx: &mut VisualTestContext| cx.debug_bounds(pane).expect("a pane").center();
    assert!(center("other-pane", cx).x < center("active-pane", cx).x);
    run(&w, "f5", cx);
    assert_eq!(cell(&right, 0, cx).as_deref(), Some("right"));
    assert!(left.read_with(cx, |t, _| t.results.is_empty()));

    // A click makes the pane the active one, and nothing moves.
    let there = center("other-pane", cx);
    cx.simulate_click(there, Modifiers::default());
    assert!(active(&w, cx) == left);
    assert_eq!(center("active-pane", cx).x, there.x);
    run(&w, "f5", cx);
    assert_eq!(cell(&left, 0, cx).as_deref(), Some("left"));
    // So does the keyboard, however it gets there.
    cx.simulate_keystrokes("f6");
    assert!(active(&w, cx) == right);
    left.update_in(cx, |t, window, cx| t.focus_editor(window, cx));
    cx.run_until_parked();
    assert!(active(&w, cx) == left);

    // A third tab takes the place of the active one; it comes back with the split.
    cx.simulate_keystrokes("ctrl-n");
    let third = active(&w, cx);
    assert!(w.read_with(cx, |w, _| w.other == Some(right.clone())));
    assert!(center("active-pane", cx).x < center("other-pane", cx).x);
    w.update(cx, |w, cx| w.save_now(cx)).unwrap();
    let (again, mut second) = open(&store, &mut cx.cx.clone());
    assert_eq!(again.read_with(&mut second, |w, _| w.tabs.iter().position(|t| Some(t) == w.other.as_ref())), Some(1));

    // Closing either one leaves the other.
    cx.simulate_keystrokes("ctrl-w");
    assert!(active(&w, cx) == right && w.read_with(cx, |w, _| w.other.is_none() && !w.tabs.contains(&third)));
    // An existing tab goes beside from its menu.
    click("tab-0", MouseButton::Right, Modifiers::default(), 1, cx);
    cx.simulate_keystrokes("down enter");
    assert!(active(&w, cx) == left && w.read_with(cx, |w, _| w.other == Some(right.clone())));
    cx.simulate_keystrokes("ctrl-alt-n");
    assert!(active(&w, cx) == left && w.read_with(cx, |w, _| w.other.is_none() && w.tabs.len() == 2));
}

#[gpui::test]
fn a_tab_shows_that_it_is_running_behind_another(cx: &mut TestAppContext) {
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    cx.simulate_keystrokes("ctrl-n ctrl-shift-tab");
    connect(&w, cx);
    let tab = active(&w, cx);
    replace_text(&tab, "waitfor delay '00:00:02'", cx);
    assert!(cx.debug_bounds("tab-busy").is_none());
    cx.simulate_keystrokes("f5 ctrl-tab");
    cx.run_until_parked();
    assert!(active(&w, cx) != tab && tab.read_with(cx, |t, _| t.is_running()));
    let busy = cx.debug_bounds("tab-busy").expect("a spinner").center();
    assert!(cx.debug_bounds("tab-0").unwrap().contains(&busy));
    wait(cx, "the end", |cx| tab.read_with(cx, |t, _| !t.is_running()));
    assert!(cx.debug_bounds("tab-busy").is_none());
}

#[gpui::test]
fn the_bar_changes_the_isolation_level(cx: &mut TestAppContext) {
    use crate::db::isolation::Isolation::{self, *};
    let store = Arc::new(Store::in_memory().unwrap());
    let (w, mut cx) = open(&store, cx);
    let cx = &mut cx;
    cx.executor().allow_parking();
    let tab = active(&w, cx);
    let saved = SavedConnection { server: r"(localdb)\MSSQLLocalDB".into(), encrypt: true, ..Default::default() };
    let options = super::saved_options(&saved).unwrap();
    tab.update_in(cx, |t, window, cx| t.connect(options.clone(), window, cx));
    let shows = |cx: &mut VisualTestContext, level: Isolation| {
        wait(cx, level.label(), |cx| tab.read_with(cx, |t, _| t.knows_isolation() && t.isolation() == level));
        cx.run_until_parked();
        assert_eq!(w.read_with(cx, |w, cx| w.target.isolation.read(cx).selected_value().copied()), Some(level));
    };
    let check = "select transaction_isolation_level from sys.dm_exec_sessions where session_id = @@spid";
    let on_server = |cx: &mut VisualTestContext| {
        replace_text(&tab, check, cx);
        cell(&run(&w, "f5", cx), 0, cx)
    };
    shows(cx, ReadCommitted);

    // Chosen in the list with the mouse and the keyboard. Neither the messages nor the history show it.
    click("target-isolation", MouseButton::Left, Modifiers::default(), 1, cx);
    cx.run_until_parked();
    cx.simulate_keystrokes("down enter");
    shows(cx, RepeatableRead);
    assert!(tab.read_with(cx, |t, _| t.messages.is_empty() && !t.show_results));
    assert_eq!(on_server(cx).as_deref(), Some("3"));
    assert_eq!(store.search_history("", 10).unwrap().len(), 1);

    // A script changes it too, and the bar follows.
    replace_text(&tab, "set transaction isolation level serializable", cx);
    run(&w, "f5", cx);
    shows(cx, Serializable);

    // A choice is kept for a new session on the same server, and a script starts only after it is in force.
    tab.update(cx, |t, cx| t.set_isolation(ReadUncommitted, cx));
    shows(cx, ReadUncommitted);
    tab.update(cx, |t, cx| t.disconnect(cx));
    assert_eq!(on_server(cx).as_deref(), Some("1"));
}
