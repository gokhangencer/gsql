//! Shortcuts. Defaults follow SSMS; `keymap.json` in the data folder overrides them per action.

use std::{collections::BTreeMap, path::PathBuf, rc::Rc};

use gpui::{App, KeyBinding, KeyBindingContextPredicate, actions};

actions!(
    sqlnook,
    [
        RunQuery, CancelQuery, NewQuery, CloseTab, ReopenTab, NextTab, PrevTab, OpenFile, SaveFile, SaveFileAs,
        ToggleResults, ToggleSidebar, ShowHistory, Connect, CommentLines, UncommentLines, UpperCase, LowerCase,
        CopyCell, EditKeymap, ToggleTheme,
        ShowExplorer, ShowFiles, ShowSuggestions, RefreshMetadata,
        ToggleBookmark, NextBookmark, PrevBookmark,
        CopyWithHeaders, SelectAllCells, ExtendUp, ExtendDown, ExtendLeft, ExtendRight,
        NextPage, PrevPage,
        EditCell, SaveChanges, AddRow, DeleteRow, NextCell, PrevCell,
        ShowGit, CommitChanges, CompareSchemas,
        SplitView, OtherPane
    ]
);

pub const CONTEXT: &str = "SqlNook";
const RESULTS: &str = "Results";
/// A cell that is being edited.
const CELL: &str = "Results > Input";
/// As deep as the table, whose own keys would win otherwise.
const GRID: &str = "Results > DataTable";
const EDITOR: &str = "SqlNook > Input";
/// The first part is as deep as the text field, whose own keys would win otherwise.
const GIT: &str = "GitPanel > Input || GitPanel";

/// Action, key context, default keys. A space separates the strokes of a chord.
const DEFAULTS: &[(&str, &str, &[&str])] = &[
    ("RunQuery", CONTEXT, &["f5", "ctrl-e", "ctrl-enter"]),
    // SSMS also uses Alt+Break, a key GPUI does not report on Windows.
    ("CancelQuery", CONTEXT, &["shift-f5"]),
    ("NewQuery", CONTEXT, &["ctrl-n"]),
    ("CloseTab", CONTEXT, &["ctrl-f4", "ctrl-w"]),
    ("ReopenTab", CONTEXT, &["ctrl-shift-t"]),
    ("NextTab", CONTEXT, &["ctrl-tab", "ctrl-f6"]),
    ("PrevTab", CONTEXT, &["ctrl-shift-tab", "ctrl-shift-f6"]),
    ("OpenFile", CONTEXT, &["ctrl-o"]),
    ("SaveFile", CONTEXT, &["ctrl-s"]),
    ("SaveFileAs", CONTEXT, &["ctrl-shift-s"]),
    ("ToggleResults", CONTEXT, &["ctrl-r"]),
    ("ToggleSidebar", CONTEXT, &["ctrl-alt-l"]),
    ("ShowHistory", CONTEXT, &["ctrl-alt-h"]),
    ("ShowExplorer", CONTEXT, &["f8"]),
    ("ShowFiles", CONTEXT, &["ctrl-alt-f"]),
    ("RefreshMetadata", CONTEXT, &["ctrl-shift-r"]),
    ("ToggleBookmark", EDITOR, &["ctrl-f2"]),
    ("NextBookmark", EDITOR, &["f2"]),
    ("PrevBookmark", EDITOR, &["shift-f2"]),
    ("ShowSuggestions", EDITOR, &["ctrl-space"]),
    ("Connect", CONTEXT, &["ctrl-alt-c"]),
    ("CommentLines", EDITOR, &["ctrl-k ctrl-c"]),
    ("UncommentLines", EDITOR, &["ctrl-k ctrl-u"]),
    ("UpperCase", EDITOR, &["ctrl-shift-u"]),
    ("LowerCase", EDITOR, &["ctrl-shift-l"]),
    ("CopyCell", RESULTS, &["ctrl-c"]),
    ("CopyWithHeaders", RESULTS, &["ctrl-shift-c"]),
    ("SelectAllCells", GRID, &["ctrl-a"]),
    ("ExtendUp", GRID, &["shift-up"]),
    ("ExtendDown", GRID, &["shift-down"]),
    ("ExtendLeft", GRID, &["shift-left"]),
    ("ExtendRight", GRID, &["shift-right"]),
    ("NextPage", RESULTS, &["alt-pagedown"]),
    ("PrevPage", RESULTS, &["alt-pageup"]),
    ("EditCell", RESULTS, &["f2", "enter"]),
    ("AddRow", RESULTS, &["insert"]),
    ("DeleteRow", RESULTS, &["delete"]),
    ("NextCell", CELL, &["tab"]),
    ("PrevCell", CELL, &["shift-tab"]),
    // Saves the script when no cell was changed.
    ("SaveChanges", RESULTS, &["ctrl-s"]),
    ("ShowGit", CONTEXT, &["ctrl-alt-g"]),
    ("CommitChanges", GIT, &["ctrl-enter"]),
    ("CompareSchemas", CONTEXT, &["ctrl-alt-d"]),
    // Not Ctrl+\\, which many keyboard layouts have no key for.
    ("SplitView", CONTEXT, &["ctrl-alt-n"]),
    ("OtherPane", CONTEXT, &["f6"]),
    ("EditKeymap", CONTEXT, &[]),
    ("ToggleTheme", CONTEXT, &[]),
];

pub fn path() -> PathBuf {
    super::data_dir().join("keymap.json")
}

type UserKeys = BTreeMap<String, Vec<String>>;

/// The file offered for editing: every action with its default keys.
pub fn default_file() -> String {
    let keys: UserKeys = DEFAULTS
        .iter()
        .map(|(name, _, keys)| (name.to_string(), keys.iter().map(|k| k.to_string()).collect()))
        .collect();
    serde_json::to_string_pretty(&keys).expect("string map")
}

fn parse(json: &str) -> Result<UserKeys, String> {
    let keys: UserKeys = serde_json::from_str(json).map_err(|e| e.to_string())?;
    match keys.keys().find(|name| !DEFAULTS.iter().any(|(n, ..)| n == name)) {
        Some(unknown) => Err(format!("Unknown action: {unknown}")),
        None => Ok(keys),
    }
}

/// Binds the defaults overridden by the user's file. Problems fall back to defaults and are returned.
pub fn load(cx: &mut App) -> Option<String> {
    let mut problem = None;
    let user = match std::fs::read_to_string(path()) {
        Ok(json) => parse(&json).unwrap_or_else(|e| {
            problem = Some(e);
            UserKeys::new()
        }),
        Err(_) => UserKeys::new(),
    };
    let mut bindings = Vec::new();
    for (name, context, defaults) in DEFAULTS {
        let keys = user.get(*name).cloned().unwrap_or_else(|| defaults.iter().map(|k| k.to_string()).collect());
        for key in keys {
            let predicate = KeyBindingContextPredicate::parse(context).expect("valid context");
            let action = cx.build_action(&format!("sqlnook::{name}"), None).expect("registered action");
            match KeyBinding::load(&key, action, Some(Rc::new(predicate)), false, None, cx) {
                Ok(binding) => bindings.push(binding),
                Err(e) => problem = Some(format!("{name}: {e}")),
            }
        }
    }
    cx.bind_keys(bindings);
    problem
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_file_is_valid_and_unknown_actions_are_reported() {
        assert_eq!(parse(&default_file()).unwrap().len(), DEFAULTS.len());
        assert!(parse(r#"{"Nope": []}"#).unwrap_err().contains("Nope"));
        assert!(parse("{").is_err());
    }
}
