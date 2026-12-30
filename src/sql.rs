//! Arbitrary read-only SQL. Safety comes from containment (a read-only
//! connection plus an authorizer allowlist), not from inspecting the query.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode};
use serde::Serialize;
use serde_json::Value;

use crate::store;

pub const DEFAULT_ROWS: usize = 200;
pub const MAX_ROWS: usize = 5_000;
pub const DEFAULT_CELL: i64 = 300;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

pub struct Limits {
    pub max_rows: usize,
    /// Characters per text cell; negative for no limit.
    pub max_cell: i64,
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_rows: DEFAULT_ROWS,
            max_cell: DEFAULT_CELL,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    /// More rows were available.
    pub truncated: bool,
}

fn authorize(ctx: AuthContext<'_>) -> Authorization {
    let ok = match ctx.action {
        AuthAction::Select | AuthAction::Recursive => true,
        // CTEs report an empty database name.
        AuthAction::Read { .. } => matches!(ctx.database_name, None | Some("" | "main")),
        AuthAction::Function { function_name } => {
            !function_name.eq_ignore_ascii_case("load_extension")
        }
        AuthAction::Pragma { pragma_name, .. } => [
            "table_info",
            "table_xinfo",
            "table_list",
            "index_list",
            "index_info",
            "index_xinfo",
            "foreign_key_list",
            "data_version", // read by FTS5 itself on every full-text query
        ]
        .iter()
        .any(|p| pragma_name.eq_ignore_ascii_case(p)),
        _ => false,
    };
    if ok {
        Authorization::Allow
    } else {
        Authorization::Deny
    }
}

/// The only way to get a connection for user SQL, so none can lack the authorizer.
pub struct ReadOnly(Connection);

impl ReadOnly {
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = store::open_read_only(path)?;
        conn.authorizer(Some(authorize))?;
        Ok(Self(conn))
    }

    pub fn query(&mut self, sql: &str, limits: &Limits) -> Result<Table> {
        if !(1..=MAX_ROWS).contains(&limits.max_rows) {
            bail!("max rows must be between 1 and {MAX_ROWS}");
        }
        if sql.trim().is_empty() {
            bail!("empty query");
        }
        let start = Instant::now();
        let timeout = limits.timeout;
        self.0
            .progress_handler(1_000, Some(move || start.elapsed() > timeout))?;
        let result = self.run(sql, limits);
        self.0.progress_handler(0, None::<fn() -> bool>)?;
        result.map_err(|e| match e.sqlite_error_code() {
            Some(ErrorCode::OperationInterrupted) => {
                anyhow!("query timed out after {}s", timeout.as_secs_f64())
            }
            Some(ErrorCode::AuthorizationForStatementDenied) => {
                anyhow!("{e} (queries are read-only: SELECT over the main database only)")
            }
            _ => e.into(),
        })
    }

    fn run(&self, sql: &str, limits: &Limits) -> rusqlite::Result<Table> {
        let mut stmt = self.0.prepare(sql)?;
        let columns: Vec<String> = stmt.column_names().map(|c| c.to_string()).collect();
        let mut table = Table {
            rows: Vec::new(),
            truncated: false,
            columns,
        };
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if table.rows.len() == limits.max_rows {
                table.truncated = true;
                break;
            }
            let cells = (0..table.columns.len())
                .map(|i| Ok(cell(row.get_ref(i)?, limits.max_cell)))
                .collect::<rusqlite::Result<_>>()?;
            table.rows.push(cells);
        }
        Ok(table)
    }
}

