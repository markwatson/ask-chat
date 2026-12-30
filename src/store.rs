//! The SQLite index: schema, connections and the `regexp` SQL function.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use regex::Regex;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

use crate::parse;

/// There are no migrations: the first column added to an existing table needs one.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS files (
  path TEXT PRIMARY KEY, session_id TEXT NOT NULL,
  size INTEGER NOT NULL,
  mtime_ns INTEGER NOT NULL,
  offset INTEGER NOT NULL);

CREATE TABLE IF NOT EXISTS sessions (
  id TEXT PRIMARY KEY,
  parent_id TEXT,
  source_path TEXT NOT NULL, cwd TEXT NOT NULL DEFAULT '', git_branch TEXT NOT NULL DEFAULT '',
  title TEXT NOT NULL DEFAULT '',
  custom_title TEXT NOT NULL DEFAULT '',
  agent_type TEXT NOT NULL DEFAULT '', entrypoint TEXT NOT NULL DEFAULT '',
  spawn_tool_use_id TEXT NOT NULL DEFAULT '',
  first_ts INTEGER, last_ts INTEGER);

CREATE TABLE IF NOT EXISTS entries (
  id INTEGER PRIMARY KEY,
  session_id TEXT NOT NULL, uuid TEXT NOT NULL, part INTEGER NOT NULL,
  ts INTEGER NOT NULL, kind TEXT NOT NULL,
  tool_name TEXT NOT NULL DEFAULT '', file_path TEXT NOT NULL DEFAULT '',
  tool_use_id TEXT NOT NULL DEFAULT '', text TEXT NOT NULL,
  UNIQUE(session_id, uuid, part));

CREATE VIRTUAL TABLE IF NOT EXISTS entries_fts USING fts5(
  text, content='entries', content_rowid='id', tokenize='porter unicode61');

