//! ask-chat: search and analyze local Claude Code transcripts.

mod fts;
mod ingest;
mod mcp;
mod parse;
mod query;
mod render;
mod service;
mod sql;
mod store;
mod when;

use std::io::{ErrorKind, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;

use query::{Filters, SearchOpts, SessionsOpts, ShowOpts};
use service::Service;

/// Search and analyze local Claude Code transcripts.
///
/// Copies ~/.claude/projects into its own index (transcripts are only ever read)
/// and refreshes it before each query.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(flatten)]
    global: Global,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Global {
    /// Index file [default: ~/.local/share/ask-chat/index.db]
    #[arg(long, global = true, env = "ASK_CHAT_DB", value_name = "FILE")]
    db: Option<PathBuf>,
    /// Transcripts directory [default: ~/.claude/projects]
    #[arg(long, global = true, env = "ASK_CHAT_ROOT", value_name = "DIR")]
    root: Option<PathBuf>,
    /// Query the index as it is, without refreshing it first
    #[arg(long, global = true)]
    no_index: bool,
    /// Print JSON
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Search prompts, replies and tool calls
    Search {
        /// Words and "quoted phrases", all required; word* for prefixes, OR and NOT as operators.
        /// Without a query, lists the newest entries that pass the filters
        query: Vec<String>,
        /// Treat the query as a regular expression
        #[arg(short = 'e', long)]
        regex: bool,
        /// Pass the query to SQLite FTS5 unchanged
        #[arg(long, conflicts_with = "regex")]
        raw: bool,
        /// Newest first instead of most relevant first
        #[arg(long)]
        newest: bool,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        #[command(flatten)]
        filters: Filters,
    },
    /// List sessions, most recently active first
    Sessions {
        /// Search terms the session must contain; repeat for terms in different messages
        #[arg(short = 'm', long = "match", value_name = "TERMS")]
        matches: Vec<String>,
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
        #[command(flatten)]
        filters: Filters,
    },
    /// Show a transcript, or the entries around one entry
    Show {
        /// Session id, unique prefix, or '#id' of an entry
        #[arg(required_unless_present = "around")]
        target: Option<String>,
        /// Centre on this entry id
        #[arg(short = 'a', long, value_name = "ID", value_parser = |s: &str| query::parse_entry_id(s).map_err(|e| e.to_string()))]
        around: Option<i64>,
        /// Entries before and after the centred one
        #[arg(short = 'C', long, default_value_t = query::DEFAULT_CONTEXT)]
        context: usize,
        /// Entry kinds: user, assistant, tool_use, prompt, system; comma-separated
        #[arg(short = 'k', long, value_name = "KINDS")]
        kind: Vec<String>,
        /// Entries to skip
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Most entries to show; 0 for all
        #[arg(short = 'n', long, default_value_t = 0)]
        limit: usize,
        /// Don't shorten long entries
        #[arg(long)]
        full: bool,
    },
    /// Run a read-only SQL query over the index
    Sql {
        /// The query, or - to read it from stdin
        #[arg(required_unless_present = "schema")]
        query: Option<String>,
        /// Describe the tables instead
        #[arg(long)]
        schema: bool,
        /// At most 5000
        #[arg(long, default_value_t = sql::DEFAULT_ROWS)]
        max_rows: usize,
        /// Characters per text cell; -1 for no limit
        #[arg(long, default_value_t = sql::DEFAULT_CELL, allow_negative_numbers = true)]
        max_cell: i64,
        /// Seconds
        #[arg(long, default_value_t = sql::DEFAULT_TIMEOUT.as_secs_f64())]
        timeout: f64,
    },
    /// Refresh the index
    Index {
        /// Delete the index and start again. Loses sessions whose transcripts no longer exist
        #[arg(long)]
        rebuild: bool,
    },
    /// Run as an MCP server on stdio
    Serve,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        // e.g. piped into head
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {}", render::safe(&format!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

fn print<T: Serialize>(json: bool, value: &T, text: impl FnOnce(&T) -> String) -> Result<()> {
    let mut out = if json {
        serde_json::to_string_pretty(value)? + "\n"
    } else {
        text(value)
    };
    if out.is_empty() {
        out.push('\n');
    }
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(out.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let Global {
        db,
        root,
        no_index,
        json,
    } = cli.global;
    let under_home = |rel: &str| {
        std::env::home_dir()
            .map(|h| h.join(rel))
            .context("no home directory: set --db and --root")
    };
    let db = db.map_or_else(|| under_home(".local/share/ask-chat/index.db"), Ok)?;
    let root = root.map_or_else(|| under_home(".claude/projects"), Ok)?;
    let open = || Service::open(&db, &root, !no_index);

    match cli.command {
        Command::Search {
            query,
            regex,
            raw,
            newest,
            limit,
            filters,
        } => {
            let query = query.join(" ");
            let r = open()?.search(&SearchOpts {
                query,
                regex,
                raw,
                newest,
                limit,
                filters,
            })?;
            print(json, &r, render::search)
        }
        Command::Sessions {
            matches,
            limit,
            filters,
        } => {
            let r = open()?.sessions(&SessionsOpts {
                matches,
                limit,
                filters,
            })?;
            print(json, &r, render::sessions)
        }
        Command::Show {
            target,
            around,
            context,
            kind,
            offset,
            limit,
            full,
        } => {
            let target = target.unwrap_or_default();
            let r = open()?.show(&ShowOpts {
                target,
                around,
                context,
                kind,
                offset,
                limit,
            })?;
            print(json, &r, |t| render::transcript(t, full))
        }
        Command::Sql { schema: true, .. } => print(json, &store::SCHEMA_DOC, |s| s.to_string()),
        Command::Sql {
            query,
            max_rows,
            max_cell,
            timeout,
            ..
        } => {
            let mut query = query.unwrap_or_default();
            if query == "-" {
                query.clear();
                std::io::stdin()
                    .read_to_string(&mut query)
                    .context("reading stdin")?;
            }
            let timeout = Duration::try_from_secs_f64(timeout).context("invalid timeout")?;
            let r = open()?.sql(
                &query,
                &sql::Limits {
                    max_rows,
                    max_cell,
                    timeout,
                },
            )?;
            print(json, &r, render::table)
        }
        Command::Index { rebuild } => {
            if no_index {
                bail!("--no-index makes no sense with index");
            }
            if rebuild {
                store::check_location(&db, &root, std::env::home_dir().as_deref())?;
                store::delete(&db)?;
            }
            let tty = std::io::stderr().is_terminal();
            let r = open()?.index(|done, total| {
                if tty && (done % 25 == 0 || done == total) {
                    eprint!(
                        "\r{done}/{total} files{}",
                        if done == total { "\n" } else { "" }
                    );
                }
            })?;
            print(json, &r, render::stats)
        }
        Command::Serve => mcp::serve(open()?),
    }
}
