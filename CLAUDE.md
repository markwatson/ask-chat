# Rules for agents

See README.md for what this is, how to use it and the code layout.

## Working here

- Run `make check` before calling a change done. CI runs the same targets.
- `~/.claude` is the user's real data. Read it if you need to; never write, move or delete anything in it.
- When trying the binary by hand, pass `--db target/dev.db` so you don't touch the user's real index
  in `~/.local/share/ask-chat`. Delete it afterwards: it holds transcript text.
- Never put real transcript text in tests, fixtures, commits or docs. Tests build synthetic
  transcripts in a temp directory (`World` in `tests/cli.rs`).
- Don't run `make install`, `make uninstall` or `make mcp` unless asked: they change the user's machine.
- If you change a CLI option, change the matching MCP input in `src/mcp.rs` and the README too.
- CI pins its Rust version in `.github/workflows/check.yml`.

## Behavior to preserve

Each of these looks like something to simplify, and isn't.

Ingest
- Only `index --rebuild` may drop indexed history. A shrunk or rewritten transcript is re-read with
  `INSERT OR IGNORE`, never a delete first.
- Stop at a last line with no newline. It is still being written, and moving the offset past it
  loses the record.
- Entries are unique by `(session_id, uuid, part)`. `uuid` alone repeats across resumed sessions and
  across the blocks of one message.
- Lone surrogate escapes (`\ud83d`) occur in real transcripts and serde_json rejects them;
  `parse::repair` keeps those records.
- The transcript format is internal to Claude Code and changes. Every kind of message should be
  indexed: `user` only for what a person typed, `system` for the rest. When the parser starts keeping
  something new, raise `parse::VERSION` so existing indexes re-read their transcripts.
- Order a transcript by `ts, id`, not `id`: re-reading gives older messages newer ids.

Queries
- A subagent's spawn link must exclude the subagent itself: a fork's transcript repeats the call
  that spawned it.
- Unknown kinds, dates, entrypoints and MCP keys are errors. A typo that is silently ignored gives a
  wrong answer that looks right.
- When a limit cuts results short, the output says so.

Safety
- User SQL runs only through `sql::ReadOnly`. Its authorizer is an allowlist: extend it one item at a
  time, with a test. CTE reads report an empty database name, and FTS5 itself needs
  `PRAGMA data_version`.
- Transcript text is untrusted. Text output goes through `render::Out`, which escapes terminal
  control characters; don't print it directly.
- The index is created owner-only, and `store::check_location` keeps it out of `~/.claude`.

Schema
- There are no migrations. Adding a column to an existing table needs one, because `CREATE TABLE IF
  NOT EXISTS` won't change existing indexes and a rebuild loses history. Document new columns in
  `SCHEMA_DOC`; a test checks.
