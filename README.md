# SqlNook

<img src="assets/app/icon.png" width="96" align="right" alt="">

A small, fast SQL client in Rust for SQL Server, PostgreSQL, MySQL/MariaDB and Oracle, with the shortcuts of SSMS: a
lightweight alternative to SSMS and Azure Data Studio.
One file, no installation. Windows only for now.

SqlNook was called GSql before version 0.2. Connections, history, tabs and passwords of GSql move over at the first
start.

For those who miss Azure Data Studio, which Microsoft retired in February 2026, and find SSMS too heavy for writing a
query: SqlNook reads a million rows with less than 200 MB, edits results in place, and compares schemas even between
different engines.

**[Download sqlnook.exe](https://github.com/gokhangencer/sqlnook/releases/latest/download/sqlnook.exe)** (64-bit Windows 10 version 1903 or later) · [All releases](https://github.com/gokhangencer/sqlnook/releases)

Or with [Scoop](https://scoop.sh), which also keeps it up to date:

    scoop bucket add sqlnook https://github.com/gokhangencer/sqlnook
    scoop install sqlnook

The program is not signed yet, so Windows may warn at the first start: choose "More info" and "Run anyway".

![A million rows read from SQL Server in 18 seconds, with the memory that SqlNook uses](assets/screenshots/million-rows.gif)

*1,000,000 rows of eight columns from SQL Server 2019 on the same computer, in real time. The first rows show at once, and
the pages can be turned while the rest arrive; SqlNook used 198 MB at most. [Video](assets/screenshots/million-rows.mp4)*

![SqlNook with a query, its result and connections in different colors](assets/screenshots/sqlnook.png)

## Features

**Connections**
- SQL Server (Windows or SQL login, named instances, LocalDB, shared memory), PostgreSQL, MySQL, MariaDB and Oracle
- A color of its own for each connection, shown on its tabs, in the bar above the editor and in the explorer, so that production
  does not look like test
- Tabs with the logo of their engine, or a spinner while a query runs in them; pointing at one shows the server, database and user
- Named connections that can be edited, "Test connection", and download links when a client or server is missing
- Passwords only in Windows Credential Manager; encrypted connections by default
- A bar above the editor that switches the connection, the database or schema and the isolation level of the tab

**Editor**
- Highlighting, and completion of tables, columns, aliases, schemas and keywords from the connected database
- Runs the selection or the whole script, with `GO`, `DELIMITER` and PL/SQL blocks
- Bookmarks that are kept with the file, commenting, upper and lower case
- Shortcuts that can be changed in `keymap.json`; dark and light theme

**Results**
- Rows appear while the query runs; millions of rows with little memory; cancel at any time
- Two queries side by side, each with its own connection and results
- Tabs that do not fit are in a menu at the end of the tab bar, with their connections
- 500 rows per page: a plain `SELECT *` stops after the first pages, and more rows are read when you turn to them
- Several results and messages per run, open transactions shown in the status bar
- Cells can be edited and rows added or deleted; the statements are shown first and run in one transaction
- Select cells, rows and columns with the mouse or the keyboard and copy them, with or without headers; the status bar
  shows their number and sum
- Export to Excel and CSV

![Two queries side by side on a live and a test database, each with its result](assets/screenshots/side-by-side.png)

**Nothing gets lost**
- Tabs come back after a restart or crash, saved or not
- A searchable history of every query, which can be paused and cleared
- A closed tab can be reopened, and unsaved text goes to the history

**Side panel**
- Explorer with databases, schemas, tables, columns, views, procedures, functions, sequences and types, and their source
- Right-click an object for "Script as" CREATE, DROP, SELECT, INSERT, UPDATE or DELETE, and "Execute…" for routines
- "Design…" and "New Table…" edit the columns of a table and write the `ALTER TABLE` or `CREATE TABLE` script
- "Compare Schema…" shows what differs between two databases, also of different engines; see below
- "Generate Scripts…" writes one script for all or some objects of a database, in an order in which it runs
- A tree of the folders and SQL files, the files opened and saved last, and Git with changed files, differences and commits,
  also for UTF-16 files saved by SSMS
- The explorer, the files and Git can be used with the keyboard alone

Not included: execution plans, SQL Server Agent, backup and other administration, and Git push and pull.

Oracle support is in beta: its automated tests have not been run yet.

## Build and test

    cargo run --release
    cargo test                                # needs (localdb)\MSSQLLocalDB, creates and drops databases named sqlnook_*
    cargo test --test mssql -- --ignored      # shared memory test, needs localhost\SQLEXPRESS

The PostgreSQL and MySQL tests need a server and create databases named `sqlnook_test_*`, which they drop again:

    SQLNOOK_TEST_PG=127.0.0.1:5432 SQLNOOK_TEST_PG_PASSWORD=... cargo test --test postgres -- --ignored
    SQLNOOK_TEST_MYSQL=127.0.0.1:3306 SQLNOOK_TEST_MYSQL_PASSWORD=... cargo test --test mysql -- --ignored
    cargo test --test compare -- --ignored    # needs all of these variables

The Oracle tests create objects named `SQLNOOK_TEST_*` in the user's own schema and drop them again:

    SQLNOOK_TEST_ORACLE=host:1521/service SQLNOOK_TEST_ORACLE_USER=... SQLNOOK_TEST_ORACLE_PASSWORD=... cargo test --test oracle -- --ignored

`scripts\release.ps1` builds the program without paths of this computer in it, and with `-Publish` puts it on the
releases page under the version in `Cargo.toml`.

`sqlnook.exe` is all that another computer needs (64-bit Windows 10 version 1903 or later). Connections,
history and passwords are not part of it.

## Engines

| | Server | Script separator | After an error |
|---|---|---|---|
| SQL Server | `server`, `server\instance`, `server,port`, `(localdb)\name` | `GO` | goes on with the next batch, like SSMS |
| PostgreSQL | `server`, `server:port` | `;` | stops |
| MySQL | `server`, `server:port` | `;` or `DELIMITER` | stops |
| Oracle | `server:port/service`, `server:port:sid`, `tcps://...`, a name from `tnsnames.ora` | `;`, and `/` after PL/SQL | stops |

Oracle needs the 64-bit Oracle Instant Client, which is looked for on PATH, in `ORACLE_HOME` and in folders named
`instantclient*` below `C:\`, `C:\oracle` and `Program Files`. The other engines need no client software. The connect
dialog says when the client, LocalDB or a local server is missing and links to the official download page. "Test
connection" tries the settings without saving them.

A connection can have a name, and "Edit Connection…" in its context menu changes it. The bar above the editor shows the
connection and the database (MySQL and Oracle: schema) of the current tab and switches either; F5 in a tab without a
connection opens that list. SQL Server, MySQL and Oracle keep the session when only the database changes; PostgreSQL
needs a new one, so temp tables are lost there.

As in Oracle's own tools, changes are not committed until `COMMIT` runs; closing the tab rolls them back.
`DBMS_OUTPUT` appears in the messages, `EXEC` works, and `sys as sysdba` is accepted as a user name.

"Encrypt connection" is strict for other computers; a server on this computer may have no
certificate or a self-signed one. Windows Authentication works for SQL Server only.

## Scripts and table design

Scripts and designs open in a new tab and change nothing until they run. The script of a table has its columns, defaults,
keys, checks, indexes, triggers, foreign keys and descriptions, but no rows. Not included are permissions, partition
schemes, compression, temporal settings, and XML and spatial indexes of SQL Server, and foreign tables, policies and rules
of PostgreSQL.

The designer adds, removes, renames and changes columns, the primary key, defaults and descriptions. SQL Server applies a
change as a whole or not at all. The identity property of an existing column cannot be changed on SQL Server and Oracle.
"DROP and CREATE" of a table loses its rows. Scripting and designing on Oracle is untested.

## Editing results

The result of a single `SELECT` from one table can be edited when it contains the whole primary key, or without one the
identity column. Joins, grouping,
`DISTINCT`, views and temporary tables are refused with the reason, and calculated columns stay read-only. Changed cells
are highlighted; "Save…" shows the `UPDATE` statements first. They run in one transaction, and unless each of them changes
exactly one row, all are undone. Afterwards the rows are read again, so the grid shows what the server stored. Saving is
refused while a transaction is open. Rows are found by their key only, so a change that somebody else made to the same
cell in the meantime is overwritten.

"+ Row" or Insert adds a row, for which the table needs no key; cells left at *default* are filled in by the server. Delete
marks a row, and pressing it again takes the mark back. Both are stored together with the changed cells. A new row whose
key only the server knows, such as a default `NEWID()` or anything on Oracle, shows `?` until the query runs again.

Results are shown in pages of 500 rows (Alt+PageDown and Alt+PageUp, or the buttons below the grid). When the script is a
single query, it is stopped on the server after the first pages, so it holds no locks while you read. Turning to a page
that was not read runs the query again for more rows; without an ORDER BY the server may return them in another order. All
rows are read at once in an open transaction, in scripts with several statements, and, except on SQL Server, when the query
calls a function that SqlNook does not know, because stopping could undo changes. An export always has all rows.

"Export" writes the shown result to CSV (UTF-8, commas) or Excel, including changes that are not saved yet. Numbers of
more than 15 digits become text in Excel, which would otherwise round them.

## Comparing schemas

![Two databases compared, with the scripts that make either side match the other](assets/screenshots/compare.png)

**Compare Schemas** (Ctrl+Alt+D, the button in the title bar, or the menu of a database in the explorer) puts two databases
or schemas side by side and lists what is only on one side or differs: tables with their columns, keys, indexes, foreign
keys, checks and triggers, and the sources of views, routines and other objects. It only reads. Names that the server gives
to constraints and the order of columns do not count. Between different engines, types and defaults are compared by what
they mean, so `NUMBER(10)` in Oracle is the same as `int` in SQL Server; what has no exact counterpart is marked with ≈ and
is not a difference. Checks are shown but not compared then, and views, routines and triggers only have to exist on both
sides. Comparing Oracle has not been tested yet.

"Change Script" below the list shows two scripts for the selected object, side by side: one changes the left database to
match the right one, the other the right to match the left, each in the language of its own database. Nothing runs by
itself. "Open in Tab" puts a script into a new query on the database that it changes. What cannot be translated between
engines, and what deletes data, is marked with a comment, so read a script before you run it.

## Git

The Git panel lists the changes of the repository that contains the folder opened under Files. A click shows the
difference to the last commit in place of the query, and the check box puts a file into the next commit (`git add`). A dash
in the box means that the file changed again after that; click it to include the present version. Files that SSMS saved
as UTF-16, which Git treats as binary, are compared too.

SqlNook runs the installed `git`, so its settings, identity and hooks apply, and only while the panel is in use. Push, pull,
branches, discarding changes and resolving conflicts are left to other tools.

## Shortcuts

| Keys | Action |
|---|---|
| F5, Ctrl+E, Ctrl+Enter | Run the selection or the whole script |
| Shift+F5 | Cancel |
| Ctrl+N / Ctrl+F4 / Ctrl+Shift+T | New / close / reopen tab |
| Ctrl+Tab, Ctrl+Shift+Tab | Next / previous tab |
| Ctrl+O, Ctrl+S, Ctrl+Shift+S | Open, save, save as |
| Ctrl+R | Show or hide results |
| F2, Enter or double-click on a cell | Edit it; Enter keeps the change, Escape drops it |
| Drag, Shift or Ctrl with the mouse, Shift+arrows, Ctrl+A | Select cells; a row number or a column header selects all of it |
| Ctrl+C / Ctrl+Shift+C in the results | Copy the selected cells / with headers |
| Insert / Delete in the results | Add a row / mark the selected rows for deletion |
| Tab, Shift+Tab in a cell | Next / previous cell |
| Ctrl+S in the results | Save the changes |
| Ctrl+K Ctrl+C / Ctrl+K Ctrl+U | Comment / uncomment lines |
| Ctrl+Shift+U / Ctrl+Shift+L | Upper / lower case |
| Ctrl+Space / Ctrl+Shift+R | Show suggestions / reload metadata |
| Ctrl+F2 / F2 / Shift+F2 | Toggle / next / previous bookmark |
| Ctrl+Alt+N | Split: a new query next to this one; again: back to one. Right-click a tab to show that one beside |
| F6 | To the other side of the split |
| Middle click on a tab | Close it; asks first when it has unsaved changes |
| F8 / Ctrl+Alt+F / Ctrl+Alt+G / Ctrl+Alt+H | Explorer / files / Git / history |
| Ctrl+Alt+D, then F5 | Show or hide the schema comparison, compare |
| Space / Enter / Ctrl+Enter in the Git panel | Include the file / show its changes / commit |
| Ctrl+Alt+C / Ctrl+Alt+L | Connect / sidebar |

In the explorer and the file tree, Up, Down, Page Up, Page Down, Home and End move, Right and Left open and close, Enter
inserts the name or opens the file, and Escape returns to the editor. Ctrl+Alt+F
again switches between the folder and the recent files.

A click in the history shows the query in one shared tab; a double-click opens it in a tab of its own.

The keyboard button in the title bar opens `keymap.json`; saving it applies the changes at once.

## Data

`%LOCALAPPDATA%\SqlNook` (override with `SQLNOOK_DATA_DIR`) holds `sqlnook.db` with history, open tabs,
bookmarks and connections. Query text is stored as typed, including any literals in it. Results are never stored, and
passwords go to Windows Credential Manager.

## Layout

- `src/db`: engine-neutral session protocol, one session and one set of metadata queries per engine, compact result storage
- `src/complete.rs`: what to suggest at the cursor, without UI
- `src/edit.rs`: which table a result comes from, and the statements that store a change, without UI
- `src/db/structure.rs`, `src/db/compare.rs`, `src/db/sync.rs`: reading and comparing the structure of databases, and the
  scripts that make them the same
- `src/export.rs`: CSV and Excel files
- `src/git.rs`: status, diff and commit through the `git` program
- `src/store.rs`: SQLite file with history, tabs, bookmarks and connections
- `src/ui`: window, query tab, result grid, shortcuts
- `vendor`: patched dependencies, see `vendor/README.md`
- `bucket`: the Scoop manifest

## License

MIT, see `LICENSE`. `THIRD_PARTY_LICENSES.txt` has the licenses of the libraries in the program. The code in `vendor` and the logos in `assets/engines` have their own terms, described there.
