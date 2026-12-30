//! Turns transcript lines into index entries.

use std::sync::LazyLock;

use memchr::memmem::Finder;
use regex::bytes::Regex;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;

const MAX_TEXT_CHARS: usize = 8_000;

/// Raise this when the parser starts keeping something it used to skip: indexes
/// from an older version then read every transcript again.
pub const VERSION: i64 = 1;

/// User text starting with one of these was injected by the harness, not typed.
const INJECTED: [&str; 7] = [
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<local-command-caveat>",
    "Caveat: The messages below were generated",
    "[Request interrupted by user",
    "<system-reminder>",
    "<task-notification>",
];

#[derive(Debug, PartialEq)]
pub struct Entry {
    pub uuid: String,
    pub part: i64,
    pub ts: i64,
    pub kind: &'static str,
    pub tool_name: String,
    pub file_path: String,
    pub tool_use_id: String,
    pub text: String,
}

/// Everything one ingest pass learned from the new part of a file.
#[derive(Debug, Default)]
pub struct Parsed {
    pub entries: Vec<Entry>,
    pub cwd: String,
    pub entrypoint: String,
    pub git_branch: String,
    pub title: String,
    pub agent_name: String,
    pub custom_title: String,
    pub first_ts: Option<i64>,
    pub last_ts: Option<i64>,
    /// Lines that looked relevant but did not parse.
    pub malformed: usize,
    /// Relevant lines that did parse.
    pub records: usize,
    /// Last timestamp seen this pass, for records that lack one.
    seen_ts: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(rename = "type")]
    kind: String,
    uuid: Option<String>,
    timestamp: Option<String>,
    cwd: Option<String>,
    git_branch: Option<String>,
    entrypoint: Option<String>,
    is_meta: Option<bool>,
    is_compact_summary: Option<bool>,
    tool_use_result: Option<IgnoredAny>,
    message: Option<Message>,
    /// The text of a system record.
    content: Option<Value>,
    attachment: Option<Attachment>,
    ai_title: Option<String>,
    custom_title: Option<String>,
    agent_name: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    content: Value,
}

/// A message sent while Claude was working arrives as a `queued_command`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Attachment {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    prompt: Value,
    command_mode: Option<String>,
    is_meta: Option<bool>,
    #[serde(default)]
    origin: Value,
}

impl Attachment {
    /// Typed by the person, not sent by another agent or a background task.
    fn typed(&self) -> bool {
        let origin = self
            .origin
            .as_str()
            .unwrap_or_else(|| str_field(&self.origin, "kind"));
        self.is_meta != Some(true)
            && self.command_mode.as_deref() != Some("task-notification")
            && matches!(origin, "" | "human")
    }
}

/// Cheap test that skips most of a transcript's bytes without parsing them.
fn relevant(line: &[u8]) -> bool {
    static FINDERS: LazyLock<Vec<Finder<'static>>> = LazyLock::new(|| {
        [
            r#""type":"user""#,
            r#""type":"assistant""#,
            r#""type":"ai-title""#,
            r#""type":"custom-title""#,
            r#""type":"agent-name""#,
            r#""type":"system""#,
            r#""type":"queued_command""#,
        ]
        .iter()
        .map(|s| Finder::new(s.as_bytes()))
        .collect()
    });
    FINDERS.iter().any(|f| f.find(line).is_some())
}

/// JavaScript writes strings cut in the middle of an emoji as lone surrogate
/// escapes, and serde_json rejects those. Replace them (and any invalid UTF-8)
/// with U+FFFD so that one bad character doesn't lose the record.
fn repair(line: &[u8]) -> Vec<u8> {
    static ESCAPES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\\u[dD][89abAB][0-9a-fA-F]{2}\\u[dD][c-fC-F][0-9a-fA-F]{2}", // a valid pair
            r"|\\u[dD][89a-fA-F][0-9a-fA-F]{2}",                           // a lone half
            r"|\\[^u]", // so `\\ud800` is left alone
        ))
        .unwrap()
    });
    let fixed = ESCAPES.replace_all(line, |c: &regex::bytes::Captures| {
        if c[0].len() == 6 {
            br"\ufffd".to_vec()
        } else {
            c[0].to_vec()
        }
    });
    String::from_utf8_lossy(&fixed).into_owned().into_bytes()
}

fn truncate(s: &str) -> String {
    match s.char_indices().nth(MAX_TEXT_CHARS) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

fn set_first(slot: &mut String, v: Option<String>) {
    if slot.is_empty() {
        set_last(slot, v);
    }
}

fn set_last(slot: &mut String, v: Option<String>) {
    if let Some(v) = v.filter(|v| !v.is_empty()) {
        *slot = v;
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Text of a user record, or None if it is a tool result.
fn user_text(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            if blocks.iter().any(|b| str_field(b, "type") == "tool_result") {
                return None;
            }
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|b| str_field(b, "type") == "text")
                .map(|b| str_field(b, "text"))
                .collect();
            Some(texts.join("\n"))
        }
        _ => None,
    }
}

