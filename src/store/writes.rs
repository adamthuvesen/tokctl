use crate::types::Source;
use anyhow::Result;
use rusqlite::{params, types::Type, Connection, Transaction};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Debug, Clone)]
pub struct FileManifestRow {
    pub path: PathBuf,
    pub source: Source,
    pub project: Option<String>,
    pub size: u64,
    pub mtime_ns: i64,
    pub file_identity: Option<String>,
    pub ctime_ns: Option<i64>,
    pub last_offset: u64,
    pub n_events: u64,
    pub session_id: Option<String>,
    pub model: Option<String>,
    /// Unix ms when a complete scan first found the file gone. Its events stay in the cache.
    pub missing_since: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub file_path: String,
    pub source: Source,
    pub ts: i64,
    pub day: String,
    pub month: String,
    pub session_id: String,
    pub project_path: Option<String>,
    pub repo: Option<String>,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost_usd: f64,
    pub explicit_cost_usd: Option<f64>,
    pub cost_provenance: String,
    pub message_id: Option<String>,
    /// See `UsageEvent::cache_write_1h_tokens` and `UsageEvent::request_prompt_tokens`.
    pub cache_write_1h: u64,
    pub request_prompt: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct RepoRow {
    pub key: String,
    pub display_name: String,
    pub origin_url: Option<String>,
    pub first_seen: i64,
}

pub fn load_file_manifest(conn: &Connection) -> Result<HashMap<PathBuf, FileManifestRow>> {
    let mut stmt = conn.prepare(
        "SELECT path, source, project, size, mtime_ns, last_offset, n_events, session_id, model, file_identity, ctime_ns, missing_since FROM files",
    )?;
    let rows = stmt.query_map([], |row| {
        let path: String = row.get(0)?;
        let source_str: String = row.get(1)?;
        let source = Source::from_str(&source_str).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                Type::Text,
                Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, err)),
            )
        })?;
        Ok(FileManifestRow {
            path: PathBuf::from(&path),
            source,
            project: row.get(2)?,
            size: row.get::<_, i64>(3)? as u64,
            mtime_ns: row.get(4)?,
            last_offset: row.get::<_, i64>(5)? as u64,
            n_events: row.get::<_, i64>(6)? as u64,
            session_id: row.get(7)?,
            model: row.get(8)?,
            file_identity: row.get(9)?,
            ctime_ns: row.get(10)?,
            missing_since: row.get(11)?,
        })
    })?;
    let mut map = HashMap::new();
    for r in rows {
        let row = r?;
        map.insert(row.path.clone(), row);
    }
    Ok(map)
}

pub fn upsert_file_manifest(tx: &Transaction<'_>, row: &FileManifestRow) -> Result<()> {
    tx.execute(
        r#"INSERT INTO files
             (path, source, project, size, mtime_ns, last_offset, n_events, session_id, model, file_identity, ctime_ns, missing_since)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
           ON CONFLICT(path) DO UPDATE SET
             source      = excluded.source,
             project     = excluded.project,
             size        = excluded.size,
             mtime_ns    = excluded.mtime_ns,
             file_identity = excluded.file_identity,
             ctime_ns = excluded.ctime_ns,
             missing_since = excluded.missing_since,
             last_offset = excluded.last_offset,
             n_events    = excluded.n_events,
             session_id  = COALESCE(excluded.session_id, files.session_id),
             model       = COALESCE(excluded.model, files.model)"#,
        params![
            row.path.to_string_lossy().as_ref(),
            row.source.as_str(),
            row.project,
            row.size as i64,
            row.mtime_ns,
            row.last_offset as i64,
            row.n_events as i64,
            row.session_id,
            row.model,
            row.file_identity,
            row.ctime_ns,
            row.missing_since,
        ],
    )?;
    Ok(())
}