CREATE TRIGGER IF NOT EXISTS entries_ai AFTER INSERT ON entries BEGIN
  INSERT INTO entries_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS entries_ad AFTER DELETE ON entries BEGIN
  INSERT INTO entries_fts(entries_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;

CREATE INDEX IF NOT EXISTS entries_session ON entries(session_id, id);
CREATE INDEX IF NOT EXISTS entries_ts ON entries(ts);
CREATE INDEX IF NOT EXISTS sessions_first_ts ON sessions(first_ts);
CREATE INDEX IF NOT EXISTS entries_tool ON entries(tool_name, ts) WHERE tool_name != '';
CREATE INDEX IF NOT EXISTS entries_file ON entries(file_path) WHERE file_path != '';
CREATE INDEX IF NOT EXISTS entries_tool_use ON entries(tool_use_id) WHERE tool_use_id != '';
CREATE INDEX IF NOT EXISTS sessions_parent ON sessions(parent_id) WHERE parent_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS sessions_spawn ON sessions(spawn_tool_use_id) WHERE spawn_tool_use_id != '';
";

/// Shown by `sql --schema` and used as the MCP `query` tool's description.
pub const SCHEMA_DOC: &str = "\
Run one read-only SQL statement (SQLite dialect) over the index of Claude Code transcripts.
Only SELECT / WITH over the tables below is allowed. Results are capped by row count, cell length and time.

sessions: one row per transcript (top-level session or subagent)
  id                 session id; 'agent-<hex>' for subagents
  parent_id          root session of a subagent, however nested; NULL for top-level sessions
  source_path        transcript file (may since have been deleted)
  cwd                working directory the session started in
  git_branch         most recent git branch
  title              generated title; for subagents, the task description
  custom_title       user-set title; display COALESCE(NULLIF(custom_title,''), title)
  agent_type         subagent type ('Explore', 'fork', ...); '' for top-level sessions
  entrypoint         'cli', 'sdk-cli' (headless claude -p), 'claude-desktop', ...
  spawn_tool_use_id  entries.tool_use_id of the call that spawned this subagent
                     (a fork's own transcript repeats that call: exclude e.session_id = s.id when joining)
  first_ts, last_ts  time span, unix milliseconds

entries: one row per message or tool call (tool output and thinking are not indexed)
  id           the '#id' shown elsewhere; for transcript order use ORDER BY ts, id
  session_id   sessions.id
  uuid, part   source record and content-block index within it
  ts           unix milliseconds
  kind         'user' (typed by the human), 'prompt' (given to a subagent), 'assistant', 'tool_use',
               'system' (from the harness or another agent: notifications, summaries, command output)
  tool_name    for tool_use: 'Bash', 'Edit', 'mcp__...'
  file_path    for tool_use: the file it targets, if any
  tool_use_id  for tool_use: the call's id
  text         message text, or tool name plus sorted 'key: value' input lines (max 8000 chars)

entries_fts: FTS5 index over entries.text, with rowid = entries.id (porter stemming)
  SELECT e.id, e.text FROM entries_fts JOIN entries e ON e.id = entries_fts.rowid
  WHERE entries_fts MATCH '\"some phrase\" word*' ORDER BY bm25(entries_fts)

files: ingest bookkeeping, one row per transcript file
  path, session_id, size, mtime_ns, offset

Local time: datetime(ts/1000, 'unixepoch', 'localtime'). Regex: text REGEXP 'pattern' (case-sensitive; use (?i)).
";

/// Has transcripts read again if an older parser indexed them. Known entries are
/// ignored on the way in, so this only adds, and deleted transcripts keep theirs.
fn reread_if_outdated(conn: &mut Connection) -> rusqlite::Result<()> {
    let version = |c: &Connection| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
    if version(conn)? >= parse::VERSION {
        return Ok(());
    }
    let tx = conn.transaction()?;
    if version(&tx)? < parse::VERSION {
        tx.execute("UPDATE files SET offset = 0, size = -1", [])?;
        tx.pragma_update(None, "user_version", parse::VERSION)?;
    }
    tx.commit()
}

/// Opens (creating if needed) the read-write index.
pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        create_private_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    create_private_file(path).with_context(|| format!("creating {}", path.display()))?;
    let mut conn =
        Connection::open(path).with_context(|| format!("opening index {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .with_context(|| format!("opening index {}", path.display()))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);
    conn.execute_batch(SCHEMA).context("creating schema")?;
    reread_if_outdated(&mut conn).context("updating index")?;
    // Only now is it known to be an index, and not some other file named by mistake.
    make_private(path).with_context(|| format!("restricting access to {}", path.display()))?;
    register_regexp(&conn)?;
    Ok(conn)
}

// The index holds transcript text, so only its owner may read it.

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// SQLite gives its -wal and -shm files the same mode as the database.
fn create_private_file(path: &Path) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Tightens an index that was created, or later changed, to be more open.
fn make_private(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    for p in with_wal_files(path) {
        use std::os::unix::fs::PermissionsExt;
        match fs::metadata(&p) {
            Ok(m) if m.permissions().mode() & 0o077 != 0 => {
                fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn with_wal_files(path: &Path) -> [PathBuf; 3] {
    ["", "-wal", "-shm"].map(|suffix| {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        p.into()
    })
}

/// Opens the index read-only, for arbitrary SQL.
pub fn open_read_only(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening index {} read-only", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "query_only", true)?;
    register_regexp(&conn)?;
    Ok(conn)
}

/// `text REGEXP pattern` is `regexp(pattern, text)`. SQLite's auxiliary data
/// keeps the compiled pattern for the length of a statement.
fn register_regexp(conn: &Connection) -> Result<()> {
    conn.create_scalar_function(
        "regexp",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let re: Arc<Regex> = ctx.get_or_create_aux(
                0,
                |v| -> std::result::Result<Regex, Box<dyn std::error::Error + Send + Sync>> {
                    Ok(Regex::new(v.as_str()?)?)
                },
            )?;
            Ok(ctx
                .get::<Option<String>>(1)?
                .is_some_and(|t| re.is_match(&t)))
        },
    )?;
    Ok(())
}

/// Resolves as much of `path` as exists, so symlinks can't hide where it points.
fn resolve(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut rest = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(real) = cur.canonicalize() {
            return rest.iter().rev().fold(real, |p, c| p.join(c));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                cur = parent;
            }
            _ => return abs,
        }
    }
}

/// The index must never land among Claude's own files: opening it writes, and
/// a rebuild deletes.
pub fn check_location(db: &Path, root: &Path, home: Option<&Path>) -> Result<()> {
    let real = resolve(db);
    let claude = home.map(|h| h.join(".claude"));
    for dir in [Some(root), claude.as_deref()].into_iter().flatten() {
        if real.starts_with(resolve(dir)) {
            bail!(
                "refusing to put the index at {}: {} holds Claude's own files",
                db.display(),
                dir.display()
            );
        }
    }
    Ok(())
}

/// Deletes the index and its WAL files, but only if it really is one of ours.
pub fn delete(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let ours = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|c| {
            c.query_row(
                "SELECT count(*) FROM sqlite_master
                 WHERE name IN ('files', 'sessions', 'entries', 'entries_fts')",
                [],
                |r| r.get::<_, i64>(0),
            )
        })
        .is_ok_and(|n| n == 4);
    if !ours {
        bail!(
            "{} is not an ask-chat index; not deleting it",
            path.display()
        );
    }
    for p in with_wal_files(path) {
        match fs::remove_file(&p) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("deleting {}", p.display()));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_doc_names_every_column() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("i.db")).unwrap();
        for table in ["sessions", "entries", "files"] {
            // Only look in the table's own section.
            let start = SCHEMA_DOC.find(&format!("\n{table}: ")).unwrap();
            let section = SCHEMA_DOC[start..].split("\n\n").next().unwrap();
            let words: Vec<&str> = section
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .collect();
            let mut st = conn
                .prepare("SELECT name FROM pragma_table_info(?)")
                .unwrap();
            let cols: Vec<String> = st
                .query_map([table], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(!cols.is_empty());
            for col in cols {
                assert!(
                    words.contains(&col.as_str()),
                    "{table}.{col} is not documented"
                );
            }
        }
    }

    #[test]
    fn delete_only_removes_an_index() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("notes.jsonl");
        fs::write(&other, "{}\n").unwrap();
        assert!(delete(&other).is_err());
        assert!(other.exists());

        let db = dir.path().join("i.db");
        drop(open(&db).unwrap());
        delete(&db).unwrap();
        assert!(!db.exists());
        delete(&db).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn index_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let chmod = |p: &Path, m| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("new/i.db");
        let conn = open(&db).unwrap();
        assert_eq!(mode(db.parent().unwrap()), 0o700);
        for p in with_wal_files(&db) {
            assert_eq!(mode(&p), 0o600, "{}", p.display());
            chmod(&p, 0o644);
        }
        let again = open(&db).unwrap();
        for p in with_wal_files(&db) {
            assert_eq!(mode(&p), 0o600, "{}", p.display());
        }
        drop((conn, again));

        // A file that isn't an index is left alone.
        let other = tmp.path().join("notes.txt");
        fs::write(&other, "not a database, just some notes\n").unwrap();
        chmod(&other, 0o644);
        assert!(open(&other).is_err());
        assert_eq!(mode(&other), 0o644);
    }

    #[test]
    fn index_may_not_live_in_claude_dir() {
        let home = tempfile::tempdir().unwrap();
        let claude = home.path().join(".claude");
        fs::create_dir(&claude).unwrap();
        let root = home.path().join("elsewhere");
        let check = |p: PathBuf| check_location(&p, &root, Some(home.path()));
        assert!(check(claude.join("x/i.db")).is_err());
        assert!(check(root.join("i.db")).is_err());
        assert!(check(home.path().join("ok/i.db")).is_ok());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&claude, home.path().join("link")).unwrap();
            assert!(check(home.path().join("link/i.db")).is_err());
        }
    }
}
