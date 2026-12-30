# chat

`ask-chat` searches your local Claude Code transcripts, from the command line or as an MCP server
that Claude can use itself.

It copies the prompts, replies and tool calls in `~/.claude/projects` into its own SQLite index and
picks up whatever is new before each query. It only ever reads the transcripts, and refuses to put
its index anywhere under `~/.claude`. The index keeps sessions after Claude Code deletes their files.

## Install

```sh
make install
make mcp      # optional: let Claude search too
```

## Use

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
- Tool output and thinking are not indexed.
- `index --rebuild` starts again from the files that still exist, so it forgets deleted sessions.

| Option | Environment | Default |
| --- | --- | --- |
| `--db` | `ASK_CHAT_DB` | `~/.local/share/ask-chat/index.db` |
| `--root` | `ASK_CHAT_ROOT` | `~/.claude/projects` |

## Code

| File | |
| --- | --- |
| `parse.rs`, `ingest.rs` | Transcript lines to entries; incremental, add-only file reading |
| `store.rs` | Schema, connections, and the schema description shown to users and models |
| `query.rs`, `fts.rs`, `when.rs` | Search, sessions, show; query and date syntax |
| `sql.rs` | Read-only SQL: read-only connection, authorizer allowlist, limits |
| `render.rs` | Text output, with terminal control characters escaped |
| `service.rs`, `main.rs`, `mcp.rs` | Shared layer, CLI, MCP server |

`make check` lints and runs the tests, which use synthetic transcripts in a temp directory. `make` lists
the other targets.
