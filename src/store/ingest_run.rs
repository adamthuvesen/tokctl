use crate::calendar::Calendar;
use crate::discovery::{discover_claude, discover_codex, discover_cursor, DiscoveredFile};
use crate::ingest::file_range::{parse_discovered_file, ParseResult};
use crate::ingest::plan::{plan_ingest, IngestPlan, PlanInput};
use crate::pricing::cost_of;
use crate::repo::{is_missing_folder, Resolver};
use crate::store::writes::{
    delete_file_and_events, insert_events, load_file_manifest, mark_file_missing,
    upsert_file_manifest, upsert_repo, EventRow, FileManifestRow, RepoRow,
};
use crate::types::{IngestStats, Source, UsageEvent};
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub struct RunIngestOptions {
    pub claude_roots: Vec<PathBuf>,
    pub codex_roots: Vec<PathBuf>,
    pub cursor_roots: Vec<PathBuf>,
    pub source: Option<Source>,
}

fn event_to_row(
    calendar: &Calendar,
    ev: &UsageEvent,
    file_path: &str,
    message_id: Option<String>,
) -> EventRow {
    let cost = cost_of(ev, None);
    let (day, month) = calendar.local_day_month(ev.timestamp);
    EventRow {
        file_path: file_path.to_owned(),
        source: ev.source,
        ts: ev.timestamp.timestamp_millis(),
        day,
        month,
        session_id: ev.session_id.clone(),
        project_path: ev.project_path.clone(),
        repo: None,
        model: ev.model.clone(),
        input: ev.input_tokens,
        output: ev.output_tokens,
        cache_read: ev.cache_read_tokens,
        cache_write: ev.cache_write_tokens,
        cost_usd: cost,
        explicit_cost_usd: ev.explicit_cost_usd,
        cost_provenance: crate::pricing::provenance(ev),
        message_id,
        cache_write_1h: ev.cache_write_1h_tokens,
        request_prompt: ev.request_prompt_tokens,
    }
}

/// Result of parsing one file off the critical path. Carries everything the
/// serial writer needs to produce per-file transactions without re-parsing.
struct ParsedFile {
    file: DiscoveredFile,
    rows: Vec<EventRow>,
    first_session: Option<String>,
    first_model: Option<String>,
    skipped_lines: usize,
}

/// Parse a coherent file snapshot and produce insertable rows.
/// Runs on a rayon worker — no SQLite access here.
fn parse_file(calendar: &Calendar, file: DiscoveredFile) -> Result<ParsedFile> {
    let range = parse_discovered_file(&file)?;
    let ParseResult {
        events,
        message_ids,
        skipped_lines,
    } = range;

    let path_str = file.path.to_string_lossy().into_owned();
    let rows: Vec<EventRow> = events
        .iter()
        .zip(message_ids)
        .map(|(ev, message_id)| event_to_row(calendar, ev, &path_str, message_id))
        .collect();
    let first_session = events.first().map(|e| e.session_id.clone());
    let first_model = events.first().map(|e| e.model.clone());

    Ok(ParsedFile {
        file,
        rows,
        first_session,
        first_model,
        skipped_lines,
    })
}

