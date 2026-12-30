//! End-to-end tests: the real binary over synthetic transcripts in a temp dir.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

const ROOT: &str = "11111111-aaaa";
const OTHER: &str = "11112222-bbbb";

struct World {
    dir: tempfile::TempDir,
}

fn record(kind: &str, uuid: &str, time: &str, content: Value) -> Value {
    json!({"type": kind, "uuid": uuid, "timestamp": time, "cwd": "/work/alpha", "gitBranch": "main",
           "entrypoint": "cli", "message": {"role": kind, "content": content}})
}

fn spawn_call(uuid: &str, id: &str) -> Value {
    record(
        "assistant",
        uuid,
        "2026-01-02T12:02:00Z",
        json!([{"type":"tool_use","id":id,"name":"Agent","input":{"prompt":"go"}}]),
    )
}

impl World {
    fn new() -> Self {
        let w = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        w.append(ROOT, &[
            record("user", "u1", "2026-01-02T12:00:00Z", json!("please fix the deployed script")),
            record("assistant", "u2", "2026-01-02T12:01:00Z", json!([
                {"type":"text","text":"Looking at it."},
                {"type":"tool_use","id":"t-edit","name":"Edit","input":{"file_path":"/work/alpha/deploy.sh","old_string":"a"}}])),
            spawn_call("u3", "t-fork"),
            spawn_call("u4", "t-explore"),
            json!({"type":"ai-title","aiTitle":"Deploy fix"}),
        ]);
        let mut other = record(
            "user",
            "u1",
            "2026-02-03T12:00:00Z",
            json!("unrelated kittens"),
        );
        other["cwd"] = json!("/work/beta");
        other["entrypoint"] = json!("sdk-cli");
        w.append(OTHER, &[other]);

        // The fork's transcript repeats the call that spawned it, and spawns a nested agent.
        w.agent(
            "agent-f0",
            "t-fork",
            "fork",
            &[spawn_call("f1", "t-fork"), spawn_call("f2", "t-nested")],
        );
        w.agent(
            "agent-e0",
            "t-explore",
            "Explore",
            &[record(
                "user",
                "e1",
                "2026-01-02T12:03:00Z",
                json!("explore the kraken module"),
            )],
        );
        w.agent(
            "agent-n0",
            "t-nested",
            "Explore",
            &[record(
                "user",
                "n1",
                "2026-01-02T12:04:00Z",
                json!("nested work"),
            )],
        );
        w
    }

    fn file(&self, session: &str) -> PathBuf {
        self.dir
            .path()
            .join(format!("projects/-work-alpha/{session}.jsonl"))
    }