/// Upsert a repo row. `first_seen` is preserved on conflict.
pub fn upsert_repo(tx: &Transaction<'_>, row: &RepoRow) -> Result<()> {
    tx.execute(
        r#"INSERT INTO repos (key, display_name, origin_url, first_seen)
           VALUES (?1, ?2, ?3, ?4)
           ON CONFLICT(key) DO UPDATE SET
             display_name = excluded.display_name,
             origin_url   = excluded.origin_url"#,
        params![row.key, row.display_name, row.origin_url, row.first_seen],
    )?;
    Ok(())
}

pub fn mark_file_missing(tx: &Transaction<'_>, file_path: &str, now_ms: i64) -> Result<()> {
    tx.execute(
        "UPDATE files SET missing_since = ?2 WHERE path = ?1",
        params![file_path, now_ms],
    )?;
    Ok(())
}

/// Cached paths that a new ingest can read again. A path that cannot be checked is not one.
///
/// Cursor exports always count, because sync downloads the full export again. So does every
/// path in a demo cache, because its usage is synthetic.
pub fn restorable_paths(tx: &Transaction<'_>) -> Result<Vec<String>> {
    let mut stmt = tx.prepare(
        "SELECT path, source='cursor' OR EXISTS(SELECT 1 FROM meta WHERE key='demo_marker') \
         FROM (SELECT path, source FROM files UNION SELECT file_path, source FROM events)",
    )?;
    let cached = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, bool)>>>()?;
    Ok(cached
        .into_iter()
        .filter(|(path, disposable)| *disposable || Path::new(path).is_file())
        .map(|(path, _)| path)
        .collect())
}

pub fn delete_file_and_events(tx: &Transaction<'_>, file_path: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM events WHERE file_path = ?1",
        params![file_path],
    )?;
    tx.execute("DELETE FROM files WHERE path = ?1", params![file_path])?;
    tx.execute(
        "DELETE FROM parser_provenance WHERE path = ?1",
        params![file_path],
    )?;
    tx.execute(
        "DELETE FROM ingest_diagnostics WHERE file_path = ?1",
        params![file_path],
    )?;
    Ok(())
}