pub fn run_ingest(store: &mut crate::store::Store, opts: RunIngestOptions) -> Result<IngestStats> {
    let _ingest_lock = store
        .path()
        .map(crate::store::acquire_ingest_lock)
        .transpose()?;
    let conn = store.connection_mut();
    let RunIngestOptions {
        claude_roots,
        codex_roots,
        cursor_roots,
        source,
    } = opts;

    let manifest = load_file_manifest(conn)?;
    let signatures: HashMap<PathBuf, String> = {
        let mut statement = conn.prepare("SELECT path,signature FROM parser_provenance")?;
        let values = statement
            .query_map([], |row| {
                Ok((PathBuf::from(row.get::<_, String>(0)?), row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        values
    };
    let sources: HashSet<_> = [Source::Claude, Source::Codex, Source::Cursor]
        .into_iter()
        .filter(|candidate| source.is_none_or(|selected| selected == *candidate))
        .collect();
    let planned_manifest: HashMap<PathBuf, FileManifestRow> = manifest
        .iter()
        .filter(|(_, row)| sources.contains(&row.source))
        .map(|(path, row)| (path.clone(), row.clone()))
        .collect();

    let mut all = crate::discovery::Discovery::default();
    if sources.contains(&Source::Claude) {
        let d = discover_claude(&claude_roots);
        all.files.extend(d.files);
        all.complete_roots.extend(d.complete_roots);
        all.errors.extend(d.errors);
    }
    if sources.contains(&Source::Codex) {
        let d = discover_codex(&codex_roots);
        all.files.extend(d.files);
        all.complete_roots.extend(d.complete_roots);
        all.errors.extend(d.errors);
    }
    if sources.contains(&Source::Cursor) {
        let d = discover_cursor(&cursor_roots);
        all.files.extend(d.files);
        all.complete_roots.extend(d.complete_roots);
        all.errors.extend(d.errors);
    }

    let mut owners = HashMap::new();
    for file in &all.files {
        let previous = owners
            .insert(&file.path, file.source)
            .or_else(|| manifest.get(&file.path).map(|row| row.source));
        if let Some(previous) = previous {
            anyhow::ensure!(
                previous == file.source,
                "{} is claimed by both {} and {}; choose the correct provider root or explicitly rebuild the cache with --rebuild",
                file.path.display(), previous, file.source
            );
        }
    }
    let calendar = Calendar::system()?;
    crate::store::db::reproject(conn, &calendar)?;
    conn.execute("DELETE FROM meta WHERE key='demo_marker'", [])?;

    let mut plan = plan_ingest(PlanInput {
        manifest: &planned_manifest,
        discovery: &all,
        codex_roots: &codex_roots,
    });

    let stale_paths: HashSet<_> = plan
        .to_skip
        .iter()
        .filter(|path| {
            planned_manifest.get(*path).is_some_and(|row| {
                signatures.get(*path).map(String::as_str)
                    != Some(crate::store::db::parser_signature(row.source).as_str())
            })
        })
        .cloned()
        .collect();
    plan.to_skip.retain(|path| !stale_paths.contains(path));
    for file in &all.files {
        if stale_paths.contains(&file.path) {
            plan.to_full_parse.push(file.clone());
        }
    }
    let discovery_errors = all.errors.len();
    for error in &all.errors {
        eprintln!(
            "warning: scanning {}: {}",
            error.path.display(),
            error.reason
        );
    }
    let mut stats = execute_plan(conn, plan, &calendar)?;
    stats.file_errors += discovery_errors;
    Ok(stats)
}

/// Apply the repo resolver to a batch of event rows, returning the set of
/// repo keys first seen in this batch along with the earliest timestamp per
/// key. Mutates `rows` in place to stamp `repo`.
///
/// A folder that no longer exists, such as a removed worktree, keeps the repo
/// the cache already recorded for it.
fn stamp_repos(
    conn: &Connection,
    rows: &mut [EventRow],
    resolver: &mut Resolver,
    first_seen: &mut HashMap<String, i64>,
    no_repo_count: &mut usize,
) -> Result<()> {
    let mut recorded: HashMap<String, Option<String>> = HashMap::new();
    for r in rows.iter_mut() {
        let Some(pp) = r.project_path.as_deref() else {
            *no_repo_count += 1;
            continue;
        };
        let key = match resolver.resolve(pp).key {
            None if is_missing_folder(pp) => match recorded.get(pp) {
                Some(known) => known.clone(),
                None => {
                    let known = recorded_repo(conn, pp)?;
                    recorded.insert(pp.to_owned(), known.clone());
                    known
                }
            },
            key => key,
        };
        match key {
            Some(key) => {
                first_seen
                    .entry(key.clone())
                    .and_modify(|t| {
                        if r.ts < *t {
                            *t = r.ts;
                        }
                    })
                    .or_insert(r.ts);
                r.repo = Some(key);
            }
            None => {
                *no_repo_count += 1;
            }
        }
    }
    Ok(())
}

fn recorded_repo(conn: &Connection, project_path: &str) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached(
            "SELECT repo FROM events WHERE project_path=?1 AND repo IS NOT NULL ORDER BY ts DESC LIMIT 1",
        )?
        .query_row([project_path], |row| row.get(0))
        .optional()?)
}

fn has_cached_events(conn: &Connection, path: &Path) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT n_events FROM files WHERE path=?1",
            [path.to_string_lossy()],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some_and(|count| count > 0))
}