fn tool_text(name: &str, input: &Value) -> String {
    let mut text = name.to_string();
    if let Some(map) = input.as_object() {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for k in keys {
            text.push('\n');
            text.push_str(k);
            text.push_str(": ");
            match &map[k] {
                Value::String(s) => text.push_str(s),
                v => text.push_str(&v.to_string()),
            }
        }
    }
    text
}

impl Parsed {
    pub fn line(&mut self, line: &[u8], subagent: bool) {
        if !relevant(line) {
            return;
        }
        let rec = serde_json::from_slice::<Record>(line)
            .or_else(|_| serde_json::from_slice::<Record>(&repair(line)));
        match rec {
            Ok(rec) => self.record(rec, subagent),
            Err(_) => self.malformed += 1,
        }
    }

    fn record(&mut self, rec: Record, subagent: bool) {
        match rec.kind.as_str() {
            "ai-title" => set_last(&mut self.title, rec.ai_title),
            "custom-title" => set_last(&mut self.custom_title, rec.custom_title),
            "agent-name" => set_last(&mut self.agent_name, rec.agent_name),
            "user" | "assistant" => self.message(rec, subagent),
            "system" if matches!(&rec.content, Some(Value::String(s)) if !s.trim().is_empty()) => {
                self.message(rec, subagent)
            }
            "attachment"
                if rec
                    .attachment
                    .as_ref()
                    .is_some_and(|a| a.kind == "queued_command") =>
            {
                self.message(rec, subagent)
            }
            _ => return, // the marker was inside some other record
        }
        self.records += 1;
    }

