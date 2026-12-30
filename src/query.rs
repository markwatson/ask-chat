//! Search, session listing and transcript views over the index.

use anyhow::{Context, Result, bail};
use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
use regex::Regex;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, ToSql, params, params_from_iter};
use serde::{Serialize, Serializer};

use crate::{fts, when};

const LISTING_CHARS: usize = 240;
const EXCERPT_BYTES: usize = 100;
pub const DEFAULT_CONTEXT: usize = 5;

/// Options shared by `search` and `sessions`. List items may be comma-separated.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct Filters {
    /// Entry kinds: user, assistant, tool_use, prompt (given to a subagent); comma-separated
    #[arg(short = 'k', long, value_name = "KINDS")]
    pub kind: Vec<String>,
    /// Tool names, as globs: Bash, 'mcp__*'; comma-separated, any case
    #[arg(short = 't', long, value_name = "GLOBS")]
    pub tool: Vec<String>,
    /// Tool calls on files whose path contains this
    #[arg(short = 'f', long)]
    pub file: Option<String>,
    /// Sessions whose working directory contains this
    #[arg(short = 'p', long)]
    pub project: Option<String>,
    /// One session, by id or prefix (may be a subagent)
    #[arg(short = 's', long)]
    pub session: Option<String>,
    /// From the start of: today, yesterday, 12h, 3d, 2w, 6m (months), 2026, 2026-01, 2026-01-31, RFC 3339
    #[arg(long, value_name = "WHEN")]
    pub since: Option<String>,
    /// Up to and including a period, same forms. Relative forms (3d) end now, so give a date here
    #[arg(long, value_name = "WHEN")]
    pub until: Option<String>,
    /// Within a period, same forms
    #[arg(long, value_name = "WHEN")]
    pub date: Option<String>,
    /// Include subagent transcripts
    #[arg(long)]
    pub subagents: bool,
    /// Leave out sessions started this way, e.g. sdk-cli (headless); comma-separated
    #[arg(long, value_name = "NAMES")]
    pub exclude_entrypoints: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchOpts {
    pub query: String,
    pub regex: bool,
    pub raw: bool,
    pub newest: bool,
    pub limit: usize,
    pub filters: Filters,
}

#[derive(Clone, Debug, Default)]
pub struct SessionsOpts {
    pub matches: Vec<String>,
    pub limit: usize,
    pub filters: Filters,
}

#[derive(Clone, Debug, Default)]
pub struct ShowOpts {
    /// Session id, unique prefix, or `#entry`.
    pub target: String,
    /// Centre on this entry.
    pub around: Option<i64>,
    pub context: usize,
    pub kind: Vec<String>,
    pub offset: usize,
    /// 0 for everything.
    pub limit: usize,
}

