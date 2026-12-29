//! Crush sessions in the SQLite database `crush.db`.
//!
//! Crush keeps one database per project, `.crush/crush.db` inside the folder it runs in (or the
//! one `options.data_directory` names), and lists every project it has opened in `projects.json`
//! in its global data folder. Only the databases listed there are read, so no folders are
//! searched. The tables are `sessions` and `messages`; a message's words are in the `text` parts
//! of its `parts` JSON.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use serde_json::Value;

use super::Item;
use super::opencode::{Turn, open, rows, sessions};
use super::sessions::{Session, db_items};
use crate::util;

/// Prompts Crush queues itself and stores as the user's: after it compacted a session, and after
/// a reply that wrote a tool call as text.
const RESUMED: &str = "The previous session was interrupted because it got too long";
const NUDGE: &str = "Your last reply wrote a tool call as plain text";

/// Crush's global data folder, where `projects.json` is: `$CRUSH_GLOBAL_DATA`, else
/// `$XDG_DATA_HOME/crush`, else `%LOCALAPPDATA%\crush` on Windows and `~/.local/share/crush`
/// elsewhere, macOS included.
pub fn data_dir(env: &impl Fn(&str) -> Option<String>, home: &Path) -> PathBuf {
    let set = |key: &str| env(key).filter(|v| !v.trim().is_empty());
    if let Some(dir) = set("CRUSH_GLOBAL_DATA") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = set("XDG_DATA_HOME") {
        return PathBuf::from(dir).join("crush");
    }
    if cfg!(windows) {
        set("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"))
            .join("crush")
    } else {
        home.join(".local").join("share").join("crush")
    }
}

/// One project from `projects.json`: the folder Crush ran in and where it keeps `crush.db`.
fn projects(data: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Some(list) = std::fs::read(data.join("projects.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
    else {
        return Vec::new();
    };
    list["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let path = PathBuf::from(p["path"].as_str()?);
            let dir = PathBuf::from(p["data_dir"].as_str()?);
            (path.is_absolute() && dir.is_absolute()).then_some((path, dir))
        })
        .collect()
}

/// Every Crush database `projects.json` lists that is on disk, with the project folder its
/// sessions ran in. A database several projects share has that folder only when one of them
/// holds it: the sessions themselves do not say where they ran.
pub fn databases(
    env: &impl Fn(&str) -> Option<String>,
    home: &Path,
) -> Vec<(PathBuf, Option<PathBuf>)> {
    let listed = projects(&data_dir(env, home));
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for (_, dir) in &listed {
        let db = dir.join("crush.db");
        if !db.is_file() || !seen.insert(std::fs::canonicalize(&db).unwrap_or_else(|_| db.clone()))
        {
            continue;
        }
        let users: Vec<&PathBuf> = listed
            .iter()
            .filter(|(_, d)| d == dir)
            .map(|(path, _)| path)
            .collect();
        let cwd = users
            .iter()
            .find(|path| dir.parent() == Some(path.as_path()))
            .or_else(|| users.first().filter(|_| users.len() == 1))
            .map(|path| path.to_path_buf());
        found.push((db, cwd));
    }
    found
}

/// The Crush databases on this machine.
pub fn agent_databases() -> Vec<(PathBuf, Option<PathBuf>)> {
    databases(&|key| std::env::var(key).ok(), &util::home())
}

/// The ideas in the databases `dbs`, how many sessions gave them, and the databases that could
/// not be read.
pub fn items(
    agent: &str,
    dbs: &[(PathBuf, Option<PathBuf>)],
    days: u32,
    skip_under: &Path,
) -> (Vec<Item>, usize, Vec<String>) {
    let (mut items, mut files, mut problems) = (Vec::new(), 0, Vec::new());
    for (db, cwd) in dbs {
        match read(db, cwd.as_deref(), days) {
            Ok(found) => {
                let (more, n) = db_items(agent, db, found, skip_under);
                items.extend(more);
                files += n;
            }
            Err(e) => problems.push(format!("{e:#}")),
        }
    }
    (items, files, problems)
}

/// The sessions in `db` with messages from the last `days`, newest first.
pub fn read(db: &Path, cwd: Option<&Path>, days: u32) -> Result<Vec<(DateTime<Local>, Session)>> {
    // Crush stores times in seconds.
    let since = Local::now().timestamp() - i64::from(days) * 86_400;
    let mut turns =
        query(db, since).with_context(|| format!("could not read {}", util::tilde(db)))?;
    turns.retain(|t| !(t.user && (t.text.starts_with(RESUMED) || t.text.starts_with(NUDGE))));
    for turn in &mut turns {
        turn.directory = cwd.map(|c| c.to_string_lossy().into_owned());
    }
    Ok(sessions(turns))
}

/// Sessions the user started: subagent and title sessions have a parent. A compaction summary is
/// not a reply, and hidden text is a prompt Crush wrote. Newest first, so the row budget keeps
/// the newest turns.
const TURNS: &str = "SELECT s.id, NULL, s.created_at * 1000, m.role, \
    (SELECT group_concat(t, char(10)) FROM (SELECT json_extract(c.value, '$.data.text') AS t \
       FROM json_each(CASE WHEN json_valid(m.parts) THEN m.parts ELSE '[]' END) c \
       WHERE (CASE WHEN c.type = 'object' THEN json_extract(c.value, '$.type') END) = 'text' \
         AND (CASE WHEN c.type = 'object' THEN json_extract(c.value, '$.data.hidden') END) IS NOT 1 \
       ORDER BY c.key)), \
    m.created_at * 1000 \
    FROM messages m JOIN sessions s ON s.id = m.session_id \
    WHERE m.created_at >= ?1 AND s.parent_session_id IS NULL AND m.is_summary_message = 0 \
    ORDER BY s.created_at DESC, s.id DESC, m.created_at DESC, m.rowid DESC";

fn query(db: &Path, since: i64) -> Result<Vec<Turn>> {
    let conn = open(db)?;
    Ok(rows(&conn, TURNS, since)?)
}

#[cfg(test)]
#[path = "crush_tests.rs"]
mod tests;