pub fn insert_events(tx: &Transaction<'_>, rows: &[EventRow]) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let mut stmt = tx.prepare(
        r#"INSERT INTO events
             (file_path, source, ts, day, month, session_id, project_path, repo, model,
              input, output, cache_read, cache_write, cost_usd, explicit_cost_usd, cost_provenance, message_id,
              cache_write_1h, request_prompt)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)"#,
    )?;
    let mut n = 0usize;
    for r in rows {
        anyhow::ensure!(
            r.cost_usd.is_finite() && r.cost_usd >= 0.0,
            "event cost must be finite and nonnegative"
        );
        anyhow::ensure!(
            r.explicit_cost_usd
                .is_none_or(|cost| cost.is_finite() && cost >= 0.0),
            "explicit event cost must be finite and nonnegative"
        );
        let total = [r.input, r.output, r.cache_read, r.cache_write]
            .into_iter()
            .try_fold(0u64, u64::checked_add);
        anyhow::ensure!(
            total.is_some_and(|value| value <= i64::MAX as u64),
            "event token total exceeds SQLite integer range"
        );
        stmt.execute(params![
            r.file_path,
            r.source.as_str(),
            r.ts,
            r.day,
            r.month,
            r.session_id,
            r.project_path,
            r.repo,
            r.model,
            r.input as i64,
            r.output as i64,
            r.cache_read as i64,
            r.cache_write as i64,
            r.cost_usd,
            r.explicit_cost_usd,
            r.cost_provenance,
            r.message_id,
            r.cache_write_1h as i64,
            r.request_prompt.map(|prompt| prompt as i64),
        ])?;
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::schema::DDL;

    fn fresh_conn() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(DDL).unwrap();
        c
    }

    fn sample_event(file: &str, repo: Option<&str>) -> EventRow {
        EventRow {
            file_path: file.into(),
            source: Source::Claude,
            ts: 1,
            day: "2026-04-22".into(),
            month: "2026-04".into(),
            session_id: "s".into(),
            project_path: None,
            repo: repo.map(str::to_owned),
            model: "claude-sonnet-4-6".into(),
            input: 1,
            output: 2,
            cache_read: 3,
            cache_write: 4,
            cost_usd: 0.5,
            explicit_cost_usd: None,
            cost_provenance: crate::pricing::signature(),
            message_id: None,
            cache_write_1h: 0,
            request_prompt: None,
        }
    }

    #[test]
    fn upsert_then_load_roundtrips() {
        let mut conn = fresh_conn();
        let row = FileManifestRow {
            path: PathBuf::from("/a.jsonl"),
            source: Source::Claude,
            project: Some("proj".into()),
            size: 100,
            mtime_ns: 12345,
            file_identity: Some("test-file".into()),
            ctime_ns: Some(1),
            last_offset: 100,
            n_events: 5,
            session_id: Some("sess".into()),
            model: Some("claude-sonnet-4-6".into()),
            missing_since: None,
        };
        let tx = conn.transaction().unwrap();
        upsert_file_manifest(&tx, &row).unwrap();
        tx.commit().unwrap();
        let manifest = load_file_manifest(&conn).unwrap();
        let got = &manifest[&PathBuf::from("/a.jsonl")];
        assert_eq!(got.size, 100);
        assert_eq!(got.n_events, 5);
        assert_eq!(got.session_id.as_deref(), Some("sess"));
    }

    #[test]
    fn delete_removes_events_and_file() {
        let mut conn = fresh_conn();
        let tx = conn.transaction().unwrap();
        upsert_file_manifest(
            &tx,
            &FileManifestRow {
                path: PathBuf::from("/a.jsonl"),
                source: Source::Claude,
                project: None,
                size: 10,
                mtime_ns: 1,
                file_identity: Some("test-file".into()),
                ctime_ns: Some(1),
                last_offset: 10,
                n_events: 1,
                session_id: None,
                model: None,
                missing_since: None,
            },
        )
        .unwrap();
        insert_events(&tx, &[sample_event("/a.jsonl", None)]).unwrap();
        tx.commit().unwrap();

        let tx = conn.transaction().unwrap();
        delete_file_and_events(&tx, "/a.jsonl").unwrap();
        tx.commit().unwrap();

        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        let manifest = load_file_manifest(&conn).unwrap();
        assert!(manifest.is_empty());
    }

    #[test]
    fn upsert_repo_preserves_first_seen() {
        let mut conn = fresh_conn();
        let tx = conn.transaction().unwrap();
        upsert_repo(
            &tx,
            &RepoRow {
                key: "/a".into(),
                display_name: "a".into(),
                origin_url: None,
                first_seen: 1000,
            },
        )
        .unwrap();
        // Second upsert with a later first_seen should NOT overwrite.
        upsert_repo(
            &tx,
            &RepoRow {
                key: "/a".into(),
                display_name: "A".into(),
                origin_url: Some("git@example.com:a.git".into()),
                first_seen: 9999,
            },
        )
        .unwrap();
        tx.commit().unwrap();

        let (name, origin, first): (String, Option<String>, i64) = conn
            .query_row(
                "SELECT display_name, origin_url, first_seen FROM repos WHERE key = '/a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(name, "A");
        assert_eq!(origin.as_deref(), Some("git@example.com:a.git"));
        assert_eq!(first, 1000);
    }

    #[test]
    fn events_round_trip_repo_column() {
        let mut conn = fresh_conn();
        let tx = conn.transaction().unwrap();
        insert_events(&tx, &[sample_event("/a.jsonl", Some("/repo/a"))]).unwrap();
        tx.commit().unwrap();
        let repo: Option<String> = conn
            .query_row("SELECT repo FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(repo.as_deref(), Some("/repo/a"));
    }
}