    fn message(&mut self, rec: Record, subagent: bool) {
        let ts = rec
            .timestamp
            .as_deref()
            .and_then(|t| t.parse::<jiff::Timestamp>().ok());
        if let Some(ts) = ts.map(|t| t.as_millisecond()) {
            // Notes like the "while you were away" recap aren't activity.
            if rec.kind != "system" {
                self.first_ts = Some(self.first_ts.map_or(ts, |f| f.min(ts)));
                self.last_ts = Some(self.last_ts.map_or(ts, |l| l.max(ts)));
            }
            self.seen_ts = ts;
        }
        let ts = self.seen_ts;
        set_first(&mut self.cwd, rec.cwd);
        set_first(&mut self.entrypoint, rec.entrypoint);
        set_last(&mut self.git_branch, rec.git_branch);

        // Whether a person (or, for a subagent, its parent) wrote it.
        let mut typed = rec.is_meta != Some(true) && rec.is_compact_summary != Some(true);
        let content = match (rec.kind.as_str(), rec.attachment) {
            ("system", _) => {
                typed = false;
                rec.content.unwrap_or_default()
            }
            ("attachment", Some(a)) => {
                typed &= a.typed();
                a.prompt
            }
            _ => rec.message.map(|m| m.content).unwrap_or_default(),
        };
        let Some(uuid) = rec.uuid.filter(|u| !u.is_empty()) else {
            self.malformed += 1; // nothing to tell it apart by
            return;
        };
        let mut push =
            |part: usize, kind, tool_name: &str, file_path: &str, id: &str, text: &str| {
                self.entries.push(Entry {
                    uuid: uuid.clone(),
                    part: part as i64,
                    ts,
                    kind,
                    tool_name: tool_name.to_string(),
                    file_path: file_path.to_string(),
                    tool_use_id: id.to_string(),
                    text: truncate(text),
                });
            };

        if rec.kind != "assistant" {
            if rec.tool_use_result.is_some() {
                return;
            }
            let Some(text) = user_text(&content) else {
                return;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return;
            }
            let kind = if !typed || INJECTED.iter().any(|p| trimmed.starts_with(p)) {
                "system"
            } else if subagent {
                "prompt"
            } else {
                "user"
            };
            push(0, kind, "", "", "", &text);
            return;
        }

        // Assistant content is a block list; accept a bare string too.
        if let Value::String(s) = &content {
            if !s.trim().is_empty() {
                push(0, "assistant", "", "", "", s);
            }
            return;
        }
        for (part, block) in content.as_array().into_iter().flatten().enumerate() {
            match str_field(block, "type") {
                "text" => {
                    let text = str_field(block, "text");
                    if !text.trim().is_empty() {
                        push(part, "assistant", "", "", "", text);
                    }
                }
                "tool_use" => {
                    let name = str_field(block, "name");
                    let input = &block["input"];
                    let path = ["file_path", "notebook_path", "path"]
                        .iter()
                        .map(|k| str_field(input, k))
                        .find(|p| !p.is_empty())
                        .unwrap_or("");
                    push(
                        part,
                        "tool_use",
                        name,
                        path,
                        str_field(block, "id"),
                        &tool_text(name, input),
                    );
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(lines: &[Value], subagent: bool) -> Parsed {
        let mut p = Parsed::default();
        for l in lines {
            p.line(l.to_string().as_bytes(), subagent);
        }
        p
    }

    fn user(content: Value) -> Value {
        json!({"type":"user","uuid":"u","timestamp":"2026-01-02T03:04:05.678Z","message":{"content":content}})
    }

    #[test]
    fn user_records() {
        let p = parse(&[user(json!("hello"))], false);
        assert_eq!(
            (p.entries[0].kind, p.entries[0].text.as_str()),
            ("user", "hello")
        );
        assert_eq!(p.entries[0].ts % 1000, 678);
        let p = parse(
            &[user(
                json!([{"type":"text","text":"a"},{"type":"image"},{"type":"text","text":"b"}]),
            )],
            true,
        );
        assert_eq!(
            (p.entries[0].kind, p.entries[0].text.as_str()),
            ("prompt", "a\nb")
        );
    }

    fn kinds(p: &Parsed) -> Vec<&str> {
        p.entries.iter().map(|e| e.kind).collect()
    }

    #[test]
    fn harness_messages_are_system() {
        for prefix in INJECTED {
            let p = parse(&[user(json!(format!(" \n{prefix} x")))], false);
            assert_eq!(kinds(&p), ["system"], "{prefix}");
        }
        for key in ["isMeta", "isCompactSummary"] {
            let mut r = user(json!("x"));
            r[key] = json!(true);
            assert_eq!(kinds(&parse(&[r], true)), ["system"], "{key}");
        }
        let note = |content| json!({"type":"system","uuid":"s","timestamp":"2026-01-02T03:04:05Z","content":content});
        let p = parse(
            &[note(json!("while you were away")), note(Value::Null)],
            false,
        );
        assert_eq!(kinds(&p), ["system"]);
        assert_eq!(p.first_ts, None, "a note is not activity");
        assert_ne!(p.entries[0].ts, 0);
    }

    #[test]
    fn tool_results_are_skipped() {
        let mut r = user(json!("x"));
        r["toolUseResult"] = json!({"stdout": "x"});
        let blocks = user(json!([{"type":"text","text":"x"},{"type":"tool_result"}]));
        let p = parse(&[r, blocks], false);
        assert!(p.entries.is_empty());
        assert!(p.first_ts.is_some(), "they still count as activity");
    }

    #[test]
    fn messages_sent_while_claude_works() {
        let queued = |extra: Value| {
            let mut a =
                json!({"type":"queued_command","commandMode":"prompt","prompt":"rename it"});
            a.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"type":"attachment","uuid":"q","timestamp":"2026-01-02T03:04:05Z","attachment":a})
        };
        for (extra, want) in [
            (json!({}), "user"),
            (json!({"origin":{"kind":"human"},"humanTurn":true}), "user"),
            (
                json!({"prompt":[{"type":"text","text":"rename it"}]}),
                "user",
            ),
            (json!({"origin":{"kind":"peer"},"isMeta":true}), "system"),
            (json!({"origin":{"kind":"peer"}}), "system"),
            (json!({"commandMode":"task-notification"}), "system"),
        ] {
            let p = parse(&[queued(extra.clone())], false);
            assert_eq!(kinds(&p), [want], "{extra}");
            assert_eq!(p.entries[0].text, "rename it");
        }
        let other = json!({"type":"attachment","uuid":"q","attachment":{"type":"date","date":"\"type\":\"system\""}});
        assert!(parse(&[other], false).entries.is_empty());
    }

    #[test]
    fn assistant_blocks() {
        let p = parse(
            &[json!({"type":"assistant","uuid":"a","message":{"content":[
                {"type":"thinking","thinking":"hmm"},
                {"type":"text","text":"  "},
                {"type":"text","text":"ok"},
                {"type":"tool_use","id":"t1","name":"Edit","input":{"z":1,"file_path":"/f","a":{"k":[1,2]}}}]}})],
            false,
        );
        let got: Vec<_> = p
            .entries
            .iter()
            .map(|e| (e.part, e.kind, e.text.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (2, "assistant", "ok"),
                (3, "tool_use", "Edit\na: {\"k\":[1,2]}\nfile_path: /f\nz: 1")
            ]
        );
        assert_eq!(
            (
                p.entries[1].file_path.as_str(),
                p.entries[1].tool_use_id.as_str()
            ),
            ("/f", "t1")
        );
        assert_eq!(p.entries[0].ts, 0);
    }

    #[test]
    fn caps_text_by_characters() {
        let p = parse(&[user(json!("é".repeat(9_000)))], false);
        assert_eq!(p.entries[0].text.chars().count(), 8_000);
    }

    #[test]
    fn lone_surrogates_do_not_lose_the_record() {
        let line = br#"{"type":"user","uuid":"u","message":{"content":"cut \ud83d, ok \ud83d\ude00, path C:\\ud800"}}"#;
        let mut p = Parsed::default();
        p.line(line, false);
        assert_eq!(p.malformed, 0);
        assert_eq!(p.entries[0].text, "cut \u{fffd}, ok 😀, path C:\\ud800");
    }

    #[test]
    fn malformed_lines_are_counted() {
        let mut p = Parsed::default();
        p.line(br#"{"type":"user", nope"#, false);
        p.line(br#"{"type":"other"}"#, false);
        assert_eq!((p.malformed, p.records), (1, 0));
    }
}
