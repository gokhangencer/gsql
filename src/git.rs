//! Git through its command line program, so that the user's settings, identity and hooks apply.

use std::{
    io::{self, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use similar::{ChangeTag, TextDiff};

use crate::files;

pub const DOWNLOAD: &str = "https://git-scm.com/downloads/win";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Larger files are not compared.
const DIFF_LIMIT: usize = 10 << 20;
const DIFF_TIME: Duration = Duration::from_secs(2);
/// Unchanged lines around a change.
const CONTEXT: usize = 3;

#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    NotInstalled,
    NoRepository,
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::NotInstalled => f.write_str("Git is not installed."),
            Error::NoRepository => f.write_str("This folder is not in a Git repository."),
            Error::Failed(message) => f.write_str(message),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Conflict,
}

/// How much of a change is in the index, that is, in the next commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Staged {
    No,
    Partly,
    Yes,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    /// From the top of the repository, with forward slashes.
    pub path: String,
    /// The name in the last commit, when it was another one.
    pub old_path: Option<String>,
    pub kind: Kind,
    pub staged: Staged,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub root: PathBuf,
    /// Empty when no branch is checked out.
    pub branch: String,
    pub ahead: usize,
    pub behind: usize,
    pub changes: Vec<Change>,
}

fn run(folder: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>, Error> {
    let mut command = Command::new("git");
    command
        // A repository may come from anywhere; looking at it must not start programs it names.
        .args(["-c", "core.fsmonitor=false", "--literal-pathspecs"])
        .args(args)
        .current_dir(folder)
        // Messages are compared below.
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        // There is no console to ask on, and no reason to lock out other programs just to look.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    for inherited in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        command.env_remove(inherited);
    }
    let failed = |e: io::Error| Error::Failed(e.to_string());
    let mut child = command.spawn().map_err(|e| match e.kind() {
        // A missing folder gives another error on Windows.
        io::ErrorKind::NotFound => Error::NotInstalled,
        _ => failed(e),
    })?;
    // Git may stop reading early; its own message says why.
    let _ = child.stdin.take().expect("piped").write_all(input);
    let output = child.wait_with_output().map_err(failed)?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    let message = text(&output.stderr);
    if message.contains("not a git repository") {
        return Err(Error::NoRepository);
    }
    // Hooks often write to the other stream.
    let message = if message.is_empty() { text(&output.stdout) } else { message };
    Err(Error::Failed(if message.is_empty() { format!("git {} failed.", args[0]) } else { message }))
}

/// The changes in the repository that contains `folder`.
pub fn status(folder: &Path) -> Result<Status, Error> {
    let top = run(folder, &["rev-parse", "--show-toplevel", "--show-cdup"], b"")?;
    let root = root(folder, &String::from_utf8_lossy(&top));
    let out = run(&root, &["status", "--porcelain=v2", "--branch", "--untracked-files=all", "-z"], b"")?;
    Ok(Status { root, ..parse(&String::from_utf8_lossy(&out)) })
}

/// The top folder, written the way `folder` is. Git spells it in its own way, for example without short
/// names, and then its files would not be recognized as those that are open.
fn root(folder: &Path, output: &str) -> PathBuf {
    let mut lines = output.lines();
    let top = Path::new(lines.next().unwrap_or_default());
    let ups = lines.next().unwrap_or_default().matches("../").count();
    let same = |path: &Path| Some(path.canonicalize().ok()? == top.canonicalize().ok()?);
    match folder.ancestors().nth(ups).filter(|path| same(path) == Some(true)) {
        Some(path) => path.to_path_buf(),
        // Collected again for the separators of Windows.
        None => top.components().collect(),
    }
}