    fn write(&self, path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    fn append(&self, session: &str, records: &[Value]) {
        let text: String = records.iter().map(|r| format!("{r}\n")).collect();
        self.write(self.file(session), &text);
    }

    fn agent(&self, id: &str, call: &str, kind: &str, records: &[Value]) {
        let name = format!("{ROOT}/subagents/{id}");
        let meta =
            json!({"agentType": kind, "description": format!("{kind} task"), "toolUseId": call});
        self.write(
            self.file(&name).with_extension("meta.json"),
            &meta.to_string(),
        );
        self.append(&name, records);
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_ask-chat"));
        c.args(args)
            .env("ASK_CHAT_DB", self.dir.path().join("index/i.db"))
            .env("ASK_CHAT_ROOT", self.dir.path().join("projects"))
            .env("HOME", self.dir.path())
            .env("TZ", "UTC");
        c
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.output(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn err(&self, args: &[&str]) -> String {
        let out = self.output(args);
        assert!(
            !out.status.success(),
            "{args:?} should fail: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8(out.stderr).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(&[args, &["--json"]].concat())).unwrap()
    }

    fn count(&self, args: &[&str]) -> usize {
        self.json(&[&["search"], args].concat())["hits"]
            .as_array()
            .unwrap()
            .len()
    }

    fn session_ids(&self, args: &[&str]) -> Vec<String> {
        self.json(&[&["sessions"], args].concat())["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap().to_string())
            .collect()
    }
}

#[test]
fn ingest_is_incremental_and_never_loses_history() {
    let w = World::new();
    assert_eq!(w.json(&["index"])["new_entries"], 10);
    let again = w.json(&["index"]);
    assert_eq!(
        (&again["changed"], &again["new_entries"]),
        (&json!(0), &json!(0))
    );

    // A half-written line waits until it is finished.
    let line = record("user", "u9", "2026-01-02T13:00:00Z", json!("walrus")).to_string();
    let (a, b) = line.split_at(line.len() / 2);
    w.write(w.file(ROOT), a);
    assert_eq!(w.count(&["walrus"]), 0);
    w.write(w.file(ROOT), &format!("{b}\n"));
    assert_eq!(w.count(&["walrus"]), 1);

    // A rewritten, shorter file only adds.
    fs::write(w.file(ROOT), "").unwrap();
    w.append(
        ROOT,
        &[record(
            "user",
            "u10",
            "2026-01-02T14:00:00Z",
            json!("narwhal"),
        )],
    );
    assert_eq!((w.count(&["narwhal"]), w.count(&["walrus"])), (1, 1));

    // So does a deleted one.
    fs::remove_file(w.file(ROOT)).unwrap();
    assert_eq!(w.count(&["walrus"]), 1);
    // Only a rebuild forgets.
    w.ok(&["index", "--rebuild"]);
    assert_eq!((w.count(&["walrus"]), w.count(&["kittens"])), (0, 1));
}

/// An index from an older parser picks up what that one skipped, in order,
/// without losing deleted transcripts.
#[test]
fn outdated_index_is_reread() {
    let w = World::new();
    let queued = json!({"type":"attachment","uuid":"q1","timestamp":"2026-01-02T12:01:30Z",
        "attachment":{"type":"queued_command","commandMode":"prompt","origin":{"kind":"human"},"prompt":"walrus instead"}});
    let text = fs::read_to_string(w.file(ROOT)).unwrap();
    let (first, rest) = text.split_at(text.match_indices('\n').nth(1).unwrap().0 + 1);
    fs::write(w.file(ROOT), format!("{first}{queued}\n{rest}")).unwrap();
    w.ok(&["index"]);

    // Make it look like the older parser's work.
    let db = rusqlite::Connection::open(w.dir.path().join("index/i.db")).unwrap();
    db.execute_batch("DELETE FROM entries WHERE uuid = 'q1'; PRAGMA user_version = 0;")
        .unwrap();
    fs::remove_file(w.file(OTHER)).unwrap();

    let hit = &w.json(&["search", "walrus", "-k", "user"])["hits"][0];
    assert_eq!(w.count(&["kittens"]), 1);
    let entries = w.json(&["show", ROOT])["entries"].clone();
    assert_eq!(entries[3]["id"], hit["id"], "shown where it was sent");
    let around = w.json(&["show", &format!("#{}", hit["id"]), "-C", "1"]);
    let ids: Vec<_> = (0..3).map(|i| &around["entries"][i]["id"]).collect();
    assert_eq!(
        ids,
        [&entries[2]["id"], &entries[3]["id"], &entries[4]["id"]]
    );
}

#[test]
fn agent_name_never_replaces_a_title() {
    let w = World::new();
    w.ok(&["index"]);
    w.append(ROOT, &[json!({"type":"agent-name","agentName":"nope"})]);
    w.append(
        OTHER,
        &[json!({"type":"agent-name","agentName":"filled in"})],
    );
    assert_eq!(
        w.ok(&[
            "sql",
            "SELECT title FROM sessions WHERE parent_id IS NULL ORDER BY id"
        ]),
        "title\nDeploy fix\nfilled in\n(2 rows)\n"
    );
    w.append(ROOT, &[json!({"type":"custom-title","customTitle":"Mine"})]);
    assert!(w.ok(&["sessions"]).contains("Mine"));
}

#[test]
fn search_filters() {
    let w = World::new();
    assert_eq!(
        w.count(&["deploy"]),
        2,
        "stemming finds deployed, the path has deploy.sh"
    );
    for (args, want) in [
        (&["deploy", "-k", "human"][..], 1),
        (&["-e", "^please f.x"], 1),
        (&["-t", "ed*,Bash"], 1),
        (&["-f", "deploy.sh"], 1),
        (&["-p", "beta"], 1),
        (&["-s", "11112"], 1),
        (&["kraken"], 0),
        (&["kraken", "--subagents"], 1),
        (&["-s", "agent-e0"], 1),
        (&["--date", "2026-02"], 1),
        (&["-d", "2026-01-03.."], 1),
        (&["--date", "..2026-01-02"], 5),
        (&["-s", ROOT], 9),
        (&["kraken", "-s", "11111"], 1),
        (&["--exclude-entrypoints", "sdk-cli"], 5),
        (&["kittens", "OR", "deployed"], 3),
    ] {
        assert_eq!(w.count(args), want, "{args:?}");
    }
    assert_eq!(w.json(&["search", "-n", "1"])["more"], true);
    for (args, want) in [
        (&["search", "-k", "usr"][..], "unknown kind"),
        (&["search", "--date", "yestreday"], "invalid date"),
        (
            &["search", "--exclude-entrypoints", "sdk"],
            "unknown entrypoint",
        ),
        (&["search", "-e", "("], "invalid regex"),
        (&["search", "x", "NOT"], "bad search query"),
    ] {
        assert!(w.err(args).contains(want), "{args:?}");
    }
}

#[test]
fn session_filters() {
    let w = World::new();
    assert_eq!(w.session_ids(&[]), [OTHER, ROOT]);
    // Terms may match in different messages.
    assert_eq!(w.session_ids(&["-m", "please", "-m", "looking"]), [ROOT]);
    assert!(w.session_ids(&["-m", "please looking"]).is_empty());
    // Tool and file must match in the same entry.
    assert_eq!(w.session_ids(&["-t", "Edit", "-f", "deploy.sh"]), [ROOT]);
    assert!(
        w.session_ids(&["-t", "Agent", "-f", "deploy.sh"])
            .is_empty()
    );
    assert_eq!(w.session_ids(&["--date", "2026-01-02"]), [ROOT]);
    assert_eq!(w.session_ids(&["--subagents"]).len(), 5);
    assert_eq!(w.session_ids(&["-s", ROOT]).len(), 4);
}

#[test]
fn subagent_links() {
    let w = World::new();
    let t = w.json(&["show", ROOT]);
    let link = |t: &Value, i: usize| t["entries"][i]["subagent"].clone();
    assert_eq!(
        (link(&t, 3), link(&t, 4)),
        (json!("agent-f0"), json!("agent-e0"))
    );
    assert_eq!(t["subagents"].as_array().unwrap().len(), 3);

    let fork = w.json(&["show", "agent-f0"]);
    assert_eq!(fork["session"]["spawned_by"], ROOT);
    assert_eq!(fork["session"]["spawn_entry"], t["entries"][3]["id"]);
    assert_eq!(
        (link(&fork, 0), link(&fork, 1)),
        (Value::Null, json!("agent-n0"))
    );
    let nested = w.json(&["show", "agent-n0"]);
    assert_eq!(
        (
            &nested["session"]["spawned_by"],
            &nested["session"]["parent_id"]
        ),
        (&json!("agent-f0"), &json!(ROOT))
    );
}

#[test]
fn show_windows_and_pages() {
    let w = World::new();
    let ids: Vec<i64> = w.json(&["show", ROOT])["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    let center = format!("#{}", ids[2]);
    let got = |args: &[&str]| -> Vec<i64> {
        w.json(args)["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_i64().unwrap())
            .collect()
    };
    assert_eq!(got(&["show", &center, "-C", "1"]), ids[1..4]);
    assert_eq!(
        got(&["show", &center, "-k", "user"]),
        [ids[0], ids[2]],
        "the centre is always shown"
    );
    assert_eq!(got(&["show", ROOT, "--offset", "1", "-n", "2"]), ids[1..3]);
    assert!(w.ok(&["show", &center]).contains(&format!("▶ {center}")));
    let e = w.err(&["show", "1111"]);
    assert!(e.contains(ROOT) && e.contains(OTHER), "{e}");
    assert!(w.err(&["show", "zzz"]).contains("no session"));
}

#[test]
fn hostile_text_is_escaped() {
    let w = World::new();
    w.append(
        OTHER,
        &[record(
            "user",
            "x",
            "2026-02-03T12:01:00Z",
            json!("zebra \u{1b}]0;pwned\u{7}\rgone"),
        )],
    );
    for args in [
        &["search", "zebra"][..],
        &["show", OTHER],
        &["sql", "SELECT text FROM entries"],
    ] {
        let out = w.ok(args);
        assert!(
            !out.contains(['\u{1b}', '\u{7}', '\r']) && out.contains("\\x1b]0;pwned"),
            "{args:?}"
        );
    }
}

#[test]
fn refuses_to_write_among_transcripts() {
    let w = World::new();
    let target = w.file(ROOT);
    let before = fs::read(&target).unwrap();
    for args in [&["index", "--rebuild"][..], &["sessions"]] {
        let out = w
            .command(args)
            .env("ASK_CHAT_DB", &target)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert_eq!(fs::read(&target).unwrap(), before);
    }
}

#[test]
fn mcp_server() {
    let w = World::new();
    let mut child = w
        .command(&["serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut id = 0;
    let mut call = |method: &str, params: Value| -> Value {
        id += 1;
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        if method == "initialize" {
            let reply = lines.next().unwrap().unwrap();
            writeln!(
                stdin,
                "{}",
                json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .unwrap();
            return serde_json::from_str(&reply).unwrap();
        }
        serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap()
    };
    let init = call(
        "initialize",
        json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "ask-chat");

    let tools = call("tools/list", json!({}));
    let tools = tools["result"]["tools"].as_array().unwrap();
    let mut names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["query", "search", "sessions", "show"]);
    for t in tools {
        assert_eq!(
            t["inputSchema"]["additionalProperties"], false,
            "{}",
            t["name"]
        );
    }
    let search = tools.iter().find(|t| t["name"] == "search").unwrap();
    assert!(
        search["inputSchema"]["properties"]["limit"]
            .to_string()
            .contains("anyOf")
    );

    let mut tool =
        |name: &str, args: Value| call("tools/call", json!({"name":name,"arguments":args}));
    let text = |r: &Value| {
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };

    for args in [
        json!({"query":"deployed","limit":5,"kind":"user"}),
        json!({"query":"deployed","limit":"5","kind":["user"]}),
    ] {
        assert!(text(&tool("search", args)).contains("**deployed**"));
    }
    assert!(text(&tool("sessions", json!({"match":["please","looking"]}))).contains("Deploy fix"));
    assert!(
        text(&tool("show", json!({"session":ROOT,"limit":2})))
            .contains("entries 1–2 of 5; next: offset 2")
    );
    assert!(text(&tool("show", json!({"around":"1"}))).contains("▶ #1"));
    assert!(
        text(&tool(
            "query",
            json!({"sql":"SELECT count(*) n FROM sessions"})
        ))
        .contains("n\n5\n")
    );

    let denied = tool("query", json!({"sql":"DELETE FROM entries"}));
    assert_eq!(denied["result"]["isError"], true);
    assert!(text(&denied).contains("queries are read-only"));
    // A misspelt option is an error, never ignored.
    let unknown = tool("search", json!({"query":"x","projct":"y"}));
    assert!(unknown.to_string().contains("projct"), "{unknown}");
    assert!(unknown.get("error").is_some() || unknown["result"]["isError"] == true);

    drop(stdin);
    assert!(child.wait().unwrap().success());
}
