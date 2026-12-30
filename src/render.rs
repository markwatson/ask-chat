//! Text output. Indexed text is untrusted, so everything goes through `Out`,
//! which makes terminal control characters visible.

use std::fmt::{self, Write};

use jiff::{Timestamp, tz::TimeZone};
use serde_json::Value;

use crate::ingest::Stats;
use crate::query::{SearchResult, Session, SessionsResult, Transcript, cut};
use crate::sql::Table;

const ENTRY_CHARS: usize = 600;

/// Escapes C0 (except newline and tab), DEL and C1 controls as they are written.
#[derive(Default)]
pub struct Out(String);

impl Write for Out {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            match c {
                '\n' | '\t' => self.0.push(c),
                c if c.is_control() && (c as u32) < 0x80 => write!(self.0, "\\x{:02x}", c as u32)?,
                c if c.is_control() => write!(self.0, "\\u{:04x}", c as u32)?,
                c => self.0.push(c),
            }
        }
        Ok(())
    }
}

/// Escapes one string, for error messages.
pub fn safe(s: &str) -> String {
    let mut out = Out::default();
    let _ = out.write_str(s);
    out.0
}

fn time(ms: i64, format: &str) -> String {
    let z = Timestamp::from_millisecond(ms)
        .unwrap_or_default()
        .to_zoned_datetime(TimeZone::system());
    z.strftime(format).to_string()
}

fn minute(ms: i64) -> String {
    if ms == 0 {
        "(no time)".into()
    } else {
        time(ms, "%Y-%m-%d %H:%M")
    }
}

fn span(first: Option<i64>, last: Option<i64>) -> String {
    let (Some(a), Some(b)) = (first, last) else {
        return "(no time)".into();
    };
    let (from, to) = (minute(a), minute(b));
    if from == to {
        from
    } else if from[..10] == to[..10] {
        format!("{from}–{}", &to[11..])
    } else {
        format!("{from} → {to}")
    }
}

fn short(id: &str) -> &str {
    if id.starts_with("agent-") {
        id
    } else {
        id.get(..8).unwrap_or(id)
    }
}