fn parse(text: &str) -> Status {
    let mut status = Status::default();
    let mut entries = text.split('\0');
    while let Some(entry) = entries.next() {
        let Some((tag, rest)) = entry.split_once(' ') else { continue };
        // The path comes last and may contain spaces.
        let fields = match tag {
            "1" => 8,
            "2" => 9,
            "u" => 10,
            "?" => 1,
            "#" => {
                if let Some(name) = rest.strip_prefix("branch.head ") {
                    status.branch = if name == "(detached)" { String::new() } else { name.to_string() };
                } else if let Some((ahead, behind)) =
                    rest.strip_prefix("branch.ab ").and_then(|counts| counts.split_once(' '))
                {
                    status.ahead = ahead.trim_start_matches('+').parse().unwrap_or(0);
                    status.behind = behind.trim_start_matches('-').parse().unwrap_or(0);
                }
                continue;
            }
            _ => continue,
        };
        let Some(path) = rest.splitn(fields, ' ').nth(fields - 1) else { continue };
        let old_path = if tag == "2" { entries.next().map(str::to_string) } else { None };
        // The state in the index and then the one in the folder.
        let (index, folder) = match (tag, rest.as_bytes()) {
            ("?", _) => (b'.', b'A'),
            (_, [index, folder, ..]) => (*index, *folder),
            _ => continue,
        };
        let kind = match (index, folder) {
            _ if tag == "u" => Kind::Conflict,
            (_, b'D') | (b'D', _) => Kind::Deleted,
            (b'A', _) | (_, b'A') => Kind::Added,
            // A copy leaves the other file alone.
            (b'C', _) | (_, b'C') => Kind::Added,
            _ if tag == "2" => Kind::Renamed,
            _ => Kind::Modified,
        };
        let staged = match (index, folder) {
            _ if tag == "u" => Staged::No,
            (b'.', _) => Staged::No,
            (_, b'.') => Staged::Yes,
            _ => Staged::Partly,
        };
        let old_path = old_path.filter(|_| kind != Kind::Added);
        status.changes.push(Change { path: path.to_string(), old_path, kind, staged });
    }
    status.changes.sort_by_cached_key(|c| c.path.to_lowercase());
    status
}

/// Puts changes into the next commit or takes them out. The files themselves stay as they are.
pub fn stage(root: &Path, changes: &[Change], staged: bool) -> Result<(), Error> {
    let mut paths = Vec::new();
    for change in changes.iter().filter(|c| c.kind != Kind::Conflict) {
        for path in std::iter::once(&change.path).chain(&change.old_path) {
            // The old name of a staged rename is known to neither the index nor the folder.
            if !staged || path == &change.path {
                paths.extend_from_slice(path.as_bytes());
                paths.push(0);
            }
        }
    }
    if paths.is_empty() {
        return Ok(());
    }
    // Through the input, because a command line has a limited length.
    let command: &[&str] = if staged { &["add", "-A"] } else { &["reset", "-q"] };
    run(root, &[command, &["--pathspec-from-file=-", "--pathspec-file-nul"]].concat(), &paths).map(|_| ())
}

/// Commits what is staged and returns the short id.
pub fn commit(root: &Path, message: &str) -> Result<String, Error> {
    run(root, &["commit", "-q", "-F", "-"], message.as_bytes())?;
    let id = run(root, &["rev-parse", "--short", "HEAD"], b"")?;
    Ok(String::from_utf8_lossy(&id).trim().to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Same,
    Added,
    Removed,
    /// Unchanged lines are left out here.
    Gap,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub kind: LineKind,
    /// Line numbers in the last commit and in the file, from 1.
    pub old: Option<usize>,
    pub new: Option<usize>,
    pub text: String,
}

/// Compares a file with the last commit. An error says why there is nothing to show.
///
/// Git itself takes the UTF-16 files that SSMS likes to write for binary ones, so this is done here.
pub fn diff(root: &Path, change: &Change) -> Result<Vec<Line>, String> {
    let old = match change.kind {
        Kind::Added => Vec::new(),
        _ => {
            let name = format!("HEAD:{}", change.old_path.as_ref().unwrap_or(&change.path));
            run(root, &["cat-file", "blob", &name], b"").map_err(|e| e.to_string())?
        }
    };
    let new = match std::fs::read(root.join(&change.path)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.to_string()),
    };
    if old.len().max(new.len()) > DIFF_LIMIT {
        return Err("The file is too large to compare.".into());
    }
    let (old, new) = (files::decode(&old), files::decode(&new));
    if old.contains('\0') || new.contains('\0') {
        return Err("This is not a text file.".into());
    }
    let lines = compare(&old, &new);
    match (lines.is_empty(), old.is_empty() && new.is_empty()) {
        (true, true) => Err("The file is empty.".into()),
        (true, false) => Err("The text is the same. Only line endings, the encoding, the name or the mode differ.".into()),
        _ => Ok(lines),
    }
}

