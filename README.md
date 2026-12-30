# chat

`ask-chat` searches your local Claude Code transcripts, from the command line or as an MCP server
that Claude can use itself.

## Why

Claude Code saves every session as JSONL under `~/.claude/projects`: what you asked, what it said,
each tool it ran, and what its subagents did. That is a useful record, but a hard one to read or
search, and Claude Code deletes old files. This is a small local tool for questions like:

- Which session was it where we fixed the deploy script?
- What has touched this file, and why?
- What did that subagent actually do?
- Which tools do my agents use most?

It copies prompts, replies and tool calls into its own SQLite index and picks up whatever is new
before each query, so there is nothing to keep running. The index keeps sessions after Claude Code
deletes their files.

**Privacy:** everything stays on your machine. Transcripts are only ever read, and the index, which
holds copies of their text, is readable only by you and can't be put under `~/.claude`. If you use
the MCP server, what its tools return goes to Claude like any other tool output.

## Install

You need [Rust](https://rustup.rs) (CI uses 1.98), a C compiler for the bundled SQLite, and `make`.

```sh
git clone https://github.com/markwatson/chat.git
cd chat
make install   # builds ask-chat and puts it in ~/.cargo/bin
```

The binary isn't called `chat` because macOS already has a `/usr/sbin/chat`.

## Use from the command line

```sh
ask-chat search deploy script             # all words, most relevant first
ask-chat search '"exact phrase" migrat*'  # single quotes keep the double quotes
ask-chat search -e '(?i)ANT-\d+' --newest
ask-chat search -t Bash,'mcp__*' -d 3d -p my-project
ask-chat search -f src/main.rs            # tool calls on a file
ask-chat sessions -m kafka -m timeout     # sessions mentioning both, in any message
ask-chat show 442200                      # a transcript, by id prefix
ask-chat show '#48213' -C 10              # the entries around a search result
ask-chat sql "SELECT tool_name, count(*) n FROM entries WHERE kind = 'tool_use' GROUP BY 1 ORDER BY n DESC"
ask-chat sql --schema
```

`--help` on any command lists the rest. All of them take `--json`.

`-d`/`--date` takes one of:

| | |
| --- | --- |
| A length | `3d` is the last 3 days. Also `12h`, `2w`, `6m` (months) |
| A period | `today`, `yesterday`, `2026`, `2026-01`, `2026-01-31` |
| A range | `2026-01-05..2026-01-10` includes both ends. `2026-01..` and `..yesterday` are open |

- Subagent transcripts are left out unless you pass `--subagents`, or pick a session with `--session`.
- `-k`/`--kind` picks `user`, `assistant`, `tool_use`, `prompt` (given to a subagent) or `system` (from
  the harness or another agent: notifications, summaries, command output).
- Tool output and thinking are not indexed.
- `index --rebuild` starts again from the files that still exist, so it forgets deleted sessions.

| Option | Environment | Default |
| --- | --- | --- |
| `--db` | `ASK_CHAT_DB` | `~/.local/share/ask-chat/index.db` |
| `--root` | `ASK_CHAT_ROOT` | `~/.claude/projects` |

## Use from Claude (MCP)

```sh
make mcp       # registers the installed binary with Claude Code, for all projects
```

Start a new session and check that `/mcp` lists `ask-chat`. Then ask things like "what did we decide
about the deploy script last week?" For another MCP client, the command is `ask-chat serve`, over stdio.

| Tool | |
| --- | --- |
| `search` | Find prompts, replies and tool calls by text, regex or filters |
| `sessions` | List sessions with title, project, branch and message counts |
| `show` | Read a transcript, or the entries around one search result |
| `query` | Run read-only SQL over the index |

To remove it: `claude mcp remove --scope user ask-chat`.

## Build and contribute

```sh
make build     # target/release/ask-chat
make check     # formatting, clippy and tests: run this before sending a change
make           # list the other targets
```

Issues and pull requests are welcome. CI runs `make lint` and `make test` on every pull request. The
tests use synthetic transcripts in a temp directory, so they never touch your own. Please add one
for any change in behavior, and don't paste real transcripts into issues or fixtures.

### Code layout

| File | |
| --- | --- |
| `parse.rs`, `ingest.rs` | Transcript lines to entries; incremental, add-only file reading |
| `store.rs` | Schema, connections, and the schema description shown to users and models |
| `query.rs`, `fts.rs`, `when.rs` | Search, sessions, show; query and date syntax |
| `sql.rs` | Read-only SQL: read-only connection, authorizer allowlist, limits |
| `render.rs` | Text output, with terminal control characters escaped |
| `service.rs`, `main.rs`, `mcp.rs` | Shared layer, CLI, MCP server |

## License

[MIT](LICENSE)