fn local_time<S: Serializer>(ms: &i64, s: S) -> Result<S::Ok, S::Error> {
    let z = Timestamp::from_millisecond(*ms)
        .unwrap_or_default()
        .to_zoned_datetime(TimeZone::system());
    s.serialize_str(&z.strftime("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string())
}

fn local_time_opt<S: Serializer>(ms: &Option<i64>, s: S) -> Result<S::Ok, S::Error> {
    match ms {
        Some(ms) => local_time(ms, s),
        None => s.serialize_none(),
    }
}

#[derive(Debug, Serialize)]
pub struct Hit {
    pub id: i64,
    pub session_id: String,
    #[serde(rename = "time", serialize_with = "local_time")]
    pub ts: i64,
    pub kind: String,
    pub tool_name: String,
    pub file_path: String,
    pub project: String,
    pub title: String,
    pub snippet: String,
}

#[derive(Debug, Serialize)]
pub struct SearchResult {
    pub hits: Vec<Hit>,
    /// More matched than the limit allowed.
    pub more: bool,
}

#[derive(Debug, Serialize)]
pub struct Session {
    pub id: String,
    pub parent_id: Option<String>,
    pub title: String,
    pub project: String,
    pub git_branch: String,
    pub agent_type: String,
    pub entrypoint: String,
    pub source_path: String,
    #[serde(rename = "first_time", serialize_with = "local_time_opt")]
    pub first_ts: Option<i64>,
    #[serde(rename = "last_time", serialize_with = "local_time_opt")]
    pub last_ts: Option<i64>,
    /// Typed prompts, or for subagents the prompts they were given.
    pub user_count: i64,
    pub assistant_count: i64,
    pub tool_count: i64,
    /// Session and entry of the call that spawned this subagent.
    pub spawned_by: Option<String>,
    pub spawn_entry: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct SessionsResult {
    pub sessions: Vec<Session>,
    pub more: bool,
}

#[derive(Debug, Serialize)]
pub struct TranscriptEntry {
    pub id: i64,
    #[serde(rename = "time", serialize_with = "local_time")]
    pub ts: i64,
    pub kind: String,
    pub tool_name: String,
    pub file_path: String,
    pub text: String,
    /// The subagent this call started.
    pub subagent: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Transcript {
    pub session: Session,
    /// All subagents of the root session.
    pub subagents: Vec<Session>,
    pub entries: Vec<TranscriptEntry>,
    pub center: Option<i64>,
    pub offset: usize,
    /// Entries in the session that pass the kind filter.
    pub total: usize,
}

/// SQL conditions, joined with AND, and their parameters in order.
#[derive(Default)]
struct Where {
    clauses: Vec<String>,
    params: Vec<Value>,
}

impl Where {
    fn add(&mut self, clause: impl Into<String>, params: impl IntoIterator<Item = Value>) {
        self.clauses.push(clause.into());
        self.params.extend(params);
    }

    fn sql(&self) -> String {
        if self.clauses.is_empty() {
            "1".into()
        } else {
            self.clauses.join(" AND ")
        }
    }
}

fn split_list(items: &[String]) -> Vec<String> {
    items
        .iter()
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn marks(n: usize) -> String {
    vec!["?"; n].join(", ")
}

/// Filters arriving as "" (common from MCP clients) mean "not set".
fn given(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn parse_kinds(items: &[String]) -> Result<Vec<Value>> {
    split_list(items)
        .iter()
        .map(|k| {
            Ok(Value::from(
                match k.to_lowercase().as_str() {
                    "user" | "human" => "user",
                    "assistant" | "model" | "ai" => "assistant",
                    "tool_use" | "tool" | "tools" | "tool-use" => "tool_use",
                    "prompt" | "prompts" => "prompt",
                    _ => bail!("unknown kind {k:?}: use user, assistant, tool_use or prompt"),
                }
                .to_string(),
            ))
        })
        .collect()
}

/// `since`, `until` and `date` as an optional start and exclusive end.
fn time_bounds(f: &Filters, now: &ZonedDateTime) -> Result<(Option<i64>, Option<i64>)> {
    if let Some(d) = given(&f.date) {
        if given(&f.since).is_some() || given(&f.until).is_some() {
            bail!("date can't be combined with since or until");
        }
        let (a, b) = when::range(d, now)?;
        return Ok((Some(a), Some(b)));
    }
    let since = given(&f.since)
        .map(|s| when::range(s, now))
        .transpose()?
        .map(|r| r.0);
    let until = given(&f.until)
        .map(|s| when::range(s, now))
        .transpose()?
        .map(|r| r.1);
    if let (Some(a), Some(b)) = (since, until)
        && a >= b
    {
        bail!("since is after until, so nothing can match");
    }
    Ok((since, until))
}

fn add_kind(w: &mut Where, kinds: &[String]) -> Result<()> {
    let kinds = parse_kinds(kinds)?;
    if !kinds.is_empty() {
        w.add(format!("e.kind IN ({})", marks(kinds.len())), kinds);
    }
    Ok(())
}

/// Conditions on the entry itself (`e`), apart from its time.
fn entry_filters(f: &Filters) -> Result<Where> {
    let mut w = Where::default();
    add_kind(&mut w, &f.kind)?;
    let tools = split_list(&f.tool);
    if !tools.is_empty() {
        let globs = vec!["lower(e.tool_name) GLOB lower(?)"; tools.len()].join(" OR ");
        w.add(
            format!("e.tool_name != '' AND ({globs})"),
            tools.into_iter().map(Value::from),
        );
    }
    if let Some(file) = given(&f.file) {
        w.add(
            "e.file_path != '' AND e.file_path LIKE ?",
            [format!("%{file}%").into()],
        );
    }
    Ok(w)
}

/// Conditions on the session (`s`), apart from its time.
fn session_filters(conn: &Connection, f: &Filters) -> Result<Where> {
    let mut w = Where::default();
    if let Some(p) = given(&f.project) {
        w.add("s.cwd LIKE ?", [format!("%{p}%").into()]);
    }
    if let Some(id) = given(&f.session) {
        w.add(
            "(s.id = ? OR s.id LIKE ? || '%')",
            [id.to_string().into(), id.to_string().into()],
        );
    } else if !f.subagents {
        w.add("s.parent_id IS NULL", []);
    }
    let exclude = split_list(&f.exclude_entrypoints);
    if !exclude.is_empty() {
        let known: Vec<String> = conn
            .prepare("SELECT DISTINCT entrypoint FROM sessions WHERE entrypoint != '' ORDER BY 1")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if let Some(bad) = exclude.iter().find(|e| !known.contains(e)) {
            bail!(
                "unknown entrypoint {bad:?}: the index has {}",
                known.join(", ")
            );
        }
        w.add(
            format!("NOT s.entrypoint IN ({})", marks(exclude.len())),
            exclude.into_iter().map(Value::from),
        );
    }
    Ok(w)
}

const DISPLAY_TITLE: &str = "COALESCE(NULLIF(s.custom_title, ''), s.title)";

fn fts_error(e: rusqlite::Error, query: &str) -> anyhow::Error {
    if e.to_string().contains("fts5: ") || e.to_string().contains("no such column") {
        anyhow::anyhow!("bad search query {query}: {e}")
    } else {
        e.into()
    }
}

pub fn search(conn: &Connection, o: &SearchOpts, now: &ZonedDateTime) -> Result<SearchResult> {
    if o.limit == 0 {
        bail!("limit must be at least 1");
    }
    if o.regex && o.raw {
        bail!("regex and raw can't be combined");
    }
    let mut w = Where::default();
    let (mut from, mut body) = (
        "entries e JOIN sessions s ON s.id = e.session_id",
        format!("substr(e.text, 1, {})", LISTING_CHARS + 1),
    );
    let mut order = "e.ts DESC, e.id DESC";
    let mut re = None;
    let mut match_text = String::new();
    if o.query.trim().is_empty() {
        // No query: list whatever passes the filters.
    } else if o.regex {
        re = Some(Regex::new(&o.query).context("invalid regex")?);
        body = "e.text".into();
    } else {
        match_text = if o.raw {
            o.query.clone()
        } else {
            fts::query(&o.query)
        };
        if match_text.is_empty() {
            bail!("nothing to search for in {:?}", o.query);
        }
        from = "entries_fts JOIN entries e ON e.id = entries_fts.rowid JOIN sessions s ON s.id = e.session_id";
        body = "snippet(entries_fts, 0, '**', '**', '…', 24)".into();
        if !o.newest {
            order = "bm25(entries_fts), e.id DESC";
        }
        w.add("entries_fts MATCH ?", [match_text.clone().into()]);
    }
    for part in [
        session_filters(conn, &o.filters)?,
        entry_filters(&o.filters)?,
    ] {
        w.clauses.extend(part.clauses);
        w.params.extend(part.params);
    }
    let (since, until) = time_bounds(&o.filters, now)?;
    if let Some(t) = since {
        w.add("e.ts >= ?", [t.into()]);
    }
    if let Some(t) = until {
        w.add("e.ts < ?", [t.into()]);
    }
    if re.is_some() {
        // Last, so the cheap conditions run first.
        w.add("e.text REGEXP ?", [o.query.clone().into()]);
    }
    let sql = format!(
        "SELECT e.id, e.session_id, e.ts, e.kind, e.tool_name, e.file_path, s.cwd, {DISPLAY_TITLE}, {body}
         FROM {from} WHERE {} ORDER BY {order} LIMIT {}",
        w.sql(),
        o.limit.saturating_add(1).min(i64::MAX as usize),
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut hits = stmt
        .query_map(params_from_iter(&w.params), |r| {
            Ok(Hit {
                id: r.get(0)?,
                session_id: r.get(1)?,
                ts: r.get(2)?,
                kind: r.get(3)?,
                tool_name: r.get(4)?,
                file_path: r.get(5)?,
                project: r.get(6)?,
                title: r.get(7)?,
                snippet: r.get(8)?,
            })
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(|e| fts_error(e, &match_text))?;
    let more = hits.len() > o.limit;
    hits.truncate(o.limit);
    for h in &mut hits {
        if let Some(re) = &re {
            h.snippet = excerpt(&h.snippet, re);
        } else if match_text.is_empty() {
            h.snippet = cut(&h.snippet, LISTING_CHARS);
        }
    }
    Ok(SearchResult { hits, more })
}

/// The first `max` characters, with an ellipsis if that dropped any.
pub fn cut(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// The first match in `**`, with some text either side.
fn excerpt(text: &str, re: &Regex) -> String {
    let Some(m) = re.find(text) else {
        return cut(text, LISTING_CHARS);
    };
    let start = text.ceil_char_boundary(m.start().saturating_sub(EXCERPT_BYTES));
    let end = text.floor_char_boundary((m.end() + EXCERPT_BYTES).min(text.len()));
    format!(
        "{}{}**{}**{}{}",
        if start > 0 { "…" } else { "" },
        &text[start..m.start()],
        m.as_str(),
        &text[m.end()..end],
        if end < text.len() { "…" } else { "" },
    )
}

const SESSION_COLUMNS: &str =
    "s.id, s.parent_id, COALESCE(NULLIF(s.custom_title, ''), s.title), s.cwd,
    s.git_branch, s.agent_type, s.entrypoint, s.source_path, s.first_ts, s.last_ts,
    (SELECT count(*) FROM entries e WHERE e.session_id = s.id AND e.kind IN ('user', 'prompt')),
    (SELECT count(*) FROM entries e WHERE e.session_id = s.id AND e.kind = 'assistant'),
    (SELECT count(*) FROM entries e WHERE e.session_id = s.id AND e.kind = 'tool_use')";

fn session_row(r: &Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: r.get(0)?,
        parent_id: r.get(1)?,
        title: r.get(2)?,
        project: r.get(3)?,
        git_branch: r.get(4)?,
        agent_type: r.get(5)?,
        entrypoint: r.get(6)?,
        source_path: r.get(7)?,
        first_ts: r.get(8)?,
        last_ts: r.get(9)?,
        user_count: r.get(10)?,
        assistant_count: r.get(11)?,
        tool_count: r.get(12)?,
        spawned_by: None,
        spawn_entry: None,
    })
}

/// Runs a session query and fills in which call spawned each subagent.
fn load_sessions(conn: &Connection, rest: &str, params: &[Value]) -> Result<Vec<Session>> {
    let mut out: Vec<Session> = conn
        .prepare(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions s WHERE {rest}"
        ))?
        .query_map(params_from_iter(params), session_row)?
        .collect::<rusqlite::Result<_>>()?;
    // Never the subagent itself: a fork's transcript repeats its own spawn call.
    let mut spawn = conn.prepare(
        "SELECT e.session_id, e.id FROM sessions s
         JOIN entries e ON e.tool_use_id = s.spawn_tool_use_id AND e.tool_use_id != ''
         JOIN sessions p ON p.id = e.session_id
         WHERE s.id = ? AND e.session_id != s.id AND (p.id = s.parent_id OR p.parent_id = s.parent_id)
         ORDER BY p.id = s.parent_id DESC, e.id LIMIT 1",
    )?;
    for s in out.iter_mut().filter(|s| s.parent_id.is_some()) {
        if let Some((by, entry)) = spawn
            .query_row([&s.id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
        {
            (s.spawned_by, s.spawn_entry) = (Some(by), Some(entry));
        }
    }
    Ok(out)
}

pub fn sessions(
    conn: &Connection,
    o: &SessionsOpts,
    now: &ZonedDateTime,
) -> Result<SessionsResult> {
    if o.limit == 0 {
        bail!("limit must be at least 1");
    }
    let mut w = session_filters(conn, &o.filters)?;
    // A session matches if it was active at any point in the range.
    let (since, until) = time_bounds(&o.filters, now)?;
    if let Some(t) = since {
        w.add("s.last_ts >= ?", [t.into()]);
    }
    if let Some(t) = until {
        w.add("s.first_ts < ?", [t.into()]);
    }
    // One entry has to satisfy all the entry filters together.
    let entry = entry_filters(&o.filters)?;
    if !entry.clauses.is_empty() {
        w.add(
            format!(
                "s.id IN (SELECT e.session_id FROM entries e WHERE {})",
                entry.sql()
            ),
            entry.params,
        );
    }
    // Each term may match in a different message.
    let mut terms = Vec::new();
    for m in o.matches.iter().filter(|m| !m.trim().is_empty()) {
        let q = fts::query(m);
        if q.is_empty() {
            bail!("nothing to search for in {m:?}");
        }
        let mut hit = Where::default();
        hit.add("entries_fts MATCH ?", [q.clone().into()]);
        add_kind(&mut hit, &o.filters.kind)?;
        w.add(
            format!(
                "s.id IN (SELECT e.session_id FROM entries_fts JOIN entries e ON e.id = entries_fts.rowid WHERE {})",
                hit.sql()
            ),
            hit.params,
        );
        terms.push(q);
    }
    let rest = format!(
        "{} ORDER BY s.last_ts DESC, s.id LIMIT {}",
        w.sql(),
        o.limit.saturating_add(1).min(i64::MAX as usize)
    );
    let mut sessions = load_sessions(conn, &rest, &w.params).map_err(|e| match e
        .downcast::<rusqlite::Error>()
    {
        Ok(e) => fts_error(e, &terms.join(" / ")),
        Err(e) => e,
    })?;
    let more = sessions.len() > o.limit;
    sessions.truncate(o.limit);
    Ok(SessionsResult { sessions, more })
}

fn resolve_session(conn: &Connection, id: &str) -> Result<String> {
    if id.is_empty() {
        bail!("no session given");
    }
    let found: Vec<String> = conn
        .prepare(
            "SELECT id FROM sessions WHERE id = ?1 OR substr(id, 1, length(?1)) = ?1
             ORDER BY id = ?1 DESC, id LIMIT 2",
        )?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    match &found[..] {
        [] => bail!("no session {id:?}"),
        [one] => Ok(one.clone()),
        [first, ..] if first == id => Ok(first.clone()),
        [a, b, ..] => bail!("session {id:?} is ambiguous: {a}, {b}, ..."),
    }
}

/// Parses `#123` or `123`.
pub fn parse_entry_id(s: &str) -> Result<i64> {
    let n = s.trim();
    n.strip_prefix('#')
        .unwrap_or(n)
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .with_context(|| format!("invalid entry id {s:?}"))
}

pub fn show(conn: &Connection, o: &ShowOpts) -> Result<Transcript> {
    let entry_session = |id: i64| -> Result<String> {
        conn.query_row("SELECT session_id FROM entries WHERE id = ?", [id], |r| {
            r.get(0)
        })
        .optional()?
        .with_context(|| format!("no entry #{id}"))
    };
    let target = o.target.trim();
    let (session_id, center) = if target.starts_with('#') {
        let id = parse_entry_id(target)?;
        if o.around.is_some_and(|a| a != id) {
            bail!(
                "{target} and around #{} are different entries",
                o.around.unwrap_or_default()
            );
        }
        (entry_session(id)?, Some(id))
    } else if target.is_empty()
        && let Some(id) = o.around
    {
        (entry_session(id)?, Some(id))
    } else {
        let sid = resolve_session(conn, target)?;
        if let Some(id) = o.around {
            let owner = entry_session(id)?;
            if owner != sid {
                bail!("entry #{id} is in session {owner}, not {sid}");
            }
        }
        (sid, o.around)
    };
    if center.is_some() && (o.offset > 0 || o.limit > 0) {
        bail!("offset and limit page through a whole session; use context with an entry");
    }

    let session = load_sessions(conn, "s.id = ?", &[session_id.clone().into()])?
        .pop()
        .with_context(|| format!("no session {session_id:?}"))?;
    let root = session
        .parent_id
        .clone()
        .unwrap_or_else(|| session_id.clone());
    let subagents = load_sessions(
        conn,
        "s.parent_id = ? ORDER BY s.first_ts, s.id",
        &[root.clone().into()],
    )?;

    let mut w = Where::default();
    w.add("e.session_id = ?", [session_id.clone().into()]);
    add_kind(&mut w, &o.kind)?;
    let total: i64 = conn.query_row(
        &format!("SELECT count(*) FROM entries e WHERE {}", w.sql()),
        params_from_iter(&w.params),
        |r| r.get(0),
    )?;

    let fetch = |cond: &str, extra: &[i64]| -> Result<Vec<TranscriptEntry>> {
        let mut args: Vec<&dyn ToSql> = w.params.iter().map(|p| p as &dyn ToSql).collect();
        args.extend(extra.iter().map(|p| p as &dyn ToSql));
        let sql = format!(
            "SELECT e.id, e.ts, e.kind, e.tool_name, e.file_path, e.text, e.tool_use_id
             FROM entries e WHERE {} {cond}",
            w.sql()
        );
        load_entries(conn, &sql, &args, &session_id, &root)
    };
    let entries = match center {
        Some(id) => {
            let n = i64::try_from(o.context)?;
            let mut list = fetch("AND e.id < ? ORDER BY e.id DESC LIMIT ?", &[id, n])?;
            list.reverse();
            // Included even if its kind is filtered out.
            list.extend(load_entries(
                conn,
                "SELECT e.id, e.ts, e.kind, e.tool_name, e.file_path, e.text, e.tool_use_id
                 FROM entries e WHERE e.id = ?",
                &[&id],
                &session_id,
                &root,
            )?);
            list.extend(fetch("AND e.id > ? ORDER BY e.id LIMIT ?", &[id, n])?);
            list
        }
        None => {
            let limit = if o.limit == 0 {
                -1
            } else {
                i64::try_from(o.limit)?
            };
            fetch(
                "ORDER BY e.id LIMIT ? OFFSET ?",
                &[limit, i64::try_from(o.offset)?],
            )?
        }
    };
    Ok(Transcript {
        session,
        subagents,
        entries,
        center,
        offset: o.offset,
        total: total as usize,
    })
}

fn load_entries(
    conn: &Connection,
    sql: &str,
    args: &[&dyn ToSql],
    session_id: &str,
    root: &str,
) -> Result<Vec<TranscriptEntry>> {
    let rows: Vec<(TranscriptEntry, String)> = conn
        .prepare(sql)?
        .query_map(args, |r| {
            Ok((
                TranscriptEntry {
                    id: r.get(0)?,
                    ts: r.get(1)?,
                    kind: r.get(2)?,
                    tool_name: r.get(3)?,
                    file_path: r.get(4)?,
                    text: r.get(5)?,
                    subagent: None,
                },
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut spawned = conn.prepare(
        "SELECT id FROM sessions WHERE spawn_tool_use_id = ?1 AND spawn_tool_use_id != ''
           AND parent_id = ?2 AND id != ?3 ORDER BY id LIMIT 1",
    )?;
    rows.into_iter()
        .map(|(mut e, call)| {
            if !call.is_empty() {
                e.subagent = spawned
                    .query_row(params![call, root, session_id], |r| r.get(0))
                    .optional()?;
            }
            Ok(e)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_respect_character_boundaries() {
        let text = format!("{}needle{}", "é".repeat(80), "日".repeat(80));
        let got = excerpt(&text, &Regex::new("n.*?e+dle").unwrap());
        assert!(got.starts_with('…') && got.ends_with('…'));
        assert!(got.contains("é**needle**日"));
        assert_eq!(
            excerpt("a needle", &Regex::new("needle").unwrap()),
            "a **needle**"
        );
    }

    #[test]
    fn kinds() {
        let kinds = |s: &str| parse_kinds(&[s.to_string()]);
        assert_eq!(kinds("human,AI , tools,prompts").unwrap().len(), 4);
        assert!(kinds("usr").is_err());
        assert!(kinds("").unwrap().is_empty());
    }
}