fn tilde(path: &str) -> String {
    let home = std::env::home_dir().unwrap_or_default();
    match path.strip_prefix(&*home.to_string_lossy()) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') && home.as_os_str().len() > 1 => format!("~{rest}"),
        _ => path.into(),
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn label(kind: &str, tool: &str) -> String {
    if kind == "tool_use" {
        format!("[tool:{tool}]")
    } else {
        format!("[{kind}]")
    }
}

fn build(f: impl FnOnce(&mut Out) -> fmt::Result) -> String {
    let mut out = Out::default();
    f(&mut out).expect("writing to a string cannot fail");
    out.0
}

pub fn search(r: &SearchResult) -> String {
    build(|o| {
        if r.hits.is_empty() {
            return writeln!(o, "no matches");
        }
        for h in &r.hits {
            write!(
                o,
                "#{}  {}  {}  session {}  {}",
                h.id,
                minute(h.ts),
                label(&h.kind, &h.tool_name),
                short(&h.session_id),
                tilde(&h.project)
            )?;
            if !h.title.is_empty() {
                write!(o, "  — {}", one_line(&h.title))?;
            }
            writeln!(o, "\n    {}\n", one_line(&h.snippet))?;
        }
        if r.more {
            writeln!(o, "(more matches: raise the limit or narrow the search)")?;
        }
        Ok(())
    })
}

fn session(o: &mut Out, s: &Session) -> fmt::Result {
    let title = if s.title.is_empty() {
        "(untitled)".into()
    } else {
        one_line(&s.title)
    };
    writeln!(
        o,
        "{}  {}  {title}",
        short(&s.id),
        span(s.first_ts, s.last_ts)
    )?;
    write!(o, "    {}", tilde(&s.project))?;
    if !s.git_branch.is_empty() {
        write!(o, " @ {}", s.git_branch)?;
    }
    write!(
        o,
        "  ({} user, {} assistant, {} tool calls)",
        s.user_count, s.assistant_count, s.tool_count
    )?;
    if let Some(parent) = &s.parent_id {
        let kind = if s.agent_type.is_empty() {
            "subagent"
        } else {
            &s.agent_type
        };
        write!(o, "  [{kind} subagent of {}", short(parent))?;
        if let (Some(by), Some(entry)) = (&s.spawned_by, s.spawn_entry) {
            write!(o, ", spawned at #{entry}")?;
            if by != parent {
                write!(o, " by {}", short(by))?;
            }
        }
        write!(o, "]")?;
    }
    if !matches!(s.entrypoint.as_str(), "" | "cli") {
        write!(o, "  via {}", s.entrypoint)?;
    }
    writeln!(o)
}

pub fn sessions(r: &SessionsResult) -> String {
    build(|o| {
        if r.sessions.is_empty() {
            return writeln!(o, "no sessions");
        }
        for s in &r.sessions {
            session(o, s)?;
            writeln!(o)?;
        }
        if r.more {
            writeln!(o, "(more sessions: raise the limit or narrow the filters)")?;
        }
        Ok(())
    })
}

pub fn transcript(t: &Transcript, full: bool) -> String {
    build(|o| {
        session(o, &t.session)?;
        writeln!(o, "    id: {}", t.session.id)?;
        if !t.subagents.is_empty() {
            writeln!(o, "    subagents:")?;
            for s in &t.subagents {
                write!(o, "      {}", s.id)?;
                if !s.agent_type.is_empty() {
                    write!(o, " ({})", s.agent_type)?;
                }
                if !s.title.is_empty() {
                    write!(o, "  {}", one_line(&s.title))?;
                }
                if let Some(e) = s.spawn_entry {
                    write!(o, "  from #{e}")?;
                }
                writeln!(o)?;
            }
        }
        writeln!(o)?;
        for e in &t.entries {
            let mark = if t.center == Some(e.id) { "▶ " } else { "" };
            write!(
                o,
                "{mark}#{}  {}  {}",
                e.id,
                minute(e.ts),
                label(&e.kind, &e.tool_name)
            )?;
            if let Some(agent) = &e.subagent {
                write!(o, "  → subagent {agent}")?;
            }
            writeln!(o)?;
            // The label already names the tool.
            let mut text = e.text.as_str();
            if e.kind == "tool_use" {
                text = text
                    .strip_prefix(e.tool_name.as_str())
                    .unwrap_or(text)
                    .trim_start_matches('\n');
            }
            let text = if full {
                text.to_string()
            } else {
                cut(text, ENTRY_CHARS)
            };
            for line in text.lines() {
                writeln!(o, "    {line}")?;
            }
            writeln!(o)?;
        }
        if t.center.is_none() {
            let end = t.offset + t.entries.len();
            if t.entries.is_empty() {
                writeln!(
                    o,
                    "(no entries at offset {}; {} in total)",
                    t.offset, t.total
                )?;
            } else if end < t.total || t.offset > 0 {
                write!(o, "(entries {}–{end} of {}", t.offset + 1, t.total)?;
                if end < t.total {
                    write!(o, "; next: offset {end}")?;
                }
                writeln!(o, ")")?;
            }
        }
        Ok(())
    })
}

/// Tab-separated, with each row kept on one line.
pub fn table(t: &Table) -> String {
    let escape = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('\t', "\\t")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    };
    build(|o| {
        let header: Vec<_> = t.columns.iter().map(|c| escape(c)).collect();
        writeln!(o, "{}", header.join("\t"))?;
        for row in &t.rows {
            let cells: Vec<_> = row
                .iter()
                .map(|v| match v {
                    Value::Null => "NULL".into(),
                    Value::String(s) => escape(s),
                    v => v.to_string(),
                })
                .collect();
            writeln!(o, "{}", cells.join("\t"))?;
        }
        let n = t.rows.len();
        write!(o, "({n} row{}", if n == 1 { "" } else { "s" })?;
        writeln!(
            o,
            "{})",
            if t.truncated {
                ", truncated: more available"
            } else {
                ""
            }
        )
    })
}

pub fn stats(s: &Stats) -> String {
    build(|o| {
        writeln!(
            o,
            "{} files, {} changed, {} new entries",
            s.files, s.changed, s.new_entries
        )?;
        if s.malformed_lines > 0 {
            writeln!(o, "{} malformed lines skipped", s.malformed_lines)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_become_visible() {
        assert_eq!(
            safe("a\x1b]52;c;eA==\x07\r\n\tb\x7f\u{9b}2J é"),
            "a\\x1b]52;c;eA==\\x07\\x0d\n\tb\\x7f\\u009b2J é"
        );
    }

    #[test]
    fn table_rows_stay_on_one_line() {
        let t = Table {
            columns: vec!["a".into(), "b".into()],
            rows: vec![vec!["x\ty\n\\\r\x1b".into(), Value::Null]],
            truncated: true,
        };
        assert_eq!(
            table(&t),
            "a\tb\nx\\ty\\n\\\\\\r\\x1b\tNULL\n(1 row, truncated: more available)\n"
        );
    }

    #[test]
    fn spans() {
        let min = 60_000;
        // Midday UTC-ish times stay on one day in most zones; compare shapes only.
        let a = 1_767_268_800_000;
        assert!(span(Some(a), Some(a + min)).contains('–'));
        assert!(span(Some(a), Some(a + 3 * 24 * 60 * min)).contains(" → "));
        assert_eq!(span(None, None), "(no time)");
    }
}