fn execute_plan(
    conn: &mut Connection,
    plan: IngestPlan,
    calendar: &Calendar,
) -> Result<IngestStats> {
    let mut stats = IngestStats {
        files_scanned: plan.to_skip.len()
            + plan.to_full_parse.len()
            + plan.to_purge.len()
            + plan.to_mark_missing.len(),
        files_skipped: plan.to_skip.len(),
        ..Default::default()
    };

    for path in &plan.to_purge {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        delete_file_and_events(&tx, path.to_string_lossy().as_ref())?;
        tx.execute("INSERT INTO meta(key,value) VALUES('generation','1') ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1", [])?;
        tx.commit()?;
        stats.files_purged += 1;
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    for path in &plan.to_mark_missing {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        mark_file_missing(&tx, path.to_string_lossy().as_ref(), now_ms)?;
        tx.execute("INSERT INTO meta(key,value) VALUES('generation','1') ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1", [])?;
        tx.commit()?;
        stats.files_marked_missing += 1;
    }

    for path in &plan.to_skip {
        let Some(copies) = plan.superseded.get(path) else {
            continue;
        };
        if !has_cached_events(conn, path)? {
            continue;
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for copy in copies {
            delete_file_and_events(&tx, &copy.to_string_lossy())?;
        }
        tx.execute("INSERT INTO meta(key,value) VALUES('generation','1') ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1", [])?;
        tx.commit()?;
        stats.files_purged += copies.len();
    }

    let mut resolver = Resolver::new();
    // Limit retained parse results to one worker-sized batch.
    let batch_size = rayon::current_num_threads().max(1);
    for batch in plan.to_full_parse.chunks(batch_size) {
        let results: Vec<_> = batch
            .par_iter()
            .map(|file| parse_file(calendar, file.clone()))
            .collect();
        for (file, result) in batch.iter().zip(results) {
            let mut parsed = match result {
                Ok(parsed) => parsed,
                Err(error) => {
                    eprintln!("warning: parsing {}: {error:#}", file.path.display());
                    stats.file_errors += 1;
                    continue;
                }
            };
            stats.skipped_lines += parsed.skipped_lines;
            let path = parsed.file.path.to_string_lossy().into_owned();
            if parsed.rows.is_empty()
                && parsed.skipped_lines > 0
                && has_cached_events(conn, &parsed.file.path)?
            {
                eprintln!("warning: parsing {}: replacement has malformed records and no valid events; preserving the previous snapshot", file.path.display());
                stats.file_errors += 1;
                continue;
            }
            let mut first_seen = HashMap::new();
            stamp_repos(
                conn,
                &mut parsed.rows,
                &mut resolver,
                &mut first_seen,
                &mut stats.events_no_repo,
            )?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            delete_file_and_events(&tx, &path)?;
            // An empty copy proves nothing about the cached one, so only usage replaces usage.
            if let Some(copies) = plan
                .superseded
                .get(&parsed.file.path)
                .filter(|_| !parsed.rows.is_empty())
            {
                for copy in copies {
                    delete_file_and_events(&tx, &copy.to_string_lossy())?;
                }
                stats.files_purged += copies.len();
            }
            stats.events_inserted += insert_events(&tx, &parsed.rows)?;
            upsert_file_manifest(
                &tx,
                &FileManifestRow {
                    path: parsed.file.path.clone(),
                    source: parsed.file.source,
                    project: parsed.file.project.clone(),
                    size: parsed.file.size,
                    mtime_ns: parsed.file.mtime_ns,
                    file_identity: parsed.file.file_identity.clone(),
                    ctime_ns: parsed.file.ctime_ns,
                    last_offset: parsed.file.size,
                    n_events: parsed.rows.len() as u64,
                    session_id: parsed.first_session,
                    model: parsed.first_model,
                    missing_since: None,
                },
            )?;
            for (key, identity) in resolver.resolved_repos() {
                if let Some(first_seen) = first_seen.get(key) {
                    upsert_repo(
                        &tx,
                        &RepoRow {
                            key: key.to_owned(),
                            display_name: identity.display_name.clone(),
                            origin_url: identity.origin_url.clone(),
                            first_seen: *first_seen,
                        },
                    )?;
                    stats.repos_resolved += 1;
                }
            }
            tx.execute("INSERT INTO parser_provenance(path,signature) VALUES(?1,?2) ON CONFLICT(path) DO UPDATE SET signature=excluded.signature", rusqlite::params![path, crate::store::db::parser_signature(parsed.file.source)])?;
            tx.execute("INSERT INTO ingest_diagnostics(file_path,skipped_records) VALUES(?1,?2) ON CONFLICT(file_path) DO UPDATE SET skipped_records=excluded.skipped_records", rusqlite::params![path, parsed.skipped_lines as i64])?;
            tx.execute("INSERT INTO meta(key,value) VALUES('generation','1') ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1", [])?;
            tx.commit()?;
            stats.files_full_parsed += 1;
        }
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_day_month_formats() {
        let ts: chrono::DateTime<chrono::Utc> = "2026-04-18T09:00:05Z".parse().unwrap();
        let (day, month) = Calendar::named("UTC").unwrap().local_day_month(ts);
        assert_eq!((day.as_str(), month.as_str()), ("2026-04-18", "2026-04"));
    }

    fn manifest_row(path: &str, source: Source) -> FileManifestRow {
        FileManifestRow {
            path: PathBuf::from(path),
            source,
            project: None,
            size: 10,
            mtime_ns: 1,
            file_identity: Some("test-file".into()),
            ctime_ns: Some(1),
            last_offset: 10,
            n_events: 1,
            session_id: Some(format!("{source}-session")),
            model: Some("claude-sonnet-4-6".into()),
            missing_since: None,
        }
    }

    fn event_row(path: &str, source: Source) -> EventRow {
        EventRow {
            file_path: path.into(),
            source,
            ts: 1,
            day: "2026-04-22".into(),
            month: "2026-04".into(),
            session_id: format!("{source}-session"),
            project_path: None,
            repo: None,
            model: "claude-sonnet-4-6".into(),
            input: 1,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cost_usd: 0.0,
            explicit_cost_usd: None,
            cost_provenance: "legacy".into(),
            message_id: None,
            cache_write_1h: 0,
            request_prompt: None,
        }
    }

    #[test]
    fn parse_failure_does_not_drop_successful_files() {
        let dir = tempfile::tempdir().unwrap();
        let good_path = dir.path().join("good.jsonl");
        std::fs::write(
            &good_path,
            r#"{"type":"assistant","timestamp":"2026-04-18T09:00:05.000Z","sessionId":"sess-a","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":1,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        )
        .unwrap();
        let good_md = std::fs::metadata(&good_path).unwrap();
        let missing_path = dir.path().join("missing.jsonl");

        let plan = IngestPlan {
            to_full_parse: vec![
                DiscoveredFile {
                    path: good_path,
                    source: Source::Claude,
                    project: None,
                    size: good_md.len(),
                    mtime_ns: crate::discovery::mtime_ns(&good_md),
                    file_identity: crate::discovery::file_identity(&good_md),
                    ctime_ns: crate::discovery::ctime_ns(&good_md),
                },
                DiscoveredFile {
                    path: missing_path,
                    source: Source::Claude,
                    project: None,
                    size: 100,
                    mtime_ns: 1,
                    file_identity: Some("test-file".into()),
                    ctime_ns: Some(1),
                },
            ],
            ..IngestPlan::default()
        };
        let mut conn = crate::store::Store::ephemeral().unwrap();

        let stats =
            execute_plan(conn.connection_mut(), plan, &Calendar::system().unwrap()).unwrap();

        assert_eq!(stats.file_errors, 1);
        assert_eq!(stats.events_inserted, 1);
        let event_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(event_count, 1);
        let manifest_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(manifest_count, 1);
    }

    #[test]
    fn source_limited_ingest_only_purges_included_sources() {
        let mut conn = crate::store::Store::ephemeral().unwrap();
        let tx = conn.transaction().unwrap();
        upsert_file_manifest(&tx, &manifest_row("/claude.jsonl", Source::Claude)).unwrap();
        upsert_file_manifest(&tx, &manifest_row("/cursor.csv", Source::Cursor)).unwrap();
        insert_events(
            &tx,
            &[
                event_row("/claude.jsonl", Source::Claude),
                event_row("/cursor.csv", Source::Cursor),
            ],
        )
        .unwrap();
        tx.commit().unwrap();

        let cursor_root = tempfile::tempdir().unwrap();
        run_ingest(
            &mut conn,
            RunIngestOptions {
                claude_roots: Vec::new(),
                codex_roots: Vec::new(),
                cursor_roots: vec![cursor_root.path().to_path_buf()],
                source: Some(Source::Cursor),
            },
        )
        .unwrap();

        let claude_files: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM files WHERE source = 'claude'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let cursor_files: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM files WHERE source = 'cursor'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let claude_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE source = 'claude'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(claude_files, 1);
        assert_eq!(claude_events, 1);
        assert_eq!(cursor_files, 1);
    }
}
