//! What the CLI and the MCP server share: refresh the index, then query it.

use std::path::{Path, PathBuf};

use anyhow::Result;
use jiff::ZonedDateTime;
use rusqlite::Connection;

use crate::ingest::{self, Stats};
use crate::query::{
    self, SearchOpts, SearchResult, SessionsOpts, SessionsResult, ShowOpts, Transcript,
};
use crate::sql::{Limits, ReadOnly, Table};
use crate::{render, store};

pub struct Service {
    conn: Connection,
    read_only: Option<ReadOnly>,
    db: PathBuf,
    root: PathBuf,
    refresh: bool,
}

impl Service {
    /// With `refresh` off, queries use the index as it is.
    pub fn open(db: &Path, root: &Path, refresh: bool) -> Result<Self> {
        store::check_location(db, root, std::env::home_dir().as_deref())?;
        Ok(Self {
            conn: store::open(db)?,
            read_only: None,
            db: db.to_path_buf(),
            root: root.to_path_buf(),
            refresh,
        })
    }

    pub fn index(&mut self, progress: impl FnMut(usize, usize)) -> Result<Stats> {
        let stats = ingest::run(&mut self.conn, &self.root, progress)?;
        for e in &stats.errors {
            eprintln!("warning: {}", render::safe(e));
        }
        Ok(stats)
    }

    fn fresh(&mut self) -> Result<&Connection> {
        if self.refresh {
            self.index(|_, _| {})?;
        }
        Ok(&self.conn)
    }

    pub fn search(&mut self, o: &SearchOpts) -> Result<SearchResult> {
        query::search(self.fresh()?, o, &ZonedDateTime::now())
    }

    pub fn sessions(&mut self, o: &SessionsOpts) -> Result<SessionsResult> {
        query::sessions(self.fresh()?, o, &ZonedDateTime::now())
    }

    pub fn show(&mut self, o: &ShowOpts) -> Result<Transcript> {
        query::show(self.fresh()?, o)
    }

    pub fn sql(&mut self, sql: &str, limits: &Limits) -> Result<Table> {
        self.fresh()?;
        if self.read_only.is_none() {
            self.read_only = Some(ReadOnly::open(&self.db)?);
        }
        self.read_only
            .as_mut()
            .expect("just opened")
            .query(sql, limits)
    }
}