fn compare(old: &str, new: &str) -> Vec<Line> {
    // Git usually stores other line endings than the file has.
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let diff = TextDiff::configure().timeout(DIFF_TIME).diff_slices(&old, &new);
    let mut lines = Vec::new();
    let mut shown_until = 0;
    for group in diff.grouped_ops(CONTEXT) {
        if group.first().is_some_and(|op| op.old_range().start > shown_until) {
            lines.push(Line { kind: LineKind::Gap, old: None, new: None, text: String::new() });
        }
        for op in &group {
            for change in diff.iter_changes(op) {
                lines.push(Line {
                    kind: match change.tag() {
                        ChangeTag::Equal => LineKind::Same,
                        ChangeTag::Insert => LineKind::Added,
                        ChangeTag::Delete => LineKind::Removed,
                    },
                    old: change.old_index().map(|ix| ix + 1),
                    new: change.new_index().map(|ix| ix + 1),
                    text: change.value().to_string(),
                });
            }
            shown_until = op.old_range().end;
        }
    }
    if !lines.is_empty() && shown_until < old.len() {
        lines.push(Line { kind: LineKind::Gap, old: None, new: None, text: String::new() });
    }
    lines
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    /// A new repository that is deleted at the end of the test.
    pub struct Repository(pub PathBuf);

    impl Repository {
        pub fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("sqlnook-git-{name}-{}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            let this = Self(path);
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["config", "user.name", "Test"],
                &["config", "user.email", "test@example.com"],
                &["config", "commit.gpgsign", "false"],
                &["config", "core.autocrlf", "true"],
                &["config", "core.hooksPath", ".git/hooks"],
            ] {
                run(&this.0, args, b"").unwrap();
            }
            this
        }

        pub fn write(&self, name: &str, bytes: impl AsRef<[u8]>) {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        pub fn states(&self) -> Vec<(String, Kind, Staged)> {
            status(&self.0).unwrap().changes.into_iter().map(|c| (c.path, c.kind, c.staged)).collect()
        }

        fn change(&self, path: &str) -> Change {
            status(&self.0).unwrap().changes.into_iter().find(|c| c.path == path).unwrap()
        }

        fn stage(&self, path: &str, staged: bool) {
            stage(&self.0, &[self.change(path)], staged).unwrap();
        }
    }

    impl Drop for Repository {
        fn drop(&mut self) {
            // Git makes its objects read-only, which Rust overrides when deleting a whole folder.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn changes_go_through_index_and_commit() {
        let repo = Repository::new("index");
        repo.write("a b.sql", "1\r\n2\r\n");
        repo.write("sub/ş[1].sql", "1");
        repo.write("sub/ş1.sql", "1");
        repo.stage("sub/ş[1].sql", true);
        let state = |path: &str, kind, staged| (path.to_string(), kind, staged);
        assert_eq!(
            repo.states(),
            [
                state("a b.sql", Kind::Added, Staged::No),
                state("sub/ş1.sql", Kind::Added, Staged::No),
                state("sub/ş[1].sql", Kind::Added, Staged::Yes)
            ]
        );
        // Before the first commit too.
        repo.stage("sub/ş[1].sql", false);
        assert!(repo.states().iter().all(|s| s.2 == Staged::No));
        assert!(commit(&repo.0, "nothing").is_err());
        stage(&repo.0, &status(&repo.0).unwrap().changes, true).unwrap();
        assert!(!commit(&repo.0, "first\n\nş #1").unwrap().is_empty());
        let shown = status(&repo.0.join("sub")).unwrap();
        assert_eq!((shown.branch.as_str(), shown.changes.len()), ("main", 0));
        assert_eq!(shown.root, repo.0, "written like the folder that was asked for");
        assert_eq!(run(&repo.0, &["log", "-1", "--format=%B"], b"").unwrap(), "first\n\nş #1\n\n".as_bytes());

        repo.write("a b.sql", "1\r\n3\r\n");
        repo.stage("a b.sql", true);
        repo.write("a b.sql", "1\r\n4\r\n");
        fs::rename(repo.0.join("sub/ş1.sql"), repo.0.join("new.sql")).unwrap();
        assert_eq!(
            repo.states(),
            [
                state("a b.sql", Kind::Modified, Staged::Partly),
                state("new.sql", Kind::Added, Staged::No),
                state("sub/ş1.sql", Kind::Deleted, Staged::No)
            ]
        );
        repo.stage("new.sql", true);
        repo.stage("sub/ş1.sql", true);
        // With two equal files Git is free to pick either as the source.
        assert_eq!(repo.change("new.sql").kind, Kind::Renamed);
        repo.stage("new.sql", false);
        assert_eq!(repo.change("sub/ş1.sql").staged, Staged::No, "both names are taken out");
        repo.stage("a b.sql", false);
        assert_eq!(repo.change("a b.sql").staged, Staged::No);
        assert_eq!(fs::read(repo.0.join("a b.sql")).unwrap(), b"1\r\n4\r\n", "the file is not touched");

        let lines = diff(&repo.0, &repo.change("a b.sql")).unwrap();
        let lines: Vec<_> = lines.iter().map(|l| (l.kind, l.text.as_str())).collect();
        assert_eq!(lines, [(LineKind::Same, "1"), (LineKind::Removed, "2"), (LineKind::Added, "4")]);
    }

    #[test]
    fn explains_what_is_wrong() {
        let repo = Repository::new("wrong");
        repo.write(".git/hooks/pre-commit", "#!/bin/sh\necho not today\nexit 1\n");
        repo.write("a.sql", "1");
        repo.stage("a.sql", true);
        assert_eq!(commit(&repo.0, "x"), Err(Error::Failed("not today".into())));
        let plain = std::env::temp_dir().join(format!("sqlnook-git-plain-{}", std::process::id()));
        fs::create_dir_all(&plain).unwrap();
        let result = status(&plain);
        fs::remove_dir_all(&plain).unwrap();
        assert_eq!(result, Err(Error::NoRepository));
    }

    #[test]
    fn compares_files_of_ssms() {
        let repo = Repository::new("utf16");
        let utf16 = |text: &str| -> Vec<u8> {
            [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect()
        };
        repo.write("a.sql", utf16("select 'ş'\r\ngo\r\n"));
        repo.write("b.bin", [1, 0, 2]);
        stage(&repo.0, &status(&repo.0).unwrap().changes, true).unwrap();
        assert!(diff(&repo.0, &repo.change("b.bin")).unwrap_err().contains("not a text file"));
        commit(&repo.0, "x").unwrap();
        repo.write("a.sql", "select 'ş'\r\ngo\r\n");
        assert!(diff(&repo.0, &repo.change("a.sql")).unwrap_err().contains("same"));
        repo.write("a.sql", utf16("select 'ğ'\r\ngo\r\n"));
        let lines = diff(&repo.0, &repo.change("a.sql")).unwrap();
        assert_eq!((lines.len(), lines[1].text.as_str()), (3, "select 'ğ'"));
        fs::remove_file(repo.0.join("a.sql")).unwrap();
        let lines = diff(&repo.0, &repo.change("a.sql")).unwrap();
        assert!(lines.len() == 2 && lines.iter().all(|l| l.kind == LineKind::Removed));
    }

    #[test]
    fn reads_the_status_format() {
        let status = parse(
            "# branch.oid abc\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0\
             1 .M N... 100644 100644 100644 a a b c.sql\0\
             2 R. N... 100644 100644 100644 a a R100 new name.sql\0old name.sql\0\
             u UU N... 100644 100644 100644 100644 a b c d.sql\0? e f.sql\0",
        );
        assert_eq!((status.branch.as_str(), status.ahead, status.behind), ("main", 2, 1));
        let paths: Vec<_> = status.changes.iter().map(|c| (c.path.as_str(), c.old_path.as_deref(), c.kind)).collect();
        assert_eq!(
            paths,
            [
                ("b c.sql", None, Kind::Modified),
                ("d.sql", None, Kind::Conflict),
                ("e f.sql", None, Kind::Added),
                ("new name.sql", Some("old name.sql"), Kind::Renamed)
            ]
        );
    }

    #[test]
    fn leaves_out_what_did_not_change() {
        let old: String = (1..=30).map(|n| format!("{n}\n")).collect();
        let new = old.replace("\n10\n", "\nten\n").replace("\n30\n", "\n30\n31\n");
        let kinds: Vec<_> = compare(&old, &new).iter().map(|l| (l.kind, l.old, l.new)).collect();
        assert_eq!(kinds[0].0, LineKind::Gap);
        assert_eq!(kinds[1], (LineKind::Same, Some(7), Some(7)));
        assert_eq!(kinds[4..6], [(LineKind::Removed, Some(10), None), (LineKind::Added, None, Some(10))]);
        assert_eq!(kinds[9].0, LineKind::Gap);
        assert_eq!(kinds.last(), Some(&(LineKind::Added, None, Some(31))));
    }
}
