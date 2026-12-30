//! Incremental, add-only ingest of transcript files. Transcripts are only ever read.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::parse::Parsed;

#[derive(Debug, Default, Serialize)]
pub struct Stats {
    /// Transcript files found.
    pub files: usize,
    /// Files with something new to read.
    pub changed: usize,
    pub new_entries: usize,
    pub malformed_lines: usize,
    /// Files that could not be read.
    pub errors: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Sidecar {
    agent_type: Option<String>,
    description: Option<String>,
    tool_use_id: Option<String>,
}

struct Transcript {
    path: PathBuf,
    session_id: String,
    /// Root session, for subagents.
    parent_id: Option<String>,
}

/// Recognises `<project>/<session>.jsonl` and `<project>/<session>/subagents/**/*.jsonl`.
fn classify(root: &Path, path: &Path) -> Option<Transcript> {
    if path.extension() != Some(OsStr::new("jsonl")) {
        return None;
    }
    let parts: Vec<_> = path
        .strip_prefix(root)
        .ok()?
        .iter()
        .map(|c| c.to_string_lossy().into_owned())
        .collect();
    let parent_id = match parts.as_slice() {
        [_, _] => None,
        [_, session, dir, .., _] if dir == "subagents" => Some(session.clone()),
        _ => return None,
    };
    Some(Transcript {
        path: path.to_path_buf(),
        session_id: path.file_stem()?.to_string_lossy().into_owned(),
        parent_id,
    })
}

/// Reads whatever was appended since the last run. `progress` gets (done, total).
pub fn run(
    conn: &mut Connection,
    root: &Path,
    mut progress: impl FnMut(usize, usize),
) -> Result<Stats> {
    let mut stats = Stats::default();
    if !root.exists() {
        return Ok(stats);
    }
    let mut found = Vec::new();
    for item in WalkDir::new(root).sort_by_file_name() {
        match item {
            Ok(e) if e.file_type().is_file() => found.extend(classify(root, e.path())),
            Ok(_) => {}
            Err(e)
                if e.io_error()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
            Err(e) => stats.errors.push(e.to_string()),
        }
    }
    stats.files = found.len();
    for (i, t) in found.iter().enumerate() {
        // An unreadable file shouldn't block searching everything else.
        match read_new(conn, t) {
            Ok(Some((parsed, pos))) => {
                stats.changed += 1;
                stats.malformed_lines += parsed.malformed;
                stats.new_entries += save(conn, t, &parsed, &pos)
                    .with_context(|| format!("indexing {}", t.path.display()))?;
            }
            Ok(None) => {}
            Err(ReadError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(ReadError::Io(e)) => stats.errors.push(format!("{}: {e}", t.path.display())),
            Err(ReadError::Db(e)) => return Err(e).context("reading index"),
        }
        progress(i + 1, found.len());
    }
    Ok(stats)
}

enum ReadError {
    Io(std::io::Error),
    Db(rusqlite::Error),
}
impl From<std::io::Error> for ReadError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<rusqlite::Error> for ReadError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e)
    }
}

struct Position {
    size: i64,
    mtime_ns: i64,
    offset: u64,
}

fn read_new(conn: &Connection, t: &Transcript) -> Result<Option<(Parsed, Position)>, ReadError> {
    // Stat before reading: anything appended meanwhile changes the size, so
    // the next pass will look again.
    let meta = fs::metadata(&t.path)?;
    let size = meta.len() as i64;
    let mtime_ns = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64);
    let known: Option<(i64, i64, i64)> = conn
        .prepare_cached("SELECT size, mtime_ns, offset FROM files WHERE path = ?")?
        .query_row([t.path.to_string_lossy()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let mut offset = 0;
    if let Some((old_size, old_mtime, old_offset)) = known {
        if (old_size, old_mtime) == (size, mtime_ns) {
            return Ok(None);
        }
        // A shrunk file was rewritten: re-read it all, ignoring known entries.
        if size >= old_offset {
            offset = old_offset as u64;
        }
    }

    let mut file = File::open(&t.path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut parsed = Parsed::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') {
            break; // end of file, or a line still being written: leave it for next time
        }
        offset += n as u64;
        parsed.line(&line, t.parent_id.is_some());
    }
    Ok(Some((
        parsed,
        Position {
            size,
            mtime_ns,
            offset,
        },
    )))
}

fn save(conn: &mut Connection, t: &Transcript, p: &Parsed, pos: &Position) -> Result<usize> {
    let path = t.path.to_string_lossy();
    let tx = conn.transaction()?;
    let mut added = 0;
    {
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO entries
               (session_id, uuid, part, ts, kind, tool_name, file_path, tool_use_id, text)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )?;
        for e in &p.entries {
            added += insert.execute(params![
                t.session_id,
                e.uuid,
                e.part,
                e.ts,
                e.kind,
                e.tool_name,
                e.file_path,
                e.tool_use_id,
                e.text
            ])?;
        }
    }
    if p.records > 0 {
        let side = t
            .parent_id
            .as_ref()
            .map(|_| sidecar(&t.path))
            .unwrap_or_default();
        let title = if p.title.is_empty() {
            side.description.unwrap_or_default()
        } else {
            p.title.clone()
        };
        // ?6 is the title, ?12 an agent name that only fills in for a missing one.
        tx.prepare_cached(
            "INSERT INTO sessions (id, parent_id, source_path, cwd, git_branch, title, custom_title,
                                   agent_type, entrypoint, spawn_tool_use_id, first_ts, last_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, COALESCE(NULLIF(?6, ''), ?12), ?7, ?8, ?9, ?10, ?11, ?13)
             ON CONFLICT(id) DO UPDATE SET
               source_path = excluded.source_path,
               cwd = COALESCE(NULLIF(cwd, ''), excluded.cwd),
               entrypoint = COALESCE(NULLIF(entrypoint, ''), excluded.entrypoint),
               git_branch = COALESCE(NULLIF(excluded.git_branch, ''), git_branch),
               title = COALESCE(NULLIF(?6, ''), NULLIF(title, ''), ?12),
               custom_title = COALESCE(NULLIF(excluded.custom_title, ''), custom_title),
               agent_type = COALESCE(NULLIF(excluded.agent_type, ''), agent_type),
               spawn_tool_use_id = COALESCE(NULLIF(excluded.spawn_tool_use_id, ''), spawn_tool_use_id),
               first_ts = MIN(COALESCE(first_ts, excluded.first_ts), COALESCE(excluded.first_ts, first_ts)),
               last_ts = MAX(COALESCE(last_ts, excluded.last_ts), COALESCE(excluded.last_ts, last_ts))",
        )?
        .execute(params![
            t.session_id,
            t.parent_id,
            path,
            p.cwd,
            p.git_branch,
            title,
            p.custom_title,
            side.agent_type.unwrap_or_default(),
            p.entrypoint,
            side.tool_use_id.unwrap_or_default(),
            p.first_ts,
            p.agent_name,
            p.last_ts,
        ])?;
    }
    tx.prepare_cached(
        "INSERT INTO files (path, session_id, size, mtime_ns, offset) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(path) DO UPDATE SET session_id = excluded.session_id,
           size = excluded.size, mtime_ns = excluded.mtime_ns, offset = excluded.offset",
    )?
    .execute(params![
        path,
        t.session_id,
        pos.size,
        pos.mtime_ns,
        pos.offset as i64
    ])?;
    tx.commit()?;
    Ok(added)
}

/// `agent-x.jsonl` has its details in `agent-x.meta.json`. Missing or bad is fine.
fn sidecar(path: &Path) -> Sidecar {
    fs::read(path.with_extension("meta.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