fn cell(v: ValueRef<'_>, max: i64) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => i.into(),
        ValueRef::Real(f) => f.into(),
        ValueRef::Text(t) => {
            let s = String::from_utf8_lossy(t);
            let cut = usize::try_from(max)
                .ok()
                .and_then(|n| s.char_indices().nth(n));
            match cut {
                Some((i, _)) => format!("{}…", &s[..i]).into(),
                None => s.into(),
            }
        }
        ValueRef::Blob(b) => format!("<{} byte blob>", b.len()).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, ReadOnly) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("i.db");
        let conn = store::open(&path).unwrap();
        conn.execute_batch(
            "INSERT INTO sessions (id, source_path) VALUES ('s', '/x');
             INSERT INTO entries (session_id, uuid, part, ts, kind, text)
             VALUES ('s','u1',0,1,'user','deploy the service'), ('s','u2',0,2,'user','second');",
        )
        .unwrap();
        (dir, ReadOnly::open(&path).unwrap())
    }

    #[test]
    fn allows_reads() {
        let (_d, mut ro) = setup();
        for (sql, want) in [
            ("SELECT count(*) FROM entries", "2"),
            (
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<5) SELECT sum(i) FROM n",
                "15",
            ),
            (
                "WITH c AS (SELECT text t FROM entries) SELECT count(t) FROM c",
                "2",
            ),
            (
                "SELECT e.id FROM entries_fts JOIN entries e ON e.id = entries_fts.rowid WHERE entries_fts MATCH 'deploying' ORDER BY bm25(entries_fts)",
                "1",
            ),
            ("SELECT count(*) FROM entries WHERE text REGEXP '^dep'", "1"),
            ("SELECT count(*) FROM pragma_table_info('files')", "5"),
            ("SELECT value FROM json_each('[7]')", "7"),
            ("SELECT 1;", "1"),
        ] {
            let t = ro
                .query(sql, &Limits::default())
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!(t.rows[0][0].to_string(), want, "{sql}");
        }
        ro.query("PRAGMA table_info(entries)", &Limits::default())
            .unwrap();
    }

    #[test]
    fn denies_escapes() {
        let (dir, mut ro) = setup();
        let out = dir.path().join("out.db");
        let out_s = out.display();
        for sql in [
            "INSERT INTO sessions (id, source_path) VALUES ('x','y')",
            "UPDATE entries SET text = 'x'",
            "DELETE FROM entries",
            "DROP TABLE entries",
            "CREATE TABLE t (x)",
            "CREATE TEMP TABLE t (x)",
            "CREATE TEMP VIEW v AS SELECT 1",
            &format!("ATTACH '{out_s}' AS o"),
            &format!("VACUUM INTO '{out_s}'"),
            "VACUUM",
            "BEGIN IMMEDIATE",
            "PRAGMA query_only = 0",
            "PRAGMA journal_mode = DELETE",
            "PRAGMA writable_schema = 1",
            "SELECT load_extension('x')",
            "INSERT INTO entries_fts(entries_fts) VALUES ('rebuild')",
            "WITH c AS (SELECT 1) DELETE FROM entries",
            "SELECT 1; DELETE FROM entries",
            "SELECT * FROM temp.sqlite_master",
            "REINDEX",
        ] {
            assert!(ro.query(sql, &Limits::default()).is_err(), "allowed: {sql}");
        }
        let e = ro
            .query("DELETE FROM entries", &Limits::default())
            .unwrap_err()
            .to_string();
        assert!(e.contains("queries are read-only"), "{e}");
        let t = ro
            .query(
                "SELECT (SELECT count(*) FROM entries), (SELECT count(*) FROM sessions)",
                &Limits::default(),
            )
            .unwrap();
        assert_eq!(t.rows[0], [Value::from(2), Value::from(1)]);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| n.to_string_lossy().starts_with("i.db")),
            "{names:?}"
        );
    }

    #[test]
    fn limits() {
        let (_d, mut ro) = setup();
        let t = ro
            .query(
                "SELECT text FROM entries",
                &Limits {
                    max_rows: 1,
                    max_cell: 3,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(t.truncated);
        assert_eq!(t.rows, [[Value::from("dep…")]]);
        let t = ro
            .query(
                "SELECT text FROM entries",
                &Limits {
                    max_rows: 2,
                    max_cell: -1,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!t.truncated);
        assert!(
            ro.query(
                "SELECT 1",
                &Limits {
                    max_rows: 5_001,
                    ..Default::default()
                }
            )
            .is_err()
        );

        let forever =
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n) SELECT count(*) FROM n";
        let e = ro
            .query(
                forever,
                &Limits {
                    timeout: Duration::from_millis(50),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(e.to_string().contains("timed out"), "{e}");
        // and the connection still works afterwards
        ro.query("SELECT 1", &Limits::default()).unwrap();
    }
}
