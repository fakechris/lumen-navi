//! Durable SQLite + blob store.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use lumen_api::{
    ActivitySegmentDto, AiMessageDto, AiThreadDto, DayRoastSummaryDto, DayRollupDto, DayStatsDto,
    HistorySlotDto, RangeStatsDto, RoastAppTotal, RoastDomainTotal, RoastHour, RoastIndexDto,
    RoastInputCounts, RoastRecordDto, RoastSceneTotal, RoastTitleTotal, SceneDayDto, SkillDto,
};
use lumen_types::{
    event_kind, ActivitySession, ArtifactRef, SessionStatus, SourceEvent, SourceKind,
};
use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;

use crate::blob::BlobStore;
use crate::categorization::{
    ActivityFields, CategoryRule, Classification, GroupBy, ProductivityLevel,
};
use crate::enrichment::{self, BrewCaskRow};
use crate::schema::{
    MIGRATE_V1, MIGRATE_V10, MIGRATE_V11, MIGRATE_V12, MIGRATE_V2, MIGRATE_V3, MIGRATE_V4,
    MIGRATE_V5, MIGRATE_V6, MIGRATE_V7, MIGRATE_V8, MIGRATE_V9, SCHEMA_VERSION,
};
#[cfg(test)]
use crate::ReclaimKind;
use crate::{EventStore, JobRecord, JobStatus, RecoveryPolicy, RecoveryReport, StoreError};

/// Summary of one background enrichment pass.
#[derive(Debug, Clone, Default)]
pub struct EnrichmentPassReport {
    pub brew_index_refreshed: bool,
    pub brew_index_rows: usize,
    pub attempted: usize,
    pub resolved: usize,
    pub failed: usize,
}

/// Outcome of the total-data-directory quota ladder.
#[derive(Debug, Clone, Default)]
pub struct TotalQuotaReport {
    pub artifacts_pruned: usize,
    pub blobs_deleted: usize,
    pub media_bytes_reclaimed: u64,
    pub derived_pruned: usize,
    pub ocr_docs_pruned: usize,
    pub events_pruned: usize,
    pub vacuumed: bool,
    pub final_usage_bytes: u64,
    pub quota_met: bool,
}

/// Outcome of one orphan blob sweep.
#[derive(Debug, Clone, Default)]
pub struct OrphanSweepReport {
    pub files_deleted: usize,
    pub bytes_reclaimed: u64,
}

/// Where an intake byte budget is measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageScope {
    /// Bytes under `$data_dir/blobs` only.
    Blobs,
    /// Bytes across the whole data directory (blobs + db + caches).
    DataDir,
}

fn is_stale(path: &Path, max_age: std::time::Duration) -> bool {
    match std::fs::metadata(path).and_then(|m| m.modified()) {
        Ok(modified) => match modified.elapsed() {
            Ok(age) => age >= max_age,
            Err(_) => false,
        },
        Err(_) => false,
    }
}

/// Recursively delete unreferenced files under `dir`, then prune empty
/// subdirectories. `data_dir` is the root used to compute artifact-relative
/// paths. Returns (files_deleted, bytes_reclaimed).
fn sweep_orphans_in_dir(
    dir: &Path,
    data_dir: &Path,
    referenced: &HashSet<String>,
    max_age: std::time::Duration,
) -> (usize, u64) {
    let mut files_deleted = 0_usize;
    let mut bytes_reclaimed = 0_u64;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return (0, 0),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let (d, b) = sweep_orphans_in_dir(&path, data_dir, referenced, max_age);
            files_deleted += d;
            bytes_reclaimed += b;
            // Best-effort prune of now-empty hash buckets.
            let _ = std::fs::remove_dir(&path);
        } else if let Ok(rel) = path.strip_prefix(data_dir) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            if referenced.contains(&rel) || !is_stale(&path, max_age) {
                continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if std::fs::remove_file(&path).is_ok() {
                files_deleted += 1;
                bytes_reclaimed += size;
            }
        }
    }
    (files_deleted, bytes_reclaimed)
}

fn sweep_stale_tmp(tmp_dir: &Path, max_age: std::time::Duration, report: &mut OrphanSweepReport) {
    let entries = match std::fs::read_dir(tmp_dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && is_stale(&path, max_age) {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if std::fs::remove_file(&path).is_ok() {
                report.files_deleted += 1;
                report.bytes_reclaimed += size;
            }
        }
    }
}

/// One OCR search hit (FTS).
#[derive(Debug, Clone)]
pub struct OcrSearchHit {
    pub event_id: Uuid,
    pub session_id: Option<Uuid>,
    pub event_ts: Option<DateTime<Utc>>,
    pub confidence: f64,
    pub snippet: String,
    pub text_preview: String,
}

/// Timeline list filters (product UI / control API).
#[derive(Debug, Clone, Default)]
pub struct TimelineQuery {
    pub limit: usize,
    /// Substring match on kind (e.g. `screenshot`, `audio_chunk`). Empty = all.
    pub kind_contains: String,
    /// Case-insensitive match against payload app_name / text preview.
    pub app_contains: String,
    /// Only events at or after this timestamp (RFC3339).
    pub since: Option<DateTime<Utc>>,
    /// Only events at or before this timestamp.
    pub until: Option<DateTime<Utc>>,
}

/// One row for timeline UI (enriched preview, no full blobs).
#[derive(Debug, Clone)]
pub struct TimelineItem {
    pub id: Uuid,
    pub source: String,
    pub kind: String,
    pub ts: DateTime<Utc>,
    pub session_id: Option<Uuid>,
    pub app_name: Option<String>,
    pub window_title: Option<String>,
    /// Why `window_title` is empty (`no_frontmost` / `no_window` / `empty_title`).
    pub window_title_missing_reason: Option<String>,
    /// From ocr.v1 or transcript.v1 when present.
    pub text_preview: Option<String>,
    pub text_kind: Option<String>,
    pub media_type: Option<String>,
    /// Relative blob path under data_dir (for thumbnail fetch).
    pub artifact_path: Option<String>,
    pub artifact_bytes: Option<u64>,
}

/// One event of a session with one derived doc body (see
/// [`SqliteStore::list_session_derived`]).
#[derive(Debug, Clone)]
pub struct SessionDerivedRow {
    pub event_id: Uuid,
    pub ts: DateTime<Utc>,
    pub payload: serde_json::Value,
    /// Derived doc body JSON (e.g. a `transcript.v1` record).
    pub body: String,
}

/// Artifact bytes accepted at an intake boundary before content-addressed storage.
#[derive(Debug, Clone)]
pub struct ArtifactInput {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// One event and its artifacts for idempotent batch persistence.
#[derive(Debug, Clone)]
pub struct EventWithArtifacts {
    pub event: SourceEvent,
    pub artifacts: Vec<ArtifactInput>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdempotentAppendOutcome {
    pub accepted: usize,
    pub duplicates: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobLimitedAppendOutcome {
    Appended(IdempotentAppendOutcome),
    LimitExceeded,
}

#[derive(Debug, Clone)]
pub struct CursorEvent {
    pub cursor: i64,
    pub event: SourceEvent,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BrowserVisitProjection {
    pub visit_id: Uuid,
    pub document_id: Option<String>,
    pub content_id: Option<String>,
    pub url: Option<String>,
    pub opened_at: Option<DateTime<Utc>>,
    pub document_ready_at: Option<DateTime<Utc>>,
    pub first_visible_at: Option<DateTime<Utc>>,
    pub last_visible_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
    pub active_ms: Option<i64>,
    pub visible_ms: Option<i64>,
    pub background_ms: Option<i64>,
    pub max_scroll_ratio: Option<f64>,
    pub revisit_index: Option<i64>,
    pub opener_tab_id: Option<i64>,
    pub referrer: Option<String>,
    pub transition: Option<String>,
    pub close_reason: Option<String>,
    pub extraction_status: Option<String>,
    pub snapshot_hashes: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PruneArtifactsReport {
    pub artifacts_pruned: usize,
    pub blobs_deleted: usize,
    pub bytes_reclaimed: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoreMaintenanceReport {
    pub checkpoint_busy: i32,
    pub checkpoint_log: i32,
    pub checkpoint_checkpointed: i32,
    pub page_count: i64,
    pub page_size: i64,
    pub freelist_count: i64,
    pub jobs_pruned: usize,
    pub artifacts_pruned: usize,
    pub blobs_deleted: usize,
    pub bytes_reclaimed: u64,
    pub fts_optimized: bool,
    /// Rows removed by the deep metadata tier (derived + ocr_docs).
    pub metadata_pruned: usize,
    /// Event rows removed by the deep metadata tier.
    pub events_pruned: usize,
    /// Orphan blob files (on disk, no artifacts row) removed.
    pub orphans_deleted: usize,
    /// True when the data directory finished at or under `max_total_mb`
    /// (always true when no total cap is configured).
    pub total_quota_met: bool,
    /// Whole data directory size after maintenance.
    pub data_dir_bytes: u64,
}

/// On-disk store: `$data_dir/meta/navi.db` + `$data_dir/blobs/...`.
pub struct SqliteStore {
    data_dir: PathBuf,
    conn: Mutex<Connection>,
    blobs: BlobStore,
    blob_intake: Mutex<()>,
}

impl SqliteStore {
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let meta_dir = data_dir.join("meta");
        std::fs::create_dir_all(&meta_dir).map_err(StoreError::io)?;
        let db_path = meta_dir.join("navi.db");

        let conn = Connection::open(&db_path).map_err(StoreError::db)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(StoreError::db)?;
        conn.execute_batch(
            r#"
            PRAGMA foreign_keys = ON;
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA cache_size = -2000;
            PRAGMA temp_store = MEMORY;
            PRAGMA wal_autocheckpoint = 1000;
            PRAGMA journal_size_limit = 67108864;
            PRAGMA auto_vacuum = INCREMENTAL;
            PRAGMA mmap_size = 0;
            "#,
        )
        .map_err(StoreError::db)?;
        migrate(&conn)?;

        let blobs = BlobStore::open(&data_dir)?;
        // Seed + load editable rule files ($data_dir/rules/*.json).
        // Engine is compiled-in; rules update without rebuild.
        if let Err(e) = crate::rule_engine::install_and_load_rules(&data_dir) {
            tracing::warn!(error = %e, "category rules load failed; using embedded defaults");
            crate::rule_engine::set_active_mapping(std::sync::Arc::new(
                crate::rule_engine::MappingRuleSet::embedded(),
            ));
            crate::rule_engine::set_active_catalog(std::sync::Arc::new(
                crate::rule_engine::CatalogRuleSet::embedded(),
            ));
        }
        // Scene rules (same pattern: external JSON, hot-reloadable).
        lumen_scene::install_and_load_scene_rules(&data_dir);
        Ok(Self {
            data_dir,
            conn: Mutex::new(conn),
            blobs,
            blob_intake: Mutex::new(()),
        })
    }

    /// Reload `$data_dir/rules/*.json` after an external edit (no recompile).
    pub fn reload_category_rules(&self) -> Result<(), StoreError> {
        crate::rule_engine::reload_rules_from_dir(&self.data_dir)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    /// Put bytes into CA store, then attach as a new artifact on a clone of the event and append.
    pub fn put_and_append(
        &self,
        mut event: SourceEvent,
        media_type: impl Into<String>,
        bytes: &[u8],
    ) -> Result<SourceEvent, StoreError> {
        let _blob_guard = self
            .blob_intake
            .lock()
            .map_err(|_| StoreError::Other("blob intake lock poisoned".into()))?;
        let artifact = self.blobs.put_bytes(media_type, bytes)?;
        event.artifacts.push(artifact);
        self.append_sync(std::slice::from_ref(&event))?;
        Ok(event)
    }

    /// Overwrite the discardable liveness slot. Not an event, not a CA blob.
    pub fn put_liveness_snapshot(
        &self,
        captured_at: chrono::DateTime<chrono::Utc>,
        app_name: Option<&str>,
        bundle_id: Option<&str>,
        frames: &[crate::LivenessFrameInput],
    ) -> Result<crate::LivenessMeta, StoreError> {
        crate::liveness::put(&self.data_dir, captured_at, app_name, bundle_id, frames)
    }

    pub fn last_liveness(&self) -> Result<Option<crate::LivenessMeta>, StoreError> {
        crate::liveness::read_meta(&self.data_dir)
    }

    /// Persist a single event with no artifact bytes (metadata-only events,
    /// e.g. `activity.focus.v1` heartbeats). Projects into derived tables via
    /// the same insert path as screenshot events.
    pub fn append_event(&self, event: SourceEvent) -> Result<(), StoreError> {
        self.append_sync(std::slice::from_ref(&event))
    }

    /// One transaction: upsert activity sessions then append their lifecycle
    /// / focus events. Used so `session.ended` never lands without the closed row.
    pub fn apply_activity_transition(
        &self,
        sessions: &[ActivitySession],
        events: &[SourceEvent],
    ) -> Result<(), StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        for session in sessions {
            upsert_session_tx(&tx, session)?;
        }
        for event in events {
            insert_event(&tx, event)?;
        }
        tx.commit().map_err(StoreError::db)?;
        Ok(())
    }

    /// Persist a replay-safe batch. Existing event ids are counted as duplicates;
    /// their payload and artifacts are left untouched.
    pub fn append_idempotent_with_artifacts(
        &self,
        records: Vec<EventWithArtifacts>,
    ) -> Result<IdempotentAppendOutcome, StoreError> {
        match self.append_idempotent_with_artifacts_up_to(records, u64::MAX)? {
            BlobLimitedAppendOutcome::Appended(outcome) => Ok(outcome),
            BlobLimitedAppendOutcome::LimitExceeded => {
                Err(StoreError::Other("unexpected unlimited blob limit".into()))
            }
        }
    }

    /// Persist a replay-safe batch while atomically serializing blob quota
    /// calculation and writes. Duplicate event ids are filtered before blobs.
    /// The byte budget is measured against the blob tree.
    pub fn append_idempotent_with_artifacts_up_to(
        &self,
        records: Vec<EventWithArtifacts>,
        max_blob_bytes: u64,
    ) -> Result<BlobLimitedAppendOutcome, StoreError> {
        self.append_idempotent_with_artifacts_up_to_scoped(
            records,
            max_blob_bytes,
            UsageScope::Blobs,
        )
    }

    /// Like [`Self::append_idempotent_with_artifacts_up_to`] but measures
    /// current usage against `scope` before admitting new blobs.
    pub fn append_idempotent_with_artifacts_up_to_scoped(
        &self,
        records: Vec<EventWithArtifacts>,
        max_bytes: u64,
        scope: UsageScope,
    ) -> Result<BlobLimitedAppendOutcome, StoreError> {
        let _blob_guard = self
            .blob_intake
            .lock()
            .map_err(|_| StoreError::Other("blob intake lock poisoned".into()))?;
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        let mut pending = Vec::with_capacity(records.len());
        let mut seen = HashSet::new();
        let mut duplicates = 0;
        for record in records {
            // Sequenced activity has its own conflict-aware identity contract.
            // Do not discard event IDs before validating source sequence/body.
            if record.event.source == SourceKind::Activity
                && record.event.kind == event_kind::ACTIVITY_FOCUS_V1
                && record.event.payload.get("source_instance_id").is_some()
            {
                pending.push(record);
                continue;
            }
            let event_id = record.event.id.to_string();
            let exists = tx
                .query_row(
                    "SELECT 1 FROM events WHERE id = ?1",
                    params![event_id],
                    |_| Ok(()),
                )
                .optional()
                .map_err(StoreError::db)?
                .is_some();
            if exists || !seen.insert(record.event.id) {
                duplicates += 1;
            } else {
                pending.push(record);
            }
        }
        let current_bytes = match scope {
            UsageScope::Blobs => self.blobs.total_bytes()?,
            UsageScope::DataDir => self.data_dir_usage()?,
        };
        let additional_blob_bytes = self.blobs.additional_bytes(
            pending
                .iter()
                .flat_map(|record| record.artifacts.iter())
                .map(|artifact| artifact.bytes.as_slice()),
        )?;
        if additional_blob_bytes > 0 && current_bytes.saturating_add(additional_blob_bytes) > max_bytes
        {
            return Ok(BlobLimitedAppendOutcome::LimitExceeded);
        }

        let mut prepared = Vec::with_capacity(pending.len());
        for record in pending {
            let mut event = record.event;
            for artifact in record.artifacts {
                event
                    .artifacts
                    .push(self.blobs.put_bytes(artifact.media_type, &artifact.bytes)?);
            }
            prepared.push(event);
        }
        // Project in ts order so each event sees a monotonic history. A late
        // out-of-order event otherwise lands outside the activity projection's
        // 30s merge window and inserts a fresh 0ms segment.
        prepared.sort_by(|a, b| a.ts.cmp(&b.ts));
        let mut accepted = 0;
        for event in &prepared {
            if insert_event_idempotent(&tx, event)? {
                accepted += 1;
            } else {
                duplicates += 1;
            }
        }
        tx.commit().map_err(StoreError::db)?;
        Ok(BlobLimitedAppendOutcome::Appended(
            IdempotentAppendOutcome {
                accepted,
                duplicates,
            },
        ))
    }

    /// Read one source in insertion order without exposing SQLite rowids as
    /// part of the event schema. The returned cursor is local to this store.
    pub fn list_source_after_cursor(
        &self,
        source: &SourceKind,
        after: i64,
        limit: usize,
    ) -> Result<Vec<CursorEvent>, StoreError> {
        let source = serde_json::to_string(source).map_err(StoreError::json)?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                r#"SELECT rowid, id, source, kind, ts, session_id, payload
                   FROM events
                   WHERE source = ?1 AND rowid > ?2
                   ORDER BY rowid ASC
                   LIMIT ?3"#,
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(
                params![source, after.max(0), limit.clamp(1, 10_000) as i64],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        EventRow {
                            id: row.get(1)?,
                            source: row.get(2)?,
                            kind: row.get(3)?,
                            ts: row.get(4)?,
                            session_id: row.get(5)?,
                            payload: row.get(6)?,
                        },
                    ))
                },
            )
            .map_err(StoreError::db)?;
        let mut raw = Vec::new();
        for row in rows {
            raw.push(row.map_err(StoreError::db)?);
        }
        drop(stmt);

        let mut output = Vec::with_capacity(raw.len());
        for (cursor, row) in raw {
            let mut event = row_to_event(row)?;
            event.artifacts = load_artifacts(&conn, event.id)?;
            output.push(CursorEvent { cursor, event });
        }
        Ok(output)
    }

    pub fn get_browser_visit(
        &self,
        visit_id: Uuid,
    ) -> Result<Option<BrowserVisitProjection>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.query_row(
            r#"SELECT visit_id, document_id, content_id, url, opened_at, document_ready_at,
                      first_visible_at, last_visible_at, closed_at, active_ms, visible_ms,
                      background_ms, max_scroll_ratio, revisit_index, opener_tab_id,
                      referrer, transition, close_reason, extraction_status, snapshot_hashes
               FROM browser_visits WHERE visit_id = ?1"#,
            params![visit_id.to_string()],
            |row| {
                Ok(BrowserVisitProjection {
                    visit_id: Uuid::parse_str(&row.get::<_, String>(0)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    document_id: row.get(1)?,
                    content_id: row.get(2)?,
                    url: row.get(3)?,
                    opened_at: optional_sql_ts(row.get(4)?),
                    document_ready_at: optional_sql_ts(row.get(5)?),
                    first_visible_at: optional_sql_ts(row.get(6)?),
                    last_visible_at: optional_sql_ts(row.get(7)?),
                    closed_at: optional_sql_ts(row.get(8)?),
                    active_ms: row.get(9)?,
                    visible_ms: row.get(10)?,
                    background_ms: row.get(11)?,
                    max_scroll_ratio: row.get(12)?,
                    revisit_index: row.get(13)?,
                    opener_tab_id: row.get(14)?,
                    referrer: row.get(15)?,
                    transition: row.get(16)?,
                    close_reason: row.get(17)?,
                    extraction_status: row.get(18)?,
                    snapshot_hashes: serde_json::from_str(&row.get::<_, String>(19)?)
                        .unwrap_or_default(),
                })
            },
        )
        .optional()
        .map_err(StoreError::db)
    }

    pub fn upsert_session(&self, session: &ActivitySession) -> Result<(), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        upsert_session_on(&conn, session)
    }

    pub fn get_session(&self, id: Uuid) -> Result<Option<ActivitySession>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.query_row(
            r#"SELECT id, started_at, ended_at, primary_app, primary_bundle, trigger,
                      snapshot_count, status
               FROM activity_sessions WHERE id = ?1"#,
            params![id.to_string()],
            |row| {
                Ok(ActivitySession {
                    id: Uuid::parse_str(&row.get::<_, String>(0)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    started_at: {
                        let raw: String = row.get(1)?;
                        DateTime::parse_from_rfc3339(&raw)
                            .map(|value| value.with_timezone(&Utc))
                            .map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    1,
                                    rusqlite::types::Type::Text,
                                    Box::new(error),
                                )
                            })?
                    },
                    ended_at: optional_sql_ts(row.get(2)?),
                    primary_app: row.get(3)?,
                    primary_bundle: row.get(4)?,
                    trigger: row.get(5)?,
                    snapshot_count: row.get::<_, i64>(6)? as u32,
                    status: SessionStatus::parse(&row.get::<_, String>(7)?),
                })
            },
        )
        .optional()
        .map_err(StoreError::db)
    }

    /// Enqueue a job unless one is already pending/running for the same event+kind.
    /// Returns `Ok(None)` when skipped as duplicate open job.
    pub fn enqueue_job(
        &self,
        event_id: Uuid,
        kind: impl Into<String>,
    ) -> Result<Option<JobRecord>, StoreError> {
        let kind = kind.into();
        let now = Utc::now();
        let job = JobRecord {
            id: Uuid::new_v4(),
            event_id,
            kind: kind.clone(),
            status: JobStatus::Pending,
            attempts: 0,
            last_error: None,
            updated_at: now,
            available_at: Some(now),
        };
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        // Skip if derived already exists for ocr-like idempotency at enqueue time
        // (caller may also check; store enforces open-job uniqueness).
        let res = conn.execute(
            r#"INSERT INTO jobs (id, event_id, kind, status, attempts, last_error, updated_at, available_at, created_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"#,
            params![
                job.id.to_string(),
                job.event_id.to_string(),
                job.kind,
                job.status.as_str(),
                job.attempts,
                job.last_error,
                job.updated_at.to_rfc3339(),
                job.available_at.map(|t| t.to_rfc3339()),
                now.to_rfc3339(),
            ],
        );
        match res {
            Ok(_) => Ok(Some(job)),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Ok(None)
            }
            Err(e) => Err(StoreError::db(e)),
        }
    }

    /// Reclaim jobs stuck in `running` longer than `stale_for`.
    pub fn reclaim_stale_running(
        &self,
        kind: &str,
        stale_for: chrono::Duration,
    ) -> Result<usize, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        reclaim_stale_running_on(&conn, kind, Utc::now(), stale_for)
    }

    /// One transaction: close leaked sessions, skip disabled processors, reclaim
    /// stale `running` jobs for enabled workers. Idempotent.
    pub fn recover_after_unclean_shutdown(
        &self,
        policy: &RecoveryPolicy,
    ) -> Result<RecoveryReport, StoreError> {
        self.recover_after_unclean_shutdown_inner(policy, None)
    }

    fn recover_after_unclean_shutdown_inner(
        &self,
        policy: &RecoveryPolicy,
        fail_after: Option<&str>,
    ) -> Result<RecoveryReport, StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        let now = policy.now;
        let now_s = now.to_rfc3339();

        let sessions_closed = tx
            .execute(
                r#"UPDATE activity_sessions
                   SET status = 'closed',
                       ended_at = CASE
                         WHEN (
                           SELECT MAX(ts) FROM events
                           WHERE events.session_id = activity_sessions.id
                         ) IS NULL THEN started_at
                         WHEN (
                           SELECT MAX(ts) FROM events
                           WHERE events.session_id = activity_sessions.id
                         ) < started_at THEN started_at
                         WHEN (
                           SELECT MAX(ts) FROM events
                           WHERE events.session_id = activity_sessions.id
                         ) > ?1 THEN ?1
                         ELSE (
                           SELECT MAX(ts) FROM events
                           WHERE events.session_id = activity_sessions.id
                         )
                       END
                   WHERE status = 'open'"#,
                params![now_s],
            )
            .map_err(StoreError::db)?;

        if fail_after == Some("after_sessions") {
            return Err(StoreError::Other("injected recovery failure".into()));
        }

        let mut jobs_skipped = 0usize;
        for (kind, reason) in &policy.skip_kinds {
            let n = tx
                .execute(
                    r#"UPDATE jobs
                       SET status = 'skipped', last_error = ?1, updated_at = ?2
                       WHERE kind = ?3 AND status IN ('pending', 'running')"#,
                    params![reason, now_s, kind],
                )
                .map_err(StoreError::db)?;
            jobs_skipped += n;
        }

        let mut jobs_reclaimed = 0usize;
        for reclaim in &policy.reclaim_kinds {
            jobs_reclaimed +=
                reclaim_stale_running_on(&tx, &reclaim.kind, now, reclaim.stale_running)?;
        }

        tx.commit().map_err(StoreError::db)?;
        Ok(RecoveryReport {
            sessions_closed,
            jobs_reclaimed,
            jobs_skipped,
        })
    }

    #[cfg(test)]
    pub fn recover_after_unclean_shutdown_failing_after_sessions(
        &self,
        policy: &RecoveryPolicy,
    ) -> Result<RecoveryReport, StoreError> {
        self.recover_after_unclean_shutdown_inner(policy, Some("after_sessions"))
    }

    #[cfg(test)]
    pub fn test_set_job_row(
        &self,
        id: Uuid,
        status: &str,
        updated_at: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.execute(
            "UPDATE jobs SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![status, updated_at.to_rfc3339(), id.to_string()],
        )
        .map_err(StoreError::db)?;
        Ok(())
    }

    /// Prune completed or skipped background jobs updated prior to the specified cutoff.
    pub fn prune_completed_jobs(&self, cutoff: DateTime<Utc>) -> Result<usize, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let cutoff_str = cutoff.to_rfc3339();
        let count = conn
            .execute(
                "DELETE FROM jobs WHERE status IN ('done', 'skipped') AND updated_at < ?1",
                params![cutoff_str],
            )
            .map_err(StoreError::db)?;
        Ok(count)
    }

    /// Prune raw activity heartbeat samples captured prior to the cutoff.
    ///
    /// The 5s activity heartbeat produces one `activity_samples` row per tick.
    /// Those rows are the source of truth for the *current* interval only;
    /// keeping months of them makes the table (and its three indexes) grow
    /// without bound. Segments in `activity_segments` already carry the
    /// aggregated result, so dropping old samples loses no history.
    pub fn prune_activity_samples_before(&self, cutoff: DateTime<Utc>) -> Result<usize, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let cutoff_ms = cutoff.timestamp_millis();
        let count = conn
            .execute(
                "DELETE FROM activity_samples WHERE captured_ms < ?1",
                params![cutoff_ms],
            )
            .map_err(StoreError::db)?;
        Ok(count)
    }

    /// Prune heartbeat-derived activity segments started prior to the cutoff.
    ///
    /// Segments written by `materialize_activity_sample` carry the `sample:`
    /// prefix. They are an intermediate projection of the raw samples and are
    /// safe to drop once the underlying samples are pruned.
    pub fn prune_activity_segments_before(&self, cutoff: DateTime<Utc>) -> Result<usize, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        // Millisecond precision, matching how the heartbeat writes `started_at`
        // (`DateTime::from_timestamp_millis(..).to_rfc3339()`). The comparison
        // is a plain string comparison, so both sides must use the same
        // format for it to stay chronological.
        let cutoff_str = cutoff.to_rfc3339_opts(chrono::SecondsFormat::Millis, false);
        let count = conn
            .execute(
                "DELETE FROM activity_segments WHERE seg_id LIKE 'sample:%' AND started_at < ?1",
                params![cutoff_str],
            )
            .map_err(StoreError::db)?;
        Ok(count)
    }

    /// Drop activity sample identities that no live sample references any more.
    ///
    /// `activity_sample_identities` is keyed by the payload hash, so a single
    /// row backs many samples. Pruning old samples leaves those rows behind
    /// as pure garbage, and without this they accumulate forever.
    pub fn prune_orphan_activity_sample_identities(&self) -> Result<usize, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        // The foreign key check on delete looks for referencing rows in
        // `activity_samples` per removed row, and there is no index on
        // `identity_id` — that turns a small cleanup into a full table scan
        // per deleted row. The rows removed here are unreferenced by
        // definition, so the constraint cannot be violated; relax it for
        // this statement and restore it right after.
        conn.execute_batch("PRAGMA foreign_keys = OFF;")
            .map_err(StoreError::db)?;
        let deleted = conn.execute(
            "DELETE FROM activity_sample_identities WHERE id NOT IN (SELECT identity_id FROM activity_samples)",
            [],
        );
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(StoreError::db)?;
        deleted.map_err(StoreError::db)
    }

    /// Prune screenshot artifacts for events older than cutoff timestamp.
    /// Deduplication-safe: only deletes the on-disk blob file if no other artifact references it.
    pub fn prune_screenshot_artifacts_before(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<PruneArtifactsReport, StoreError> {
        let _blob_guard = self
            .blob_intake
            .lock()
            .map_err(|_| StoreError::Other("blob intake lock poisoned".into()))?;
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let cutoff_str = cutoff.to_rfc3339();

        let tx = conn.transaction().map_err(StoreError::db)?;
        let mut stmt = tx
            .prepare(
                r#"
                SELECT a.id, a.path, COALESCE(a.bytes, 0)
                FROM artifacts a
                JOIN events e ON a.event_id = e.id
                WHERE e.kind = 'screenshot.v1' AND e.ts < ?1
                ORDER BY e.ts ASC
                "#,
            )
            .map_err(StoreError::db)?;
        let artifact_rows: Vec<(String, String, u64)> = stmt
            .query_map(params![cutoff_str], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u64))
            })
            .map_err(StoreError::db)?
            .filter_map(|res| res.ok())
            .collect();
        drop(stmt);

        if artifact_rows.is_empty() {
            return Ok(PruneArtifactsReport::default());
        }

        let mut artifacts_pruned = 0;
        let mut blobs_deleted = 0;
        let mut bytes_reclaimed = 0;

        for (id, path, bytes) in artifact_rows {
            let other_refs: i64 = tx
                .query_row(
                    "SELECT COUNT(1) FROM artifacts WHERE path = ?1 AND id != ?2",
                    params![path, id],
                    |r| r.get(0),
                )
                .unwrap_or(0);

            tx.execute("DELETE FROM artifacts WHERE id = ?1", params![id])
                .map_err(StoreError::db)?;
            artifacts_pruned += 1;

            if other_refs == 0 {
                if self.blobs.delete_relative(&path).unwrap_or(false) {
                    blobs_deleted += 1;
                    bytes_reclaimed += bytes;
                }
            }
        }

        tx.commit().map_err(StoreError::db)?;

        Ok(PruneArtifactsReport {
            artifacts_pruned,
            blobs_deleted,
            bytes_reclaimed,
        })
    }

    /// Enforce maximum blob storage quota (in bytes). Prunes oldest screenshot artifacts if over quota.
    pub fn enforce_blob_retention_quota(
        &self,
        max_blob_bytes: u64,
    ) -> Result<PruneArtifactsReport, StoreError> {
        if max_blob_bytes == 0 {
            return Ok(PruneArtifactsReport::default());
        }
        let current_bytes = self.blobs.total_bytes()?;
        if current_bytes <= max_blob_bytes {
            return Ok(PruneArtifactsReport::default());
        }

        let _blob_guard = self
            .blob_intake
            .lock()
            .map_err(|_| StoreError::Other("blob intake lock poisoned".into()))?;
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;

        let target_bytes = (max_blob_bytes as f64 * 0.9) as u64;
        let mut total_reclaimed = 0u64;
        let mut artifacts_pruned = 0usize;
        let mut blobs_deleted = 0usize;

        loop {
            let now_bytes = self.blobs.total_bytes()?;
            if now_bytes <= target_bytes {
                break;
            }

            let tx = conn.transaction().map_err(StoreError::db)?;
            let mut stmt = tx
                .prepare(
                    r#"
                    SELECT a.id, a.path, COALESCE(a.bytes, 0)
                    FROM artifacts a
                    JOIN events e ON a.event_id = e.id
                    WHERE e.kind = 'screenshot.v1'
                    ORDER BY e.ts ASC
                    LIMIT 200
                    "#,
                )
                .map_err(StoreError::db)?;
            let rows: Vec<(String, String, u64)> = stmt
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u64))
                })
                .map_err(StoreError::db)?
                .filter_map(|res| res.ok())
                .collect();
            drop(stmt);

            if rows.is_empty() {
                tx.commit().map_err(StoreError::db)?;
                break;
            }

            for (id, path, bytes) in &rows {
                let other_refs: i64 = tx
                    .query_row(
                        "SELECT COUNT(1) FROM artifacts WHERE path = ?1 AND id != ?2",
                        params![path, id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);

                tx.execute("DELETE FROM artifacts WHERE id = ?1", params![id])
                    .map_err(StoreError::db)?;
                artifacts_pruned += 1;

                if other_refs == 0 {
                    if self.blobs.delete_relative(path).unwrap_or(false) {
                        blobs_deleted += 1;
                        total_reclaimed += bytes;
                    }
                }
            }
            tx.commit().map_err(StoreError::db)?;
        }

        Ok(PruneArtifactsReport {
            artifacts_pruned,
            blobs_deleted,
            bytes_reclaimed: total_reclaimed,
        })
    }

    /// Optimize SQLite full-text search index (ocr_fts).
    pub fn optimize_fts(&self) -> Result<(), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let _ = conn.execute("INSERT INTO ocr_fts(ocr_fts) VALUES('optimize')", []);
        Ok(())
    }

    /// On-disk bytes of the whole data directory (blobs + meta + caches + logs).
    /// This is what a disk-usage tool would report for `$data_dir`.
    pub fn data_dir_usage(&self) -> Result<u64, StoreError> {
        crate::blob::directory_size_bytes(&self.data_dir)
    }

    /// Enforce a hard cap on the whole data directory. Trim order:
    /// 1. oldest media artifacts across all kinds (dedup-safe),
    /// 2. oldest metadata (derived bodies → OCR docs → events) older than
    ///    `metadata_min_age_days`, so recent history stays searchable,
    /// 3. one VACUUM when freed pages are worth reclaiming.
    pub fn enforce_total_retention_quota(
        &self,
        max_total_bytes: u64,
        metadata_min_age_days: u32,
    ) -> Result<TotalQuotaReport, StoreError> {
        let mut report = TotalQuotaReport::default();
        let initial_usage = self.data_dir_usage()?;
        report.final_usage_bytes = initial_usage;
        if max_total_bytes == 0 {
            report.quota_met = true;
            return Ok(report);
        }
        let target_bytes = max_total_bytes.saturating_mul(9) / 10;

        // --- Tier 1: oldest media first, any artifact kind ---
        // Reclaimed bytes are tracked incrementally; re-walking a 50k-file
        // blob tree for every 200-row batch would dominate the pass.
        let mut estimated_usage = initial_usage;
        loop {
            if estimated_usage <= target_bytes {
                break;
            }
            let free_needed = estimated_usage - target_bytes;
            let freed = self.trim_media_batch(free_needed, &mut report)?;
            if freed == 0 {
                break;
            }
            estimated_usage = estimated_usage.saturating_sub(freed);
        }

        // --- Tier 2: oldest metadata, beyond the freshness floor ---
        if estimated_usage > target_bytes {
            let cutoff = Utc::now() - chrono::Duration::days(metadata_min_age_days as i64);
            for _ in 0..1000 {
                let freed = self.trim_metadata_batch(cutoff, &mut report)?;
                if freed == 0 {
                    break;
                }
                estimated_usage = estimated_usage.saturating_sub(freed);
                if estimated_usage <= target_bytes {
                    break;
                }
            }
        }

        // --- Tier 3: hand freed pages back to the OS ---
        if estimated_usage > target_bytes || self.freelist_bytes()? >= 512 * 1024 {
            let started = std::time::Instant::now();
            {
                let conn = self
                    .conn
                    .lock()
                    .map_err(|_| StoreError::Other("lock poisoned".into()))?;
                conn.execute_batch("VACUUM")
                    .map_err(StoreError::db)
                    .map_err(|e| {
                        tracing::warn!("quota VACUUM failed: {e}");
                        e
                    })
                    .ok();
            }
            report.vacuumed = true;
            tracing::info!(elapsed_ms = started.elapsed().as_millis() as u64, "quota VACUUM done");
        }

        // Fold the WAL back in so the final measurement reflects real disk use.
        {
            let conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Other("lock poisoned".into()))?;
            let _ = conn.execute("PRAGMA wal_checkpoint(TRUNCATE)", []);
        }

        report.final_usage_bytes = self.data_dir_usage()?;
        report.quota_met = report.final_usage_bytes <= max_total_bytes;
        Ok(report)
    }

    /// Delete the oldest media artifact batch, stopping as soon as
    /// `free_needed` bytes are reached so newer media survives. Returns
    /// estimated bytes reclaimed (0 when no media remains).
    fn trim_media_batch(
        &self,
        free_needed: u64,
        report: &mut TotalQuotaReport,
    ) -> Result<u64, StoreError> {
        let _blob_guard = self
            .blob_intake
            .lock()
            .map_err(|_| StoreError::Other("blob intake lock poisoned".into()))?;
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        // BEGIN IMMEDIATE: the desktop shell (and OCR helper) hold their own
        // connections, and a DEFERRED read-then-write upgrade fails outright
        // with SQLITE_BUSY_SNAPSHOT when they write between our batches.
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(StoreError::db)?;
        let mut stmt = tx
            .prepare(
                r#"
                SELECT a.id, a.path, COALESCE(a.bytes, 0)
                FROM artifacts a
                JOIN events e ON a.event_id = e.id
                ORDER BY e.ts ASC
                LIMIT 200
                "#,
            )
            .map_err(StoreError::db)?;
        let rows: Vec<(String, String, u64)> = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u64))
            })
            .map_err(StoreError::db)?
            .filter_map(|res| res.ok())
            .collect();
        drop(stmt);

        if rows.is_empty() {
            tx.commit().map_err(StoreError::db)?;
            return Ok(0);
        }

        let mut freed = 0_u64;
        for (id, path, bytes) in &rows {
            if freed >= free_needed {
                break;
            }
            let other_refs: i64 = tx
                .query_row(
                    "SELECT COUNT(1) FROM artifacts WHERE path = ?1 AND id != ?2",
                    params![path, id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            tx.execute("DELETE FROM artifacts WHERE id = ?1", params![id])
                .map_err(StoreError::db)?;
            report.artifacts_pruned += 1;
            if other_refs == 0 {
                let on_disk = self
                    .blobs
                    .read_file_size(path)
                    .unwrap_or(None)
                    .unwrap_or(*bytes);
                if self.blobs.delete_relative(path).unwrap_or(false) {
                    report.blobs_deleted += 1;
                    freed = freed.saturating_add(on_disk);
                }
            }
        }
        tx.commit().map_err(StoreError::db)?;
        report.media_bytes_reclaimed =
            report.media_bytes_reclaimed.saturating_add(freed);
        Ok(freed)
    }

    /// Delete one oldest-first metadata batch (derived → OCR docs → events).
    /// Rows are counted in `report`; the DB page freelist delta estimates the
    /// bytes that a later VACUUM will hand back to the OS.
    fn trim_metadata_batch(
        &self,
        cutoff: DateTime<Utc>,
        report: &mut TotalQuotaReport,
    ) -> Result<u64, StoreError> {
        let cutoff_str = cutoff.to_rfc3339();
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(StoreError::db)?;
        let freelist_before: i64 = tx
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap_or(0);

        // One snapshot: the same oldest events feed all three deletes, so no
        // derived/ocr row is orphaned behind its event row.
        let ids: Vec<String> = {
            let mut stmt = tx
                .prepare("SELECT id FROM events WHERE ts < ?1 ORDER BY ts, id LIMIT 500")
                .map_err(StoreError::db)?;
            let rows = stmt
                .query_map(params![cutoff_str], |r| r.get::<_, String>(0))
                .map_err(StoreError::db)?
                .filter_map(|res| res.ok())
                .collect::<Vec<_>>();
            drop(stmt);
            rows
        };
        if ids.is_empty() {
            tx.commit().map_err(StoreError::db)?;
            return Ok(0);
        }

        let mut derived = 0_usize;
        let mut ocr = 0_usize;
        let mut events = 0_usize;
        for id in &ids {
            derived += tx
                .execute("DELETE FROM derived WHERE event_id = ?1", params![id])
                .map_err(StoreError::db)?;
            ocr += tx
                .execute("DELETE FROM ocr_docs WHERE event_id = ?1", params![id])
                .map_err(StoreError::db)?;
            events += tx
                .execute("DELETE FROM events WHERE id = ?1", params![id])
                .map_err(StoreError::db)?;
        }
        report.derived_pruned += derived;
        report.ocr_docs_pruned += ocr;
        report.events_pruned += events;
        tx.commit().map_err(StoreError::db)?;

        // Same connection, now idle after commit: read the freelist delta that
        // estimates what the closing VACUUM will return to the OS.
        let freelist_after: i64 = conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap_or(freelist_before);
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap_or(4096);
        drop(conn);

        let freed = (freelist_after.saturating_sub(freelist_before)).max(0) as u64
            * page_size.max(0) as u64;
        // Guarantee loop progress even when freed pages are immediately reused
        // (legacy non-auto_vacuum databases): one batch is one unit of work.
        Ok(freed.max(if derived + ocr + events > 0 { 1 } else { 0 }))
    }

    fn freelist_bytes(&self) -> Result<u64, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let pages: i64 = conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap_or(0);
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap_or(4096);
        Ok(pages.max(0) as u64 * page_size.max(0) as u64)
    }

    /// Delete blob files with no artifacts row (left behind by a crash between
    /// blob write and commit) and stale `tmp/*.part` files. Files touched
    /// within the last hour are left alone so an in-flight write is never
    /// removed.
    pub fn sweep_orphan_blobs(&self) -> Result<OrphanSweepReport, StoreError> {
        self.sweep_orphan_blobs_with_max_age(std::time::Duration::from_secs(3600))
    }

    /// [`Self::sweep_orphan_blobs`] with an explicit freshness threshold.
    pub fn sweep_orphan_blobs_with_max_age(
        &self,
        max_age: std::time::Duration,
    ) -> Result<OrphanSweepReport, StoreError> {
        let _blob_guard = self
            .blob_intake
            .lock()
            .map_err(|_| StoreError::Other("blob intake lock poisoned".into()))?;
        let referenced: HashSet<String> = {
            let conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Other("lock poisoned".into()))?;
            let mut stmt = conn
                .prepare("SELECT DISTINCT path FROM artifacts")
                .map_err(StoreError::db)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(StoreError::db)?
                .filter_map(|res| res.ok())
                .collect();
            rows
        };

        let mut report = OrphanSweepReport::default();
        let (files, bytes) = sweep_orphans_in_dir(
            &self.data_dir.join("blobs"),
            &self.data_dir,
            &referenced,
            max_age,
        );
        report.files_deleted += files;
        report.bytes_reclaimed += bytes;
        sweep_stale_tmp(&self.data_dir.join("tmp"), max_age, &mut report);
        Ok(report)
    }


    /// Perform database maintenance with default retention policy.
    pub fn maintenance(&self) -> Result<StoreMaintenanceReport, StoreError> {
        self.maintenance_with_retention(&lumen_config::RetentionConfig::default())
    }

    /// Perform database maintenance according to the specified retention policy:
    /// 1. Checkpoint WAL (PASSIVE)
    /// 2. Prune done/skipped jobs older than `jobs_retention_hours`
    /// 3. Prune activity heartbeat samples/segments older than
    ///    `activity_samples_retention_days`
    /// 4. Prune screenshot artifacts older than `screenshot_retention_days`
    /// 5. Enforce `max_blob_mb` quota if exceeded
    /// 6. Enforce `max_total_mb` whole-directory quota (media → metadata → vacuum)
    /// 7. Sweep orphan blobs
    /// 8. Optimize FTS index
    /// 9. Incremental vacuum to reclaim pages
    pub fn maintenance_with_retention(
        &self,
        retention: &lumen_config::RetentionConfig,
    ) -> Result<StoreMaintenanceReport, StoreError> {
        let (busy, log, ckpt) = {
            let conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Other("lock poisoned".into()))?;
            let (b, l, c): (i32, i32, i32) = conn
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .map_err(StoreError::db)?;
            (b, l, c)
        };

        let mut jobs_pruned = 0;
        let mut artifacts_pruned = 0;
        let mut blobs_deleted = 0;
        let mut bytes_reclaimed = 0;
        let mut metadata_pruned = 0;
        let mut events_pruned = 0;
        let mut orphans_deleted = 0;
        let mut total_quota_met = true;

        if retention.auto_prune {
            if retention.jobs_retention_hours > 0 {
                let cutoff =
                    Utc::now() - chrono::Duration::hours(retention.jobs_retention_hours as i64);
                if let Ok(n) = self.prune_completed_jobs(cutoff) {
                    jobs_pruned = n;
                }
            }

            // Raw 5s activity heartbeats and the segments derived from them
            // grow the database without bound: a single day of use adds
            // ~17k sample rows. Drop both once they are older than the
            // configured retention window; `activity_segments` keeps the
            // aggregated per-app history that the UI reads.
            if retention.activity_samples_retention_days > 0 {
                let cutoff =
                    Utc::now() - chrono::Duration::days(retention.activity_samples_retention_days as i64);
                if let Ok(n) = self.prune_activity_segments_before(cutoff) {
                    metadata_pruned += n;
                }
                if let Ok(n) = self.prune_activity_samples_before(cutoff) {
                    metadata_pruned += n;
                }
                // Runs after the samples are gone, so the identities they
                // referenced are now unreferenced.
                if let Ok(n) = self.prune_orphan_activity_sample_identities() {
                    metadata_pruned += n;
                }
            }

            if retention.screenshot_retention_days > 0 {
                let cutoff =
                    Utc::now() - chrono::Duration::days(retention.screenshot_retention_days as i64);
                if let Ok(rep) = self.prune_screenshot_artifacts_before(cutoff) {
                    artifacts_pruned += rep.artifacts_pruned;
                    blobs_deleted += rep.blobs_deleted;
                    bytes_reclaimed += rep.bytes_reclaimed;
                }
            }

            if retention.max_blob_mb > 0 {
                let max_bytes = retention.max_blob_mb.saturating_mul(1024 * 1024);
                if let Ok(rep) = self.enforce_blob_retention_quota(max_bytes) {
                    artifacts_pruned += rep.artifacts_pruned;
                    blobs_deleted += rep.blobs_deleted;
                    bytes_reclaimed += rep.bytes_reclaimed;
                }
            }

            if retention.max_total_mb > 0 {
                let max_bytes = retention.max_total_mb.saturating_mul(1024 * 1024);
                match self.enforce_total_retention_quota(max_bytes, retention.metadata_min_age_days)
                {
                    Ok(rep) => {
                        artifacts_pruned += rep.artifacts_pruned;
                        blobs_deleted += rep.blobs_deleted;
                        bytes_reclaimed += rep.media_bytes_reclaimed;
                        metadata_pruned = rep.derived_pruned + rep.ocr_docs_pruned;
                        events_pruned = rep.events_pruned;
                        total_quota_met = rep.quota_met;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "total quota trim failed");
                        total_quota_met = false;
                    }
                }
            }
        }

        if let Ok(rep) = self.sweep_orphan_blobs() {
            orphans_deleted = rep.files_deleted;
            bytes_reclaimed += rep.bytes_reclaimed;
        }

        let fts_optimized = self.optimize_fts().is_ok();

        let (page_count, page_size, freelist_count) = {
            let conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Other("lock poisoned".into()))?;
            let _ = conn.execute("PRAGMA incremental_vacuum(500)", []);
            let _ = conn.execute("PRAGMA wal_checkpoint(TRUNCATE)", []);
            let pc: i64 = conn
                .query_row("PRAGMA page_count", [], |r| r.get(0))
                .unwrap_or(0);
            let ps: i64 = conn
                .query_row("PRAGMA page_size", [], |r| r.get(0))
                .unwrap_or(4096);
            let fc: i64 = conn
                .query_row("PRAGMA freelist_count", [], |r| r.get(0))
                .unwrap_or(0);
            (pc, ps, fc)
        };

        let data_dir_bytes = self.data_dir_usage().unwrap_or(0);

        Ok(StoreMaintenanceReport {
            checkpoint_busy: busy,
            checkpoint_log: log,
            checkpoint_checkpointed: ckpt,
            page_count,
            page_size,
            freelist_count,
            jobs_pruned,
            artifacts_pruned,
            blobs_deleted,
            bytes_reclaimed,
            fts_optimized,
            metadata_pruned,
            events_pruned,
            orphans_deleted,
            total_quota_met,
            data_dir_bytes,
        })
    }

    #[cfg(test)]
    pub fn busy_timeout_ms(&self) -> Result<i64, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .map_err(StoreError::db)
    }

    /// Claim pending jobs that are due (`available_at` null or <= now).
    pub fn claim_pending_jobs(
        &self,
        kind: &str,
        limit: usize,
    ) -> Result<Vec<JobRecord>, StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        let mut stmt = tx
            .prepare(
                r#"SELECT id, event_id, kind, status, attempts, last_error, updated_at, available_at
                   FROM jobs
                   WHERE status = 'pending' AND kind = ?1
                     AND (available_at IS NULL OR available_at <= ?2)
                   ORDER BY available_at ASC, updated_at ASC
                   LIMIT ?3"#,
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![kind, now_s, limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .map_err(StoreError::db)?;
        let mut claimed = Vec::new();
        for r in rows {
            let (id, event_id, kind, attempts, last_error, _, _) = r.map_err(StoreError::db)?;
            let changed = tx
                .execute(
                    r#"UPDATE jobs SET status = 'running', attempts = attempts + 1, updated_at = ?1
                       WHERE id = ?2 AND status = 'pending'"#,
                    params![now_s, id],
                )
                .map_err(StoreError::db)?;
            if changed == 0 {
                continue;
            }
            claimed.push(JobRecord {
                id: parse_uuid(id)?,
                event_id: parse_uuid(event_id)?,
                kind,
                status: JobStatus::Running,
                attempts: attempts + 1,
                last_error,
                updated_at: now,
                available_at: Some(now),
            });
        }
        drop(stmt);
        tx.commit().map_err(StoreError::db)?;
        Ok(claimed)
    }

    pub fn complete_job(
        &self,
        job_id: Uuid,
        status: JobStatus,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        self.complete_job_at(job_id, status, error, None)
    }

    /// Complete or re-queue with optional `available_at` (for pending retry backoff).
    pub fn complete_job_at(
        &self,
        job_id: Uuid,
        status: JobStatus,
        error: Option<&str>,
        available_at: Option<DateTime<Utc>>,
    ) -> Result<(), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let now = Utc::now();
        conn.execute(
            r#"UPDATE jobs SET status = ?1, last_error = ?2, updated_at = ?3, available_at = ?4
               WHERE id = ?5"#,
            params![
                status.as_str(),
                error,
                now.to_rfc3339(),
                available_at.or(Some(now)).map(|t| t.to_rfc3339()),
                job_id.to_string()
            ],
        )
        .map_err(StoreError::db)?;
        Ok(())
    }

    /// Insert or replace derived body for (event_id, kind).
    /// When `kind == "ocr.v1"`, also upserts searchable `ocr_docs` + FTS.
    pub fn insert_derived(
        &self,
        event_id: Uuid,
        kind: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<Uuid, StoreError> {
        let kind = kind.into();
        let body = body.into();
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        let existing: Option<String> = tx
            .query_row(
                r#"SELECT id FROM derived WHERE event_id = ?1 AND kind = ?2"#,
                params![event_id.to_string(), kind],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::db)?;
        let id = if let Some(e) = existing {
            let id = parse_uuid(e)?;
            tx.execute(
                r#"UPDATE derived SET body = ?1, created_at = ?2 WHERE id = ?3"#,
                params![body, Utc::now().to_rfc3339(), id.to_string()],
            )
            .map_err(StoreError::db)?;
            id
        } else {
            let id = Uuid::new_v4();
            tx.execute(
                r#"INSERT INTO derived (id, event_id, kind, body, created_at) VALUES (?1, ?2, ?3, ?4, ?5)"#,
                params![
                    id.to_string(),
                    event_id.to_string(),
                    kind,
                    body,
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(StoreError::db)?;
            id
        };

        // Index OCR + ASR + rule summaries into the same FTS surface.
        if kind == "ocr.v1" || kind == "transcript.v1" || kind == "summary.v1" || kind == "ax.v1" {
            upsert_ocr_doc_tx(&tx, event_id, &body)?;
        }
        tx.commit().map_err(StoreError::db)?;
        Ok(id)
    }

    /// Full-text search over OCR documents.
    ///
    /// Uses FTS5 when available; falls back to LIKE for short tokens (trigram
    /// needs ≥3 chars) or when FTS returns no hits.
    pub fn search_ocr(&self, query: &str, limit: usize) -> Result<Vec<OcrSearchHit>, StoreError> {
        let fts_q = sanitize_fts_query(query);
        let like_q = like_pattern(query);
        if fts_q.is_empty() && like_q.is_none() {
            return Ok(vec![]);
        }
        let limit = limit.clamp(1, 200);
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;

        let fts_ok = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='ocr_fts'",
                [],
                |_| Ok(1i32),
            )
            .optional()
            .map_err(StoreError::db)?
            .is_some();

        if fts_ok && !fts_q.is_empty() {
            let sql = r#"
                SELECT d.event_id, d.session_id, d.event_ts, d.confidence, d.text,
                       snippet(ocr_fts, 0, '「', '」', '…', 16) AS snip
                FROM ocr_fts
                JOIN ocr_docs d ON d.id = ocr_fts.rowid
                WHERE ocr_fts MATCH ?1
                ORDER BY bm25(ocr_fts)
                LIMIT ?2
            "#;
            match conn.prepare(sql) {
                Ok(mut stmt) => {
                    let rows = stmt.query_map(params![fts_q, limit as i64], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, f64>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, String>(5)?,
                        ))
                    });
                    if let Ok(rows) = rows {
                        let mut out = Vec::new();
                        let mut ok = true;
                        for r in rows {
                            match r {
                                Ok((eid, sid, ets, conf, text, snip)) => match parse_uuid(eid) {
                                    Ok(event_id) => out.push(OcrSearchHit {
                                        event_id,
                                        session_id: sid.and_then(|s| Uuid::parse_str(&s).ok()),
                                        event_ts: ets.and_then(|s| {
                                            DateTime::parse_from_rfc3339(&s)
                                                .ok()
                                                .map(|d| d.with_timezone(&Utc))
                                        }),
                                        confidence: conf,
                                        snippet: snip,
                                        text_preview: preview_text(&text, 240),
                                    }),
                                    Err(_) => ok = false,
                                },
                                Err(_) => ok = false,
                            }
                        }
                        if ok && !out.is_empty() {
                            return Ok(out);
                        }
                    }
                }
                Err(_) => { /* fall through to LIKE */ }
            }
        }

        // LIKE fallback (short CJK, FTS miss, or FTS unavailable).
        let Some(like) = like_q else {
            return Ok(vec![]);
        };
        let mut stmt = conn
            .prepare(
                r#"SELECT event_id, session_id, event_ts, confidence, text
                   FROM ocr_docs WHERE text LIKE ?1 ESCAPE '\'
                   ORDER BY updated_at DESC LIMIT ?2"#,
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![like, limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(StoreError::db)?;
        let mut out = Vec::new();
        for r in rows {
            let (eid, sid, ets, conf, text) = r.map_err(StoreError::db)?;
            out.push(OcrSearchHit {
                event_id: parse_uuid(eid)?,
                session_id: sid.and_then(|s| Uuid::parse_str(&s).ok()),
                event_ts: ets.and_then(|s| {
                    DateTime::parse_from_rfc3339(&s)
                        .ok()
                        .map(|d| d.with_timezone(&Utc))
                }),
                confidence: conf,
                snippet: preview_text(&text, 120),
                text_preview: preview_text(&text, 240),
            });
        }
        Ok(out)
    }

    /// Rebuild ocr_docs/FTS from derived `ocr.v1` and `transcript.v1` rows.
    pub fn reindex_ocr_docs(&self) -> Result<usize, StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        // Collect first so we never nest statements on the same connection.
        let derived: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare(
                    r#"SELECT event_id, body FROM derived
                       WHERE kind IN ('ocr.v1', 'transcript.v1', 'summary.v1')"#,
                )
                .map_err(StoreError::db)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(StoreError::db)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(StoreError::db)?);
            }
            out
        };

        let tx = conn.transaction().map_err(StoreError::db)?;
        tx.execute_batch("DELETE FROM ocr_docs;")
            .map_err(StoreError::db)?;
        // Contentless/external FTS rebuild (ignore if FTS unavailable).
        let _ = tx.execute_batch("INSERT INTO ocr_fts(ocr_fts) VALUES('delete-all');");
        let mut n = 0usize;
        for (eid, body) in derived {
            let event_id = parse_uuid(eid)?;
            upsert_ocr_doc_tx(&tx, event_id, &body)?;
            n += 1;
        }
        tx.commit().map_err(StoreError::db)?;
        Ok(n)
    }

    pub fn ocr_doc_count(&self) -> Result<usize, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let n: i64 = conn
            .query_row("SELECT COUNT(1) FROM ocr_docs", [], |r| r.get(0))
            .map_err(StoreError::db)?;
        Ok(n as usize)
    }

    /// Most recent OCR texts (newest first), each truncated to `max_chars`.
    /// Feeds the assistant's <attached-screen-ocr> context block.
    pub fn latest_ocr_texts(
        &self,
        limit: usize,
        max_chars: usize,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                "SELECT text FROM ocr_docs WHERE event_ts IS NOT NULL \
                 ORDER BY event_ts DESC LIMIT ?1",
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                let t: String = r.get(0)?;
                Ok(t)
            })
            .map_err(StoreError::db)?;
        let mut out = Vec::new();
        for r in rows {
            let t = r.map_err(StoreError::db)?;
            let cut: String = t.chars().take(max_chars).collect();
            if !cut.trim().is_empty() {
                out.push(cut);
            }
        }
        Ok(out)
    }

    /// Count overview records whose event timestamps fall within an inclusive
    /// local-date range.
    pub fn overview_range_counts(
        &self,
        from_day: &str,
        to_day: &str,
    ) -> Result<(usize, usize, usize), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM events WHERE date(ts,'localtime') BETWEEN ?1 AND ?2",
                params![from_day, to_day],
                |row| row.get(0),
            )
            .map_err(StoreError::db)?;
        let audio_events: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM events
                 WHERE kind = ?1 AND date(ts,'localtime') BETWEEN ?2 AND ?3",
                params![lumen_types::event_kind::AUDIO_CHUNK_V1, from_day, to_day],
                |row| row.get(0),
            )
            .map_err(StoreError::db)?;
        let ocr_docs: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM ocr_docs d
                 JOIN events e ON e.id = d.event_id
                 WHERE date(e.ts,'localtime') BETWEEN ?1 AND ?2",
                params![from_day, to_day],
                |row| row.get(0),
            )
            .map_err(StoreError::db)?;
        Ok((events as usize, ocr_docs as usize, audio_events as usize))
    }

    pub fn has_derived(&self, event_id: Uuid, kind: &str) -> Result<bool, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let n: i64 = conn
            .query_row(
                r#"SELECT COUNT(1) FROM derived WHERE event_id = ?1 AND kind = ?2"#,
                params![event_id.to_string(), kind],
                |r| r.get(0),
            )
            .map_err(StoreError::db)?;
        Ok(n > 0)
    }

    /// Mark pending/running jobs of `kind` as skipped (processor unavailable).
    pub fn skip_pending_jobs(&self, kind: &str, reason: &str) -> Result<usize, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let n = conn
            .execute(
                r#"UPDATE jobs
                   SET status = 'skipped', last_error = ?1, updated_at = ?2
                   WHERE kind = ?3 AND status IN ('pending', 'running')"#,
                params![reason, Utc::now().to_rfc3339(), kind],
            )
            .map_err(StoreError::db)?;
        Ok(n)
    }

    pub fn job_counts_by_status(&self, kind: &str) -> Result<Vec<(String, i64)>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(r#"SELECT status, COUNT(1) FROM jobs WHERE kind = ?1 GROUP BY status"#)
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![kind], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(StoreError::db)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(StoreError::db)?);
        }
        Ok(out)
    }

    pub fn list_derived_for_event(
        &self,
        event_id: Uuid,
    ) -> Result<Vec<(Uuid, String, String)>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                r#"SELECT id, kind, body FROM derived WHERE event_id = ?1 ORDER BY created_at ASC"#,
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![event_id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(StoreError::db)?;
        let mut out = Vec::new();
        for r in rows {
            let (id, kind, body) = r.map_err(StoreError::db)?;
            out.push((parse_uuid(id)?, kind, body));
        }
        Ok(out)
    }

    /// Events of one session joined with a derived doc kind, oldest first.
    ///
    /// Used by transcript export: `audio_chunk.v1` events + their
    /// `transcript.v1` bodies. Chunks without that derived doc (silence,
    /// pending/failed ASR) are not returned — the export timeline keeps a
    /// hole there instead.
    pub fn list_session_derived(
        &self,
        session_id: Uuid,
        event_kind: &str,
        derived_kind: &str,
    ) -> Result<Vec<SessionDerivedRow>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                r#"SELECT e.id, e.ts, e.payload, d.body
                   FROM events e
                   JOIN derived d ON d.event_id = e.id AND d.kind = ?3
                   WHERE e.session_id = ?1 AND e.kind = ?2
                   ORDER BY e.ts ASC, e.rowid ASC"#,
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(
                params![session_id.to_string(), event_kind, derived_kind],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .map_err(StoreError::db)?;
        let mut out = Vec::new();
        for r in rows {
            let (id, ts, payload, body) = r.map_err(StoreError::db)?;
            out.push(SessionDerivedRow {
                event_id: parse_uuid(id)?,
                ts: parse_ts(ts)?,
                payload: serde_json::from_str(&payload).unwrap_or(serde_json::json!({})),
                body,
            });
        }
        Ok(out)
    }

    /// Enriched timeline for product UI (newest first).
    pub fn list_timeline(&self, q: TimelineQuery) -> Result<Vec<TimelineItem>, StoreError> {
        let limit = q.limit.clamp(1, 500);
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut sql = String::from(
            r#"SELECT e.id, e.source, e.kind, e.ts, e.session_id, e.payload,
                      a.media_type, a.path, a.bytes,
                      d.kind AS dkind, d.body AS dbody
               FROM events e
               LEFT JOIN artifacts a ON a.event_id = e.id AND a.ordinal = 0
               LEFT JOIN derived d ON d.event_id = e.id
                 AND d.kind IN ('ocr.v1', 'transcript.v1', 'summary.v1')
               WHERE 1=1"#,
        );
        let mut binds: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        if let Some(since) = q.since {
            sql.push_str(" AND e.ts >= ?");
            binds.push(Box::new(since.to_rfc3339()));
        }
        if let Some(until) = q.until {
            sql.push_str(" AND e.ts <= ?");
            binds.push(Box::new(until.to_rfc3339()));
        }
        if !q.kind_contains.trim().is_empty() {
            sql.push_str(" AND e.kind LIKE ?");
            binds.push(Box::new(format!("%{}%", q.kind_contains.trim())));
        }
        sql.push_str(" ORDER BY e.ts DESC, e.rowid DESC LIMIT ?");
        binds.push(Box::new(limit as i64));

        // Prefer ocr/transcript over picking arbitrary derived when multiple — query may return
        // multiple rows per event; collapse in Rust.
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            binds.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql).map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params_ref.as_slice(), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, Option<String>>(10)?,
                ))
            })
            .map_err(StoreError::db)?;

        use std::collections::HashMap;
        let mut by_id: HashMap<String, TimelineItem> = HashMap::new();
        let mut order: Vec<String> = Vec::new();

        for r in rows {
            let (
                id_s,
                source_json,
                kind,
                ts_s,
                session_s,
                payload_s,
                media,
                path,
                bytes,
                dkind,
                dbody,
            ) = r.map_err(StoreError::db)?;
            if !by_id.contains_key(&id_s) {
                order.push(id_s.clone());
                let source: String = serde_json::from_str(&source_json)
                    .map(|v: serde_json::Value| match v {
                        serde_json::Value::String(s) => s,
                        other => other.to_string().trim_matches('"').to_string(),
                    })
                    .unwrap_or(source_json);
                let payload: serde_json::Value =
                    serde_json::from_str(&payload_s).unwrap_or(serde_json::json!({}));
                let app_name = payload
                    .get("app_name")
                    .or_else(|| payload.get("app"))
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                let window_title = payload
                    .get("window_title")
                    .or_else(|| payload.get("title"))
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
                let window_title_missing_reason = payload
                    .get("window_title_missing_reason")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
                by_id.insert(
                    id_s.clone(),
                    TimelineItem {
                        id: parse_uuid(&id_s)?,
                        source,
                        kind,
                        ts: parse_ts(&ts_s)?,
                        session_id: session_s.and_then(|s| Uuid::parse_str(&s).ok()),
                        app_name,
                        window_title,
                        window_title_missing_reason,
                        text_preview: None,
                        text_kind: None,
                        media_type: media,
                        artifact_path: path,
                        artifact_bytes: bytes.map(|b| b as u64),
                    },
                );
            }
            if let (Some(dk), Some(body)) = (dkind, dbody) {
                if let Some(item) = by_id.get_mut(&id_s) {
                    // Prefer ocr/transcript; summary only if nothing else.
                    let prefer = matches!(dk.as_str(), "ocr.v1" | "transcript.v1")
                        || item.text_preview.is_none();
                    if prefer {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                            if let Some(t) = v.get("text").and_then(|x| x.as_str()) {
                                let preview = preview_text(t, 280);
                                if !preview.is_empty() {
                                    item.text_preview = Some(preview);
                                    item.text_kind = Some(dk);
                                }
                            }
                        }
                    }
                }
            }
        }

        let app_filter = q.app_contains.trim().to_lowercase();
        let mut out: Vec<TimelineItem> = order
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .filter(|item| {
                if app_filter.is_empty() {
                    return true;
                }
                let app = item.app_name.as_deref().unwrap_or("").to_lowercase();
                let title = item.window_title.as_deref().unwrap_or("").to_lowercase();
                let text = item.text_preview.as_deref().unwrap_or("").to_lowercase();
                app.contains(&app_filter)
                    || title.contains(&app_filter)
                    || text.contains(&app_filter)
            })
            .collect();
        // Already newest-first from SQL; re-sort after filter keep order
        Ok(out.drain(..).take(limit).collect())
    }

    /// Absolute path for a relative artifact path under data_dir.
    pub fn resolve_artifact_path(&self, relative: &str) -> std::path::PathBuf {
        self.data_dir.join(relative)
    }

    /// Build a simple day summary from stored events (rule-based, no LLM).
    pub fn build_day_summary_body(&self, day: &str) -> Result<String, StoreError> {
        // day = YYYY-MM-DD
        let since = format!("{day}T00:00:00+00:00");
        let until = format!("{day}T23:59:59.999999999+00:00");
        let since_dt = DateTime::parse_from_rfc3339(&since)
            .map(|d| d.with_timezone(&Utc))
            .map_err(|e| StoreError::Other(format!("day: {e}")))?;
        let until_dt = DateTime::parse_from_rfc3339(&until)
            .map(|d| d.with_timezone(&Utc))
            .map_err(|e| StoreError::Other(format!("day: {e}")))?;
        let items = self.list_timeline(TimelineQuery {
            limit: 500,
            since: Some(since_dt),
            until: Some(until_dt),
            ..Default::default()
        })?;
        let mut shots = 0usize;
        let mut audio = 0usize;
        let mut samples: Vec<String> = Vec::new();
        for it in &items {
            if it.kind.contains("screenshot") {
                shots += 1;
            }
            if it.kind.contains("audio") {
                audio += 1;
            }
            if let Some(t) = &it.text_preview {
                if samples.len() < 8 && t.chars().count() > 8 {
                    samples.push(t.clone());
                }
            }
        }

        // Top apps — prefer duration from the activity projection (accurate);
        // fall back to event-count when no segments exist yet (e.g. observe
        // was off all day). The projection is the time-tracking source of
        // truth, the count is a coarse fallback.
        let top_apps: Vec<String> = {
            let conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Other("lock poisoned".into()))?;
            let mut stmt = conn
                .prepare(
                    r#"SELECT app_name, SUM(duration_ms) AS ms, COUNT(1) AS segs
                       FROM activity_segments
                       WHERE day = ?1 AND is_idle = 0 AND app_name IS NOT NULL
                       GROUP BY app_name
                       ORDER BY ms DESC
                       LIMIT 8"#,
                )
                .map_err(StoreError::db)?;
            let rows = stmt
                .query_map(params![day], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        row.get::<_, i64>(1)?,
                    ))
                })
                .map_err(StoreError::db)?;
            let mut by_duration: Vec<(String, i64)> = Vec::new();
            for r in rows {
                by_duration.push(r.map_err(StoreError::db)?);
            }
            drop(stmt);
            drop(conn);

            if by_duration.is_empty() {
                // Fallback: event-count based (pre-activity-projection behavior).
                let mut apps: std::collections::BTreeMap<String, usize> =
                    std::collections::BTreeMap::new();
                for it in &items {
                    if let Some(app) = &it.app_name {
                        *apps.entry(app.clone()).or_default() += 1;
                    }
                }
                let mut v: Vec<_> = apps.into_iter().collect();
                v.sort_by(|a, b| b.1.cmp(&a.1));
                v.into_iter()
                    .take(8)
                    .map(|(k, n)| format!("{k} ({n} events)"))
                    .collect()
            } else {
                by_duration
                    .into_iter()
                    .map(|(k, ms)| format!("{k} ({})", fmt_ms_compact(ms)))
                    .collect()
            }
        };

        let text = format!(
            "Day {day}\nEvents: {}\nScreenshots: {shots}\nAudio chunks: {audio}\nTop apps (by duration): {}\n\nText samples:\n{}",
            items.len(),
            if top_apps.is_empty() {
                "—".into()
            } else {
                top_apps.join(", ")
            },
            if samples.is_empty() {
                "—".into()
            } else {
                samples
                    .into_iter()
                    .map(|s| format!("- {s}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        );
        Ok(serde_json::json!({
            "payload_version": 1,
            "kind": "day",
            "day": day,
            "text": text,
            "event_count": items.len(),
            "screenshots": shots,
            "audio_chunks": audio,
        })
        .to_string())
    }

    /// Build the structured one-day roast summary — every field a real number
    /// Merged epoch-ms ranges during which the user actually typed or
    /// clicked, derived from input.stats.v1 events. Each event carries the
    /// counters of the flush interval ending at its ts; the interval length
    /// is self-calibrated from the median gap between consecutive events.
    /// Empty when the input counter never ran that day.
    fn input_active_ranges(conn: &Connection, day: &str) -> Vec<(i64, i64)> {
        let mut stmt = match conn.prepare(
            "SELECT ts, payload FROM events WHERE kind='input.stats.v1' \
             AND date(ts,'localtime')=?1 ORDER BY ts",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows: Vec<(String, String)> = stmt
            .query_map(params![day], |r| Ok((r.get(0)?, r.get(1)?)))
            .map(|it| it.filter_map(|x| x.ok()).collect())
            .unwrap_or_default();
        let mut pts: Vec<(i64, bool)> = Vec::with_capacity(rows.len());
        for (ts, payload) in &rows {
            let Ok(t) = DateTime::parse_from_rfc3339(ts) else {
                continue;
            };
            let active = serde_json::from_str::<serde_json::Value>(payload)
                .ok()
                .and_then(|v| {
                    v.as_object()
                        .map(|o| o.values().filter_map(|x| x.as_u64()).sum::<u64>() > 0)
                })
                .unwrap_or(false);
            pts.push((t.timestamp_millis(), active));
        }
        if pts.is_empty() {
            return Vec::new();
        }
        // Median inter-event gap ≈ flush interval (clamped to sane bounds).
        let mut gaps: Vec<i64> = pts
            .windows(2)
            .map(|w| w[1].0 - w[0].0)
            .filter(|g| *g > 0)
            .collect();
        let flush_ms = if gaps.is_empty() {
            30_000
        } else {
            gaps.sort_unstable();
            gaps[gaps.len() / 2].clamp(30_000, 300_000)
        };
        let mut ranges: Vec<(i64, i64)> = pts
            .iter()
            .filter(|(_, active)| *active)
            .map(|(t, _)| (t - flush_ms, *t))
            .collect();
        ranges.sort_unstable();
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for (s, e) in ranges {
            match merged.last_mut() {
                Some(last) if s <= last.1 => {
                    if e > last.1 {
                        last.1 = e;
                    }
                }
                _ => merged.push((s, e)),
            }
        }
        merged
    }

    /// Discrete interaction events for the day — the precise user-behavior
    /// signal from observe_interactions. Each event carries app/title
    /// context on the payload; text content is never read. Returns
    /// (ts_ms, kind, app, title) rows sorted by ts.
    fn interaction_events(conn: &Connection, day: &str) -> Vec<(i64, String, String, String)> {
        static KINDS: &str = "('mouse.click.v1','keyboard.submit.v1','keyboard.shortcut.v1',\
                              'keyboard.text_input.v1','mouse.drag.v1','mouse.context_menu.v1',\
                              'selection.changed.v1')";
        let sql = format!(
            "SELECT ts, kind, json_extract(payload,'$.app_name'), json_extract(payload,'$.window_title') \
             FROM events WHERE kind IN {KINDS} AND date(ts,'localtime')=?1 \
             ORDER BY ts"
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return Vec::new();
        };
        let rows = stmt
            .query_map(params![day], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map(|it| it.filter_map(|x| x.ok()).collect::<Vec<_>>())
            .unwrap_or_default();
        rows.into_iter()
            .filter_map(|(ts, kind, app, title)| {
                let t = DateTime::parse_from_rfc3339(&ts).ok()?;
                Some((
                    t.timestamp_millis(),
                    kind,
                    app.unwrap_or_default(),
                    title.unwrap_or_default(),
                ))
            })
            .collect()
    }

    /// Overlap of [start, end] with the (merged, sorted) ranges, in ms.
    fn ranges_overlap_ms(ranges: &[(i64, i64)], start: i64, end: i64) -> i64 {
        let mut total = 0i64;
        for (s, e) in ranges {
            let lo = (*s).max(start);
            let hi = (*e).min(end);
            if hi > lo {
                total += hi - lo;
            }
        }
        total
    }

    /// from the store, ready to feed an LLM with a roast prompt.
    pub fn day_roast_summary(&self, day: &str) -> Result<DayRoastSummaryDto, StoreError> {
        let stats = self.activity_day_stats(day, GroupBy::App)?;
        let scenes = self.list_scene_day(day)?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;

        let total = stats.total_active_ms.max(1) as f64;

        // Top apps with pct.
        let top_apps: Vec<RoastAppTotal> = stats
            .top_apps
            .iter()
            .take(8)
            .map(|a| RoastAppTotal {
                app: a.app_name.clone(),
                ms: a.ms,
                pct: ((a.ms as f64 / total) * 100.0 * 10.0).round() / 10.0,
                category: a.category.clone(),
                user_active_ms: 0,
            })
            .collect();

        // Top domains by duration from segments.
        let top_domains: Vec<RoastDomainTotal> = {
            let mut stmt = conn
                .prepare(
                    r#"SELECT COALESCE(url, '') AS u, SUM(duration_ms) AS ms
                       FROM activity_segments
                       WHERE day = ?1 AND is_idle = 0 AND url IS NOT NULL AND url != ''
                       GROUP BY u ORDER BY ms DESC LIMIT 8"#,
                )
                .map_err(StoreError::db)?;
            let rows = stmt
                .query_map(params![day], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(StoreError::db)?;
            let mut out = Vec::new();
            for r in rows {
                let (raw, ms) = r.map_err(StoreError::db)?;
                let domain = crate::categorization::registrable_domain(&raw).unwrap_or(raw);
                out.push(RoastDomainTotal { domain, ms });
            }
            // Merge same-domain rows (registrable_domain may collapse several).
            out.sort_by(|a, b| b.ms.cmp(&a.ms));
            out.dedup_by(|a, b| {
                if a.domain == b.domain {
                    b.ms += a.ms;
                    true
                } else {
                    false
                }
            });
            out.truncate(6);
            out
        };

        // Top scenes.
        let top_scenes: Vec<RoastSceneTotal> = scenes
            .rollups
            .iter()
            .take(6)
            .map(|r| RoastSceneTotal {
                label: r.label.clone(),
                ms: r.ms,
                episode_count: r.episode_count,
            })
            .collect();

        // ── User-behavior attribution ────────────────────────────────────
        // Two signals reflect what the user actually did (vs. what the screen
        // sampler observed). Prefer the precise one:
        //   1. discrete interaction events (observe_interactions) — exact
        //      click/submit/shortcut moments with app/title context
        //   2. input.stats.v1 periodic counters — coarse activity ranges
        let interactions = Self::interaction_events(&conn, day);
        let mut title_acts: std::collections::HashMap<(String, String), [i64; 3]> =
            std::collections::HashMap::new(); // (app,title) → [clicks, submits, shortcuts]
        let (active_ranges, attribution): (Vec<(i64, i64)>, Option<&'static str>) =
            if !interactions.is_empty() {
                // Each interaction is a point; a user active at t stays
                // plausibly active for a short tail afterwards.
                let mut pts: Vec<(i64, i64)> = interactions
                    .iter()
                    .map(|(t, _, _, _)| (*t, *t + 45_000))
                    .collect();
                pts.sort_unstable();
                let mut merged: Vec<(i64, i64)> = Vec::new();
                for (s0, e0) in pts {
                    match merged.last_mut() {
                        Some(last) if s0 <= last.1 => {
                            if e0 > last.1 {
                                last.1 = e0;
                            }
                        }
                        _ => merged.push((s0, e0)),
                    }
                }
                for (_, kind, app, title) in &interactions {
                    if title.len() > 4 {
                        let e = title_acts
                            .entry((app.clone(), title.clone()))
                            .or_insert([0, 0, 0]);
                        match kind.as_str() {
                            "mouse.click.v1" => e[0] += 1,
                            "keyboard.submit.v1" => e[1] += 1,
                            "keyboard.shortcut.v1" => e[2] += 1,
                            _ => {}
                        }
                    }
                }
                (merged, Some("interactions"))
            } else {
                let ranges = Self::input_active_ranges(&conn, day);
                let attr = if ranges.is_empty() {
                    None
                } else {
                    Some("input.stats")
                };
                (ranges, attr)
            };
        let has_input = attribution.is_some();
        // With point-precise interactions a switch is user-driven only when
        // one happened right at the boundary; with coarse 5-min counters we
        // have to widen the window.
        let (switch_before_ms, switch_after_ms): (i64, i64) = if attribution == Some("interactions")
        {
            (3_000, 1_500)
        } else {
            (45_000, 15_000)
        };
        let user_active_ms: i64 = active_ranges.iter().map(|(s, e)| e - s).sum();

        // Day segments: foreground episodes with (possibly null) end times.
        struct SegRow {
            start_ms: i64,
            end_ms: i64,
            app: String,
            title: String,
            is_idle: bool,
        }
        let segments: Vec<SegRow> = {
            let mut stmt = conn
                .prepare(
                    r#"SELECT started_at, ended_at, duration_ms, app_name, window_title, is_idle
                       FROM activity_segments
                       WHERE day = ?1
                       ORDER BY started_at"#,
                )
                .map_err(StoreError::db)?;
            let rows = stmt
                .query_map(params![day], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                })
                .map_err(StoreError::db)?;
            rows.filter_map(|r| r.ok())
                .filter_map(|(started, ended, dur, app, title, idle)| {
                    let start_ms = DateTime::parse_from_rfc3339(&started).ok()?;
                    let end_ms = ended
                        .as_deref()
                        .and_then(|e| DateTime::parse_from_rfc3339(e).ok())
                        .unwrap_or_else(|| start_ms + chrono::Duration::milliseconds(dur.max(0)));
                    Some(SegRow {
                        start_ms: start_ms.timestamp_millis(),
                        end_ms: end_ms.timestamp_millis(),
                        app: app.unwrap_or_default(),
                        title: title.unwrap_or_default(),
                        is_idle: idle != 0,
                    })
                })
                .collect()
        };

        // Per-app user-active overlap (non-idle time only, matching top_apps).
        let mut app_user_active: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();
        // Per-title dwell (INCLUDING idle — a title sitting foreground while
        // the user is away is exactly the artifact roasts must not misread)
        // plus its user-active overlap.
        let mut title_agg: std::collections::HashMap<(String, String), [i64; 3]> =
            std::collections::HashMap::new(); // [dwell_ms, user_active_ms, episodes]
        let mut switches_user = 0i64;
        let mut switches_nonidle = 0i64;
        for seg in &segments {
            let active_ms = Self::ranges_overlap_ms(&active_ranges, seg.start_ms, seg.end_ms);
            if !seg.is_idle {
                *app_user_active.entry(seg.app.clone()).or_insert(0) += active_ms;
                switches_nonidle += 1;
                // A switch the user plausibly drove: key/mouse activity around
                // the moment the foreground changed.
                if Self::ranges_overlap_ms(
                    &active_ranges,
                    seg.start_ms - switch_before_ms,
                    seg.start_ms + switch_after_ms,
                ) > 0
                {
                    switches_user += 1;
                }
            }
            if seg.title.len() > 4 {
                let e = title_agg
                    .entry((seg.app.clone(), seg.title.clone()))
                    .or_insert([0, 0, 0]);
                e[0] += (seg.end_ms - seg.start_ms).max(0);
                e[1] += active_ms;
                e[2] += 1;
            }
        }
        let switches_passive = (switches_nonidle - switches_user).max(0);

        let notable_titles: Vec<RoastTitleTotal> = {
            let mut all: Vec<((String, String), [i64; 3])> = title_agg.into_iter().collect();
            all.sort_by(|a, b| b.1[0].cmp(&a.1[0]));
            all.into_iter()
                .take(8)
                .map(|((app, title), v)| {
                    let acts = title_acts
                        .get(&(app.clone(), title.clone()))
                        .copied()
                        .unwrap_or([0, 0, 0]);
                    RoastTitleTotal {
                        app,
                        title,
                        seen_count: v[2],
                        dwell_ms: v[0],
                        user_active_ms: v[1],
                        clicks: acts[0],
                        submits: acts[1],
                        shortcuts: acts[2],
                    }
                })
                .collect()
        };

        // Screenshot + AX counts.
        let screenshot_count: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM events WHERE kind='screenshot.v1' AND date(ts,'localtime')=?1",
                params![day],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let ax_sample_count: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM derived WHERE kind='ax.v1' AND date(created_at,'localtime')=?1",
                params![day],
                |r| r.get(0),
            )
            .unwrap_or(0);

        // Aggregate input.stats.v1 events for the day (if any exist).
        let input_counts: Option<RoastInputCounts> = {
            let mut stmt = conn
                .prepare(
                    "SELECT payload FROM events WHERE kind='input.stats.v1' \
                     AND date(ts,'localtime')=?1",
                )
                .map_err(StoreError::db)?;
            let rows = stmt
                .query_map(params![day], |row| row.get::<_, String>(0))
                .map_err(StoreError::db)?;
            let mut total = RoastInputCounts::default();
            let mut any = false;
            for r in rows {
                let payload = match r.map_err(StoreError::db) {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                let v: serde_json::Value = match serde_json::from_str(&payload) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                any = true;
                macro_rules! add {
                    ($field:ident) => {
                        total.$field += v
                            .get(stringify!($field))
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0);
                    };
                }
                add!(key_delete);
                add!(key_tab);
                add!(key_esc);
                add!(key_enter);
                add!(key_arrow);
                add!(key_space);
                add!(combo_copy);
                add!(combo_paste);
                add!(combo_cut);
                add!(combo_undo);
                add!(combo_selectall);
                add!(combo_find);
                add!(combo_close);
                add!(combo_new);
                add!(combo_save);
                add!(mouse_left);
                add!(mouse_right);
                add!(mouse_other);
                add!(mouse_double);
            }
            if any {
                Some(total)
            } else {
                None
            }
        };
        drop(conn);

        // Attach per-app user-active overlap now that attribution is done.
        let mut top_apps = top_apps;
        for a in top_apps.iter_mut() {
            a.user_active_ms = app_user_active.get(&a.app).copied().unwrap_or(0);
        }

        // Hour histogram + busiest hour with top app.
        let mut hour_histogram: Vec<RoastHour> = Vec::new();
        for (h, ms) in stats.by_hour.iter().enumerate() {
            if *ms > 0 {
                hour_histogram.push(RoastHour {
                    hour: h as u8,
                    active_ms: *ms,
                    top_app: None,
                });
            }
        }
        // Busiest hour + top app for that hour.
        let busiest_hour: Option<RoastHour> = {
            let busiest = hour_histogram.iter().max_by_key(|h| h.active_ms).cloned();
            busiest.map(|mut h| {
                if let Ok(conn2) = self.conn.lock() {
                    h.top_app = conn2
                        .query_row(
                            r#"SELECT app_name, SUM(duration_ms) FROM activity_segments
                               WHERE day = ?1 AND is_idle = 0 AND app_name IS NOT NULL
                                 AND CAST(strftime('%H', started_at) AS INTEGER) = ?2
                               GROUP BY app_name ORDER BY 2 DESC LIMIT 1"#,
                            params![day, h.hour],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .ok()
                        .flatten();
                }
                h
            })
        };

        Ok(DayRoastSummaryDto {
            day: day.to_string(),
            total_active_ms: stats.total_active_ms,
            total_idle_ms: stats.total_idle_ms,
            pulse_score: stats.pulse_score,
            context_switches: stats.context_switches,
            screenshot_count,
            ax_sample_count,
            input_counts,
            top_apps,
            top_domains,
            top_scenes,
            notable_titles,
            busiest_hour,
            hour_histogram,
            user_active_ms: has_input.then_some(user_active_ms),
            attribution: attribution.map(|a| a.to_string()),
            switches_user: has_input.then_some(switches_user),
            switches_passive: has_input.then_some(switches_passive),
        })
    }

    // ── AI tab persistence: chat threads/messages + roast archives ──────

    pub fn ai_create_thread(&self, title: &str) -> Result<AiThreadDto, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO ai_threads (id, title, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
            params![id, title, now],
        )
        .map_err(StoreError::db)?;
        Ok(AiThreadDto {
            id,
            title: title.to_string(),
            created_at: now.clone(),
            updated_at: now,
            message_count: 0,
        })
    }

    pub fn ai_list_threads(&self, limit: u32) -> Result<Vec<AiThreadDto>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                "SELECT t.id, t.title, t.created_at, t.updated_at,
                        (SELECT COUNT(*) FROM ai_messages m WHERE m.thread_id = t.id) AS n
                 FROM ai_threads t
                 ORDER BY t.updated_at DESC
                 LIMIT ?1",
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![limit], |r| {
                Ok(AiThreadDto {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    created_at: r.get(2)?,
                    updated_at: r.get(3)?,
                    message_count: r.get(4)?,
                })
            })
            .map_err(StoreError::db)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::db)
    }

    pub fn ai_list_messages(&self, thread_id: &str) -> Result<Vec<AiMessageDto>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                "SELECT id, thread_id, role, content, reasoning, created_at
                 FROM ai_messages
                 WHERE thread_id = ?1
                 ORDER BY created_at, rowid",
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![thread_id], |r| {
                Ok(AiMessageDto {
                    id: r.get(0)?,
                    thread_id: r.get(1)?,
                    role: r.get(2)?,
                    content: r.get(3)?,
                    reasoning: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })
            .map_err(StoreError::db)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::db)
    }

    /// Append one user turn and the assistant reply; backfills the thread
    /// title from the first user message when it is still empty.
    /// Millis that never repeat or go backwards within this process, so
    /// message ordering by created_at string is stable across rapid calls.
    fn monotonic_now_ms() -> i64 {
        static LAST_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        let now = Utc::now().timestamp_millis();
        let prev = LAST_MS.load(std::sync::atomic::Ordering::Relaxed);
        let ms = if now > prev { now } else { prev + 1 };
        LAST_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
        ms
    }

    fn ms_to_rfc3339(ms: i64) -> String {
        DateTime::from_timestamp_millis(ms)
            .unwrap_or_default()
            .to_rfc3339()
    }

    pub fn ai_append_exchange(
        &self,
        thread_id: &str,
        user_content: &str,
        assistant_content: &str,
        assistant_reasoning: Option<&str>,
    ) -> Result<(), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let now = Self::ms_to_rfc3339(Self::monotonic_now_ms());
        // Second tick is guaranteed > the user message's, and the next
        // exchange's call bumps past both — reply sorts after user, next
        // user after this reply.
        let now_reply = Self::ms_to_rfc3339(Self::monotonic_now_ms());
        let tx = conn.unchecked_transaction().map_err(StoreError::db)?;
        // Recreate the thread row if it was deleted mid-conversation.
        tx.execute(
            "INSERT OR IGNORE INTO ai_threads (id, title, created_at, updated_at) VALUES (?1, '', ?2, ?2)",
            params![thread_id, now],
        )
        .map_err(StoreError::db)?;
        tx.execute(
            "INSERT INTO ai_messages (id, thread_id, role, content, reasoning, created_at)
             VALUES (?1, ?2, 'user', ?3, NULL, ?4)",
            params![Uuid::new_v4().to_string(), thread_id, user_content, now],
        )
        .map_err(StoreError::db)?;
        tx.execute(
            "INSERT INTO ai_messages (id, thread_id, role, content, reasoning, created_at)
             VALUES (?1, ?2, 'assistant', ?3, ?4, ?5)",
            params![
                Uuid::new_v4().to_string(),
                thread_id,
                assistant_content,
                assistant_reasoning,
                now_reply
            ],
        )
        .map_err(StoreError::db)?;
        // Title from the first user message (trim to keep the thread list readable).
        let title: String = user_content.chars().take(40).collect();
        tx.execute(
            "UPDATE ai_threads SET title = ?2, updated_at = ?3
             WHERE id = ?1 AND (title = '' OR title IS NULL)",
            params![thread_id, title, now],
        )
        .map_err(StoreError::db)?;
        tx.execute(
            "UPDATE ai_threads SET updated_at = ?2 WHERE id = ?1",
            params![thread_id, now],
        )
        .map_err(StoreError::db)?;
        tx.commit().map_err(StoreError::db)
    }

    pub fn ai_delete_thread(&self, thread_id: &str) -> Result<(), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.execute(
            "DELETE FROM ai_messages WHERE thread_id = ?1",
            params![thread_id],
        )
        .map_err(StoreError::db)?;
        conn.execute("DELETE FROM ai_threads WHERE id = ?1", params![thread_id])
            .map_err(StoreError::db)?;
        Ok(())
    }

    pub fn roast_save(
        &self,
        day: &str,
        model: &str,
        content: &str,
        reasoning: Option<&str>,
    ) -> Result<RoastRecordDto, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let id = Uuid::new_v4().to_string();
        let now = Self::ms_to_rfc3339(Self::monotonic_now_ms());
        conn.execute(
            "INSERT INTO roasts (id, day, model, content, reasoning, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, day, model, content, reasoning, now],
        )
        .map_err(StoreError::db)?;
        Ok(RoastRecordDto {
            id,
            day: day.to_string(),
            model: model.to_string(),
            content: content.to_string(),
            reasoning: reasoning.map(|s| s.to_string()),
            created_at: now,
        })
    }

    pub fn roast_list_for_day(&self, day: &str) -> Result<Vec<RoastRecordDto>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                "SELECT id, day, model, content, reasoning, created_at
                 FROM roasts WHERE day = ?1
                 ORDER BY created_at DESC, rowid DESC",
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![day], |r| {
                Ok(RoastRecordDto {
                    id: r.get(0)?,
                    day: r.get(1)?,
                    model: r.get(2)?,
                    content: r.get(3)?,
                    reasoning: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })
            .map_err(StoreError::db)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::db)
    }

    /// Atomically claim a one-shot flag: returns Ok(true) when the flag was
    /// NOT yet set (and now is), Ok(false) when already claimed. Used by the
    /// daily auto-roast to guarantee at most one attempt per day.
    pub fn kv_try_claim(&self, key: &str) -> Result<bool, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let claimed = conn
            .execute(
                "INSERT OR IGNORE INTO kv (key, value) VALUES (?1, '1')",
                params![key],
            )
            .map_err(StoreError::db)?
            == 1;
        Ok(claimed)
    }

    /// Days that have at least one roast, for calendar markers.
    pub fn roast_index(&self) -> Result<Vec<RoastIndexDto>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                "SELECT day, COUNT(*) AS n FROM roasts
                 GROUP BY day ORDER BY day DESC LIMIT 400",
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(RoastIndexDto {
                    day: r.get(0)?,
                    count: r.get(1)?,
                })
            })
            .map_err(StoreError::db)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::db)
    }

    /// start time. Returns the dashboard's timeline data.
    pub fn list_activity_segments(&self, day: &str) -> Result<Vec<ActivitySegmentDto>, StoreError> {
        let (start, end) = crate::time_accounting::day_bounds(day)?;
        let rows = self.load_activity_window(start, end)?;
        Ok(crate::time_accounting::effective_segments(
            rows, start, end, day,
        ))
    }

    fn load_activity_window(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<ActivitySegmentDto>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                r#"SELECT seg_id, day, app_name, bundle_id, window_title, url,
                          started_at, ended_at, duration_ms, is_idle, is_locked,
                          category, productivity_level, event_count, source,
                          source_instance_id, last_source_seq, window_identity
                   FROM activity_segments
                   WHERE julianday(ended_at) >= julianday(?1)
                     AND julianday(started_at) < julianday(?2)
                   ORDER BY source_instance_id, last_source_seq, started_at, seg_id"#,
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![start.to_rfc3339(), end.to_rfc3339()], |row| {
                let started: String = row.get(6)?;
                let started_at = chrono::DateTime::parse_from_rfc3339(&started)
                    .map(|d| d.with_timezone(&Utc))
                    .map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            6,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;
                let ended: Option<String> = row.get(7)?;
                let ended_at = ended
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
                    .map(|d| d.with_timezone(&Utc));
                Ok((
                    ActivitySegmentDto {
                        seg_id: row.get(0)?,
                        day: row.get(1)?,
                        app_name: row.get(2)?,
                        bundle_id: row.get(3)?,
                        window_title: row.get(4)?,
                        url: row.get(5)?,
                        started_at,
                        ended_at,
                        duration_ms: row.get(8)?,
                        is_idle: row.get::<_, i64>(9)? != 0,
                        is_locked: row.get::<_, i64>(10)? != 0,
                        category: row.get(11)?,
                        productivity_level: row.get(12)?,
                        event_count: row.get(13)?,
                        source: row
                            .get::<_, Option<String>>(14)?
                            .unwrap_or_else(|| "auto".into()),
                        scene_label: None,
                    },
                    row.get::<_, Option<String>>(15)?,
                    row.get::<_, Option<i64>>(16)?,
                    row.get::<_, Option<String>>(17)?,
                ))
            })
            .map_err(StoreError::db)?;
        let loaded = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::db)?;
        drop(stmt);
        drop(conn);
        // Merge only consecutive samples of the same lifetime and complete
        // identity. All interval work runs after releasing the capture writer.
        let mut out: Vec<ActivitySegmentDto> = Vec::new();
        let mut previous: Option<(String, i64, Option<String>)> = None;
        for (mut dto, stream, seq, window) in loaded {
            let contiguous = match (&previous, &stream, seq) {
                (Some((old_stream, old_seq, old_window)), Some(stream), Some(seq)) => {
                    old_stream == stream
                        && old_seq.checked_add(1) == Some(seq)
                        && old_window == &window
                }
                _ => false,
            };
            previous = stream.zip(seq).map(|(stream, seq)| (stream, seq, window));
            if let Some(last) = out.last_mut().filter(|last| {
                contiguous
                    && last.ended_at == Some(dto.started_at)
                    && last.duration_ms > 0
                    && last.app_name == dto.app_name
                    && last.bundle_id == dto.bundle_id
                    && last.window_title == dto.window_title
                    && last.url == dto.url
                    && last.is_idle == dto.is_idle
                    && last.is_locked == dto.is_locked
                    && last.category == dto.category
                    && last.productivity_level == dto.productivity_level
            }) {
                last.ended_at = dto.ended_at;
                last.duration_ms += dto.duration_ms;
                last.event_count += dto.event_count;
                continue;
            }
            if !dto.is_idle {
                dto.scene_label = Some(
                    lumen_scene::stack_for(
                        dto.app_name.as_deref().unwrap_or("unknown"),
                        dto.bundle_id.as_deref().unwrap_or(""),
                        dto.window_title.as_deref().unwrap_or(""),
                        "",
                        dto.url.as_deref(),
                    )
                    .label(),
                );
            }
            out.push(dto);
        }
        Ok(out)
    }

    /// Fold today's activity segments into scene episodes / rollups.
    pub fn list_scene_day(&self, day: &str) -> Result<SceneDayDto, StoreError> {
        let segs = self.list_activity_segments(day)?;
        Ok(crate::scene::fold_scene_day(day, &segs))
    }

    /// 15-minute History cards for a local day, newest slot first.
    /// Fresh fold of segments, then overlay any persisted slot narrative.
    pub fn list_history_slots(&self, day: &str) -> Result<Vec<HistorySlotDto>, StoreError> {
        let segs = self.list_activity_segments(day)?;
        let mut slots = crate::fold_history_slots(&segs, chrono::Local);
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        for slot in &mut slots {
            let key = crate::history_slot_key(slot.slot_start);
            if let Some(raw) = kv_get(&conn, &key)? {
                if let Ok(existing) = serde_json::from_str::<HistorySlotDto>(&raw) {
                    crate::overlay_slot_narrative(slot, &existing);
                }
            }
        }
        drop(conn);
        for slot in &mut slots {
            if slot.narrative_status == "ready" {
                continue;
            }
            if slot.narrative_status != "none" && !crate::is_duration_laundry(&slot.body) {
                continue;
            }
            let ev = self.extract_slot_evidence(slot.slot_start, slot.slot_end)?;
            crate::apply_slot_evidence(slot, &ev);
        }
        Ok(slots)
    }

    /// Persist today and the previous local day's 15-minute cards. The still-open slot is extracted
    /// too so the Time tab is not stuck on a duration list until :15.
    /// An existing `ready` narrative is never overwritten by the fold.
    pub fn persist_closed_history_slots(&self) -> Result<usize, StoreError> {
        let today = chrono::Local::now().date_naive();
        let mut segs = self.list_activity_segments(&today.to_string())?;
        if let Some(previous) = today.pred_opt() {
            segs.extend(self.list_activity_segments(&previous.to_string())?);
        }
        let mut slots = crate::fold_history_slots(&segs, chrono::Local);

        {
            let conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Other("lock poisoned".into()))?;
            for slot in &mut slots {
                let key = crate::history_slot_key(slot.slot_start);
                if let Some(raw) = kv_get(&conn, &key)? {
                    if let Ok(existing) = serde_json::from_str::<HistorySlotDto>(&raw) {
                        crate::overlay_slot_narrative(slot, &existing);
                    }
                }
            }
        }

        for slot in &mut slots {
            if slot.narrative_status == "ready" {
                continue;
            }
            let ev = self.extract_slot_evidence(slot.slot_start, slot.slot_end)?;
            crate::apply_slot_evidence(slot, &ev);
        }

        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        for slot in &slots {
            let key = crate::history_slot_key(slot.slot_start);
            kv_set(
                &conn,
                &key,
                &serde_json::to_string(slot).map_err(StoreError::json)?,
            )?;
        }
        Ok(slots.len())
    }

    /// AX + OCR snippets for one wall-clock slot. Capture is not involved.
    pub fn extract_slot_evidence(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<crate::SlotEvidence, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let start_s = start.to_rfc3339();
        let end_s = end.to_rfc3339();
        let mut stmt = conn
            .prepare(
                r#"SELECT e.payload, d.kind, d.body
                   FROM events e
                   JOIN derived d ON d.event_id = e.id
                   WHERE e.kind = 'screenshot.v1'
                     AND e.ts >= ?1 AND e.ts < ?2
                     AND d.kind IN ('ax.v1', 'ocr.v1')
                   ORDER BY e.ts ASC"#,
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![start_s, end_s], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(StoreError::db)?;
        let mut docs = Vec::new();
        for row in rows {
            let (payload, kind, body) = row.map_err(StoreError::db)?;
            let payload_v: serde_json::Value =
                serde_json::from_str(&payload).unwrap_or(serde_json::json!({}));
            if let Some(doc) = crate::parse_derived_doc(&payload_v, &kind, &body) {
                docs.push(doc);
            }
        }
        Ok(crate::compress_slot_docs(&docs))
    }

    /// HID clicks / shortcuts / submits in one wall-clock slot, folded
    /// with per-app AX snapshots. Messaging stays in the narrative lane.
    pub fn extract_slot_actions(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<crate::SlotActionTrace, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let start_s = start.to_rfc3339();
        let end_s = end.to_rfc3339();
        let mut stmt = conn
            .prepare(
                r#"SELECT ts, kind, payload FROM events
                   WHERE ts >= ?1 AND ts < ?2
                     AND kind IN (
                       'mouse.click.v1','mouse.context_menu.v1','mouse.drag.v1',
                       'keyboard.shortcut.v1','keyboard.submit.v1','keyboard.text_input.v1'
                     )
                   ORDER BY ts ASC"#,
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![start_s, end_s], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(StoreError::db)?;
        let mut hits = Vec::new();
        for row in rows {
            let (ts, kind, payload) = row.map_err(StoreError::db)?;
            let payload_v: serde_json::Value =
                serde_json::from_str(&payload).unwrap_or(serde_json::json!({}));
            let mut hit = crate::parse_interaction_hit(&kind, &payload_v);
            hit.ts_ms = DateTime::parse_from_rfc3339(&ts)
                .ok()
                .map(|t| t.timestamp_millis());
            hits.push(hit);
        }
        drop(stmt);
        let mut snaps = Vec::new();
        if let Ok(mut astmt) = conn.prepare(
            r#"SELECT e.ts, e.payload, d.body FROM events e
               JOIN derived d ON d.event_id = e.id
               WHERE e.kind = 'screenshot.v1'
                 AND e.ts >= ?1 AND e.ts < ?2
                 AND d.kind = 'ax.v1'
               ORDER BY e.ts ASC"#,
        ) {
            if let Ok(arows) = astmt.query_map(params![start_s, end_s], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            }) {
                for row in arows.flatten() {
                    let (ts, payload, body) = row;
                    let payload_v: serde_json::Value =
                        serde_json::from_str(&payload).unwrap_or(serde_json::json!({}));
                    let fallback = payload_v
                        .get("app_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                        let ts_ms = DateTime::parse_from_rfc3339(&ts)
                            .ok()
                            .map(|t| t.timestamp_millis());
                        snaps.push(crate::parse_ax_snapshot(ts_ms, &v, fallback));
                    }
                }
            }
        }
        Ok(crate::fold_slot_actions_with_snapshots(&hits, &snaps))
    }

    /// Closed cards that still need an LLM narrative (`none` or `failed`).
    ///
    /// A slot that closes just after midnight belongs to *yesterday's* fold
    /// (e.g. 23:45 ends at 00:00). Folding only today means that card is
    /// never narrated once the day rolls over and stays on its AX/OCR
    /// digest forever. Fold today and yesterday so those cards are picked up.
    pub fn list_closed_slots_needing_narrative(
        &self,
        limit: usize,
    ) -> Result<Vec<HistorySlotDto>, StoreError> {
        let now = Utc::now();
        let local_now = now.with_timezone(&chrono::Local);
        let days = [
            local_now.format("%Y-%m-%d").to_string(),
            (local_now - chrono::Duration::days(1))
                .format("%Y-%m-%d")
                .to_string(),
        ];
        let mut slots = Vec::new();
        for day in &days {
            slots.extend(self.list_history_slots(day)?);
        }
        Ok(slots
            .into_iter()
            .filter(|s| {
                s.slot_end <= now
                    && s.narrative_status != "ready"
                    && s.narrative_status != "pending"
            })
            .take(limit.max(1))
            .collect())
    }

    /// Closed `ready` cards that have not yet been skill-checked.
    pub fn list_ready_slots_missing_skill(
        &self,
        limit: usize,
    ) -> Result<Vec<HistorySlotDto>, StoreError> {
        let now = Utc::now();
        let local_now = now.with_timezone(&chrono::Local);
        let days = [
            local_now.format("%Y-%m-%d").to_string(),
            (local_now - chrono::Duration::days(1))
                .format("%Y-%m-%d")
                .to_string(),
        ];
        let mut slots = Vec::new();
        for day in &days {
            slots.extend(self.list_history_slots(day)?);
        }
        Ok(slots
            .into_iter()
            .filter(|s| s.slot_end <= now && s.narrative_status == "ready" && !s.skill_checked)
            .take(limit.max(1))
            .collect())
    }

    /// Write title/body/status onto an already-persisted History card.
    pub fn apply_slot_narrative(
        &self,
        slot_start: DateTime<Utc>,
        title: &str,
        body: &str,
        status: &str,
        skills: Option<&[lumen_api::SuggestedSkillDto]>,
    ) -> Result<(), StoreError> {
        let key = crate::history_slot_key(slot_start);
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut slot: HistorySlotDto = match kv_get(&conn, &key)? {
            Some(raw) => serde_json::from_str(&raw).map_err(StoreError::json)?,
            None => {
                return Err(StoreError::NotFound(key));
            }
        };
        slot.title = title.to_string();
        slot.body = body.to_string();
        slot.narrative_status = status.to_string();
        if let Some(skills) = skills {
            slot.suggested_skills = skills.to_vec();
            slot.skill_checked = true;
            upsert_skills_tx(&conn, &slot)?;
        }
        kv_set(
            &conn,
            &key,
            &serde_json::to_string(&slot).map_err(StoreError::json)?,
        )?;
        Ok(())
    }

    /// One-time backfill: promote skills from existing history slots into
    /// the library (upsert). Returns the number of slots touched.
    pub fn backfill_skills(&self, days: i64) -> Result<usize, StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        let today = chrono::Local::now();
        let mut n = 0usize;
        for back in 0..days.max(1) {
            let day = (today - chrono::Duration::days(back as i64))
                .format("%Y-%m-%d")
                .to_string();
            let raws: Vec<String> = {
                let mut stmt = tx
                    .prepare("SELECT value FROM kv WHERE key LIKE 'history.slot.%'")
                    .map_err(StoreError::db)?;
                // Slots are kv-prefixed per start ts; filter by day inside Rust.
                let rows: Vec<String> = stmt
                    .query_map([], |r| r.get(0))
                    .map_err(StoreError::db)?
                    .filter_map(|r| r.ok())
                    .collect();
                rows
            };
            for raw in raws {
                let Ok(slot) = serde_json::from_str::<HistorySlotDto>(&raw) else {
                    continue;
                };
                let slot_day = slot
                    .slot_start
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d")
                    .to_string();
                if slot_day != day {
                    continue;
                }
                if slot.suggested_skills.is_empty() {
                    continue;
                }
                upsert_skills_tx(&tx, &slot)?;
                n += 1;
            }
        }
        tx.commit().map_err(StoreError::db)?;
        Ok(n)
    }

    /// Frontmost app of the most recent active segment (local today) —
    /// feeds the menu-bar skill suggestion.
    pub fn latest_frontmost_app(&self) -> Result<Option<String>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let app: Option<String> = conn
            .query_row(
                "SELECT app_name FROM activity_segments \
                 WHERE day = ?1 AND is_idle = 0 AND app_name IS NOT NULL \
                 ORDER BY started_at DESC LIMIT 1",
                params![today],
                |r| r.get(0),
            )
            .map_err(StoreError::db)?;
        Ok(app)
    }

    /// All library skills (newest-updated first).
    pub fn list_skills(&self) -> Result<Vec<SkillDto>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                "SELECT name, trigger, prompt, verify, steps, apps, enabled, \
                 use_count, last_used_at, last_suggested_at, updated_at \
                 FROM skills ORDER BY updated_at DESC",
            )
            .map_err(StoreError::db)?;
        let rows = stmt.query_map([], skill_row).map_err(StoreError::db)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::db)
    }

    /// Enable/disable a skill.
    pub fn set_skill_enabled(&self, name: &str, enabled: bool) -> Result<(), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.execute(
            "UPDATE skills SET enabled = ?2, updated_at = ?3 WHERE name = ?1",
            params![name, enabled as i64, Utc::now().to_rfc3339()],
        )
        .map_err(StoreError::db)?;
        Ok(())
    }

    /// Delete a skill from the library.
    pub fn delete_skill(&self, name: &str) -> Result<(), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.execute("DELETE FROM skills WHERE name = ?1", params![name])
            .map_err(StoreError::db)?;
        Ok(())
    }

    /// Record a manual use (bumps use_count for cooldown heuristics).
    pub fn record_skill_used(&self, name: &str) -> Result<(), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.execute(
            "UPDATE skills SET use_count = use_count + 1, last_used_at = ?2 WHERE name = ?1",
            params![name, Utc::now().to_rfc3339()],
        )
        .map_err(StoreError::db)?;
        Ok(())
    }

    /// One enabled skill whose app list contains `app`, least-recently
    /// suggested, honoring a per-skill cooldown (default 1 day). For the
    /// menu-bar 试试：X nudge — non-intrusive by design.
    pub fn suggest_skill_for_app(
        &self,
        app: &str,
        cooldown_h: i64,
    ) -> Result<Option<SkillDto>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                "SELECT name, trigger, prompt, verify, steps, apps, enabled, \
                 use_count, last_used_at, last_suggested_at, updated_at \
                 FROM skills WHERE enabled = 1 \
                 ORDER BY COALESCE(last_suggested_at, '1970-01-01') ASC LIMIT 20",
            )
            .map_err(StoreError::db)?;
        let rows = stmt.query_map([], skill_row).map_err(StoreError::db)?;
        let lower = app.to_lowercase();
        let now = Utc::now();
        let mut candidate: Option<SkillDto> = None;
        for row in rows {
            let sk = row.map_err(StoreError::db)?;
            let hit = sk
                .apps
                .iter()
                .any(|a| a.to_lowercase().contains(&lower) || lower.contains(&a.to_lowercase()));
            if !hit {
                continue;
            }
            if let Some(last) = &sk.last_suggested_at {
                if let Ok(t) = chrono::DateTime::parse_from_rfc3339(last) {
                    if now.signed_duration_since(t.with_timezone(&Utc)).num_hours() < cooldown_h {
                        continue;
                    }
                }
            }
            candidate = Some(sk);
            break;
        }
        drop(stmt);
        if let Some(sk) = candidate {
            conn.execute(
                "UPDATE skills SET last_suggested_at = ?2 WHERE name = ?1",
                params![sk.name, now.to_rfc3339()],
            )
            .map_err(StoreError::db)?;
            return Ok(Some(sk));
        }
        Ok(None)
    }

    /// Aggregated stats for one day — feeds the dashboard's stat cards, hour
    /// distribution chart, category breakdown, and top-apps ranking.
    pub fn activity_day_stats(
        &self,
        day: &str,
        group_by: GroupBy,
    ) -> Result<DayStatsDto, StoreError> {
        Ok(crate::time_accounting::day_stats(
            day,
            &self.list_activity_segments(day)?,
            group_by,
        ))
    }

    /// Inclusive civil dates; each day's UTC bounds may span 23, 24 or 25 hours.
    pub fn activity_range_stats(
        &self,
        from_day: &str,
        to_day: &str,
        group_by: GroupBy,
    ) -> Result<RangeStatsDto, StoreError> {
        let parse = |s: &str| {
            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .map_err(|e| StoreError::Other(e.to_string()))
        };
        let mut day = parse(from_day)?;
        let end = parse(to_day)?;
        if end < day || (end - day).num_days() > 366 {
            return Err(StoreError::Other(
                "date range must contain 1 to 367 days".into(),
            ));
        }
        let (window_start, _) = crate::time_accounting::day_bounds(from_day)?;
        let (_, window_end) = crate::time_accounting::day_bounds(to_day)?;
        let raw = self.load_activity_window(window_start, window_end)?;
        let mut days = Vec::new();
        let mut all = Vec::new();
        while day <= end {
            let label = day.to_string();
            let (start, finish) = crate::time_accounting::day_bounds(&label)?;
            let rows = crate::time_accounting::effective_segments(
                raw.iter()
                    .filter(|r| {
                        r.started_at < finish && r.ended_at.unwrap_or(r.started_at) >= start
                    })
                    .cloned()
                    .collect(),
                start,
                finish,
                &label,
            );
            if !rows.is_empty() {
                let stats = crate::time_accounting::day_stats(&label, &rows, group_by);
                days.push(DayRollupDto {
                    day: label,
                    total_active_ms: stats.total_active_ms,
                    total_idle_ms: stats.total_idle_ms,
                    pulse_score: stats.pulse_score,
                    context_switches: stats.context_switches,
                    by_category: stats.by_category,
                });
                all.extend(rows);
            }
            let Some(next) = day.succ_opt() else {
                break;
            };
            day = next;
        }
        Ok(RangeStatsDto {
            total_active_ms: days.iter().map(|d| d.total_active_ms).sum(),
            total_idle_ms: days.iter().map(|d| d.total_idle_ms).sum(),
            pulse_score: crate::time_accounting::pulse(&all),
            top_apps: crate::time_accounting::top_apps(&all, group_by, 15),
            by_category: crate::time_accounting::categories(&all),
            days,
        })
    }

    /// Add a manually-entered activity segment (the retro-entry feature —
    /// "I was actually in a meeting 10:00–10:30"). Inserts directly into
    /// `activity_segments` with `source='manual'`, is_idle=false, and applies
    /// the current classification rules. Returns the new seg_id.
    pub fn add_manual_segment(
        &self,
        started_at: DateTime<Utc>,
        ended_at: DateTime<Utc>,
        app_name: &str,
        window_title: Option<&str>,
        category: Option<&str>,
        productivity_level: Option<&str>,
    ) -> Result<String, StoreError> {
        if ended_at <= started_at || app_name.trim().is_empty() {
            return Err(StoreError::Other(
                "manual interval needs a non-empty app and end after start".into(),
            ));
        }
        let ts_str = started_at.to_rfc3339();
        let day = started_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        let duration_ms = (ended_at - started_at).num_milliseconds().max(0) as i64;
        let seg_id = blake3::hash(format!("manual|{ts_str}|{ended_at}|{app_name}|{window_title:?}|{category:?}|{productivity_level:?}").as_bytes())
            .to_hex()
            .to_string();
        let now = Utc::now().to_rfc3339();

        // Classify unless the caller pinned a category explicitly.
        let (eff_cat, eff_level): (Option<String>, Option<String>) =
            match (category, productivity_level) {
                (Some(c), l) => (Some(c.to_string()), l.map(str::to_string)),
                (None, _) => {
                    let user_rules = {
                        let conn = self
                            .conn
                            .lock()
                            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
                        let raw: Option<String> = conn
                            .query_row(
                                "SELECT value FROM kv WHERE key = 'activity.category_rules'",
                                [],
                                |row| row.get(0),
                            )
                            .optional()
                            .map_err(StoreError::db)?;
                        drop(conn);
                        match raw {
                            Some(json) => {
                                serde_json::from_str::<Vec<CategoryRule>>(&json).unwrap_or_default()
                            }
                            None => Vec::new(),
                        }
                    };
                    let c = crate::categorization::classify(
                        &ActivityFields {
                            bundle_id: None,
                            app_name: Some(app_name),
                            window_title,
                            url: None,
                            ls_category_type: None,
                        },
                        &user_rules,
                        None,
                    );
                    (
                        c.category,
                        c.level.map(productivity_level_str).map(str::to_string),
                    )
                }
            };

        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        let overlap: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM activity_segments WHERE source='manual' AND seg_id != ?1 AND julianday(started_at)<julianday(?3) AND julianday(ended_at)>julianday(?2))",params![seg_id,ts_str,ended_at.to_rfc3339()],|r|r.get(0)).map_err(StoreError::db)?;
        if overlap {
            return Err(StoreError::Other(
                "manual interval overlaps another manual entry".into(),
            ));
        }

        tx.execute(
            r#"INSERT OR IGNORE INTO activity_segments
               (seg_id, day, app_name, bundle_id, window_title, url,
                started_at, ended_at, duration_ms, is_idle, is_locked,
                category, project, productivity_level, event_count, updated_at, source)
               VALUES (?1, ?2, ?3, NULL, ?4, NULL, ?5, ?6, ?7, 0, 0, ?8, NULL, ?9, 1, ?10, 'manual')"#,
            params![
                seg_id,
                day,
                app_name,
                window_title,
                ts_str,
                ended_at.to_rfc3339(),
                duration_ms,
                eff_cat.as_deref(),
                eff_level.as_deref(),
                now,
            ],
        )
        .map_err(StoreError::db)?;
        tx.commit().map_err(StoreError::db)?;
        Ok(seg_id)
    }

    /// Delete a manual segment by seg_id (only manual entries are deletable;
    /// auto-tracked segments are regenerated from events and not user-removable).
    pub fn delete_manual_segment(&self, seg_id: &str) -> Result<(), StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let n = conn
            .execute(
                "DELETE FROM activity_segments WHERE seg_id = ?1 AND source = 'manual'",
                params![seg_id],
            )
            .map_err(StoreError::db)?;
        if n == 0 {
            return Err(StoreError::Other(
                "segment not found or not manually entered".into(),
            ));
        }
        Ok(())
    }

    /// Get the current user-defined category rules (from the `kv` table).
    pub fn list_category_rules(&self) -> Result<Vec<CategoryRule>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM kv WHERE key = 'activity.category_rules'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::db)?;
        match raw {
            Some(json) => serde_json::from_str(&json)
                .map_err(|e| StoreError::Other(format!("parse category rules: {e}"))),
            None => Ok(Vec::new()),
        }
    }

    /// Save the full user-defined rule list (replaces existing) and re-apply
    /// categorization to all segments so historical stats reflect the new rules.
    pub fn save_category_rules_and_reapply(
        &self,
        rules: Vec<CategoryRule>,
    ) -> Result<(), StoreError> {
        let json = serde_json::to_string(&rules)
            .map_err(|e| StoreError::Other(format!("serialize category rules: {e}")))?;

        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;

        // Preserve an explicit classifier revision without modifying source facts.
        tx.execute("INSERT INTO kv(key,value) VALUES('activity.category_rules_revision','1') ON CONFLICT(key) DO UPDATE SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT)", []).map_err(StoreError::db)?;
        // Upsert the rule list.
        tx.execute(
            r#"INSERT INTO kv (key, value) VALUES ('activity.category_rules', ?1)
               ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
            params![json],
        )
        .map_err(StoreError::db)?;

        reapply_all_segments_tx(&tx, &rules)?;
        tx.commit().map_err(StoreError::db)?;
        Ok(())
    }

    /// Refresh the local Homebrew cask → bundle index when missing or older
    /// than `max_age_secs`. Network call; run off the hot path.
    pub fn ensure_brew_index(&self, max_age_secs: i64) -> Result<(bool, usize), StoreError> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        {
            let conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Other("lock poisoned".into()))?;
            let refreshed: Option<String> = conn
                .query_row(
                    "SELECT value FROM kv WHERE key = 'brew_index_refreshed_at'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::db)?;
            let count: i64 = conn
                .query_row("SELECT COUNT(1) FROM brew_cask_by_bundle", [], |r| r.get(0))
                .unwrap_or(0);
            if count > 0 {
                if let Some(raw) = refreshed {
                    if let Ok(ts) = DateTime::parse_from_rfc3339(&raw) {
                        let age = now.signed_duration_since(ts.with_timezone(&Utc));
                        if age.num_seconds() < max_age_secs {
                            return Ok((false, count as usize));
                        }
                    }
                }
            }
        }

        tracing::info!("refreshing Homebrew cask index for category enrichment");
        let rows = enrichment::fetch_brew_cask_index()?;
        let n = rows.len();
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        tx.execute("DELETE FROM brew_cask_by_bundle", [])
            .map_err(StoreError::db)?;
        {
            let mut stmt = tx
                .prepare(
                    r#"INSERT INTO brew_cask_by_bundle
                       (bundle_id, cask_token, name, desc, homepage, installs_30d, updated_at)
                       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"#,
                )
                .map_err(StoreError::db)?;
            for row in &rows {
                stmt.execute(params![
                    row.bundle_id,
                    row.cask_token,
                    row.name,
                    row.desc,
                    row.homepage,
                    row.installs_30d,
                    now_str,
                ])
                .map_err(StoreError::db)?;
            }
        }
        tx.execute(
            r#"INSERT INTO kv (key, value) VALUES ('brew_index_refreshed_at', ?1)
               ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
            params![now_str],
        )
        .map_err(StoreError::db)?;
        tx.commit().map_err(StoreError::db)?;
        tracing::info!(rows = n, "Homebrew cask index refreshed");
        Ok((true, n))
    }

    /// Process pending unknown apps: brew index → single cask → iTunes.
    /// Returns how many were resolved. Safe to call periodically.
    pub fn process_category_enrichment(
        &self,
        limit: usize,
        allow_network: bool,
    ) -> Result<EnrichmentPassReport, StoreError> {
        let mut report = EnrichmentPassReport::default();
        if limit == 0 {
            return Ok(report);
        }

        // Enqueue any uncategorized segments that aren't in the cache yet.
        self.enqueue_uncategorized_bundles()?;

        // Pick up external rule-file edits without restarting the process.
        if let Err(e) = self.reload_category_rules() {
            tracing::debug!(error = %e, "rule reload skipped");
        }

        if allow_network {
            match self.ensure_brew_index(7 * 24 * 3600) {
                Ok((refreshed, n)) => {
                    report.brew_index_refreshed = refreshed;
                    report.brew_index_rows = n;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "brew index refresh failed; continuing with cache");
                }
            }
        } else {
            let conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Other("lock poisoned".into()))?;
            report.brew_index_rows = conn
                .query_row("SELECT COUNT(1) FROM brew_cask_by_bundle", [], |r| r.get(0))
                .unwrap_or(0) as usize;
        }

        let pending: Vec<(String, Option<String>)> = {
            let conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Other("lock poisoned".into()))?;
            let mut stmt = conn
                .prepare(
                    // Retry failed after ~1h so mapper/index fixes re-process
                    // without waiting a full day (failed ≠ permanently unknown).
                    r#"SELECT bundle_id, app_name FROM app_category_cache
                       WHERE source = 'pending'
                          OR (source = 'failed' AND (last_attempt_at IS NULL
                              OR (julianday('now') - julianday(last_attempt_at)) > 0.04))
                       ORDER BY updated_at ASC
                       LIMIT ?1"#,
                )
                .map_err(StoreError::db)?;
            let rows = stmt
                .query_map(params![limit as i64], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .map_err(StoreError::db)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(StoreError::db)?);
            }
            out
        };

        for (bundle_id, app_name) in pending {
            report.attempted += 1;
            let brew_row = self.load_brew_row(&bundle_id)?;
            let hit = match enrichment::resolve_bundle_category(
                &bundle_id,
                app_name.as_deref(),
                brew_row.as_ref(),
                allow_network,
            ) {
                Ok(h) => h,
                Err(e) => {
                    tracing::debug!(bundle = %bundle_id, error = %e, "enrichment error");
                    self.mark_cache_failed(&bundle_id, app_name.as_deref())?;
                    report.failed += 1;
                    continue;
                }
            };

            if let Some(hit) = hit {
                self.write_cache_hit(&bundle_id, app_name.as_deref(), &hit)?;
                // If we learned brew rows from a single-cask fetch, upsert them.
                if let (Some(token), Some(desc)) = (&hit.brew_token, &hit.brew_desc) {
                    let _ = self.upsert_brew_row(&BrewCaskRow {
                        bundle_id: bundle_id.clone(),
                        cask_token: token.clone(),
                        name: app_name.clone(),
                        desc: Some(desc.clone()),
                        homepage: None,
                        installs_30d: None,
                    });
                }
                self.reapply_categories_for_bundle(&bundle_id)?;
                report.resolved += 1;
            } else {
                self.mark_cache_failed(&bundle_id, app_name.as_deref())?;
                report.failed += 1;
            }
        }

        Ok(report)
    }

    fn enqueue_uncategorized_bundles(&self) -> Result<(), StoreError> {
        let now = Utc::now().to_rfc3339();
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        tx.execute(
            r#"INSERT OR IGNORE INTO app_category_cache
               (bundle_id, app_name, category, productivity_level, source,
                confidence, updated_at)
               SELECT DISTINCT bundle_id, app_name, NULL, NULL, 'pending', 0, ?1
               FROM activity_segments
               WHERE bundle_id IS NOT NULL
                 AND bundle_id != ''
                 AND (category IS NULL OR category = '')
                 AND is_idle = 0"#,
            params![now],
        )
        .map_err(StoreError::db)?;
        tx.commit().map_err(StoreError::db)?;
        Ok(())
    }

    fn load_brew_row(&self, bundle_id: &str) -> Result<Option<BrewCaskRow>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.query_row(
            r#"SELECT bundle_id, cask_token, name, desc, homepage, installs_30d
               FROM brew_cask_by_bundle WHERE bundle_id = ?1"#,
            params![bundle_id],
            |row| {
                Ok(BrewCaskRow {
                    bundle_id: row.get(0)?,
                    cask_token: row.get(1)?,
                    name: row.get(2)?,
                    desc: row.get(3)?,
                    homepage: row.get(4)?,
                    installs_30d: row.get(5)?,
                })
            },
        )
        .optional()
        .map_err(StoreError::db)
    }

    fn upsert_brew_row(&self, row: &BrewCaskRow) -> Result<(), StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.execute(
            r#"INSERT INTO brew_cask_by_bundle
               (bundle_id, cask_token, name, desc, homepage, installs_30d, updated_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
               ON CONFLICT(bundle_id) DO UPDATE SET
                 cask_token = excluded.cask_token,
                 name = COALESCE(excluded.name, brew_cask_by_bundle.name),
                 desc = COALESCE(excluded.desc, brew_cask_by_bundle.desc),
                 homepage = COALESCE(excluded.homepage, brew_cask_by_bundle.homepage),
                 installs_30d = COALESCE(excluded.installs_30d, brew_cask_by_bundle.installs_30d),
                 updated_at = excluded.updated_at"#,
            params![
                row.bundle_id,
                row.cask_token,
                row.name,
                row.desc,
                row.homepage,
                row.installs_30d,
                now,
            ],
        )
        .map_err(StoreError::db)?;
        Ok(())
    }

    fn write_cache_hit(
        &self,
        bundle_id: &str,
        app_name: Option<&str>,
        hit: &enrichment::EnrichmentHit,
    ) -> Result<(), StoreError> {
        let now = Utc::now().to_rfc3339();
        let level = hit.classification.level.map(productivity_level_str);
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.execute(
            r#"INSERT INTO app_category_cache
               (bundle_id, app_name, category, productivity_level, source, confidence,
                brew_token, brew_desc, itunes_genre, last_attempt_at, resolved_at, updated_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?10)
               ON CONFLICT(bundle_id) DO UPDATE SET
                 app_name = COALESCE(excluded.app_name, app_category_cache.app_name),
                 category = excluded.category,
                 productivity_level = excluded.productivity_level,
                 source = excluded.source,
                 confidence = excluded.confidence,
                 brew_token = excluded.brew_token,
                 brew_desc = excluded.brew_desc,
                 itunes_genre = excluded.itunes_genre,
                 last_attempt_at = excluded.last_attempt_at,
                 resolved_at = excluded.resolved_at,
                 updated_at = excluded.updated_at"#,
            params![
                bundle_id,
                app_name,
                hit.classification.category.as_deref(),
                level,
                hit.source,
                hit.confidence,
                hit.brew_token,
                hit.brew_desc,
                hit.itunes_genre,
                now,
            ],
        )
        .map_err(StoreError::db)?;
        Ok(())
    }

    fn mark_cache_failed(&self, bundle_id: &str, app_name: Option<&str>) -> Result<(), StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.execute(
            r#"INSERT INTO app_category_cache
               (bundle_id, app_name, category, productivity_level, source, confidence,
                last_attempt_at, updated_at)
               VALUES (?1, ?2, NULL, NULL, 'failed', 0, ?3, ?3)
               ON CONFLICT(bundle_id) DO UPDATE SET
                 app_name = COALESCE(excluded.app_name, app_category_cache.app_name),
                 source = 'failed',
                 last_attempt_at = excluded.last_attempt_at,
                 updated_at = excluded.updated_at"#,
            params![bundle_id, app_name, now],
        )
        .map_err(StoreError::db)?;
        Ok(())
    }

    /// Re-classify all segments for one bundle after enrichment.
    pub fn reapply_categories_for_bundle(&self, bundle_id: &str) -> Result<usize, StoreError> {
        let rules = self.list_category_rules()?;
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        let cached = load_cached_classification_tx(&tx, Some(bundle_id))?;
        let mut stmt = tx
            .prepare(
                r#"SELECT seg_id, app_name, bundle_id, window_title, ls_category_type
                   FROM activity_segments WHERE bundle_id = ?1"#,
            )
            .map_err(StoreError::db)?;
        let rows: Vec<(
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        )> = stmt
            .query_map(params![bundle_id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .map_err(StoreError::db)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::db)?;
        drop(stmt);

        let mut n = 0usize;
        for (seg_id, app_name, bid, window_title, ls) in rows {
            let fields = ActivityFields {
                app_name: app_name.as_deref(),
                bundle_id: bid.as_deref(),
                window_title: window_title.as_deref(),
                url: None,
                ls_category_type: ls.as_deref(),
            };
            let c = crate::categorization::classify(&fields, &rules, cached.as_ref());
            let level = c.level.map(productivity_level_str);
            tx.execute(
                r#"UPDATE activity_segments
                   SET category = ?1, productivity_level = ?2
                   WHERE seg_id = ?3"#,
                params![c.category.as_deref(), level.as_deref(), seg_id],
            )
            .map_err(StoreError::db)?;
            n += 1;
        }
        tx.commit().map_err(StoreError::db)?;
        Ok(n)
    }

    /// Load first artifact bytes for an event (relative path under data_dir).
    pub fn load_first_artifact_bytes(
        &self,
        event_id: Uuid,
    ) -> Result<Option<(String, Vec<u8>)>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let row = conn
            .query_row(
                r#"SELECT media_type, path FROM artifacts WHERE event_id = ?1 ORDER BY ordinal ASC LIMIT 1"#,
                params![event_id.to_string()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(StoreError::db)?;
        let Some((media, rel)) = row else {
            return Ok(None);
        };
        drop(conn);
        let bytes = self.blobs.read_relative(&rel)?;
        Ok(Some((media, bytes)))
    }

    /// Load an event's payload JSON by event id. Used by the AX worker to
    /// extract the `pid` field from a screenshot event.
    pub fn get_event_payload(
        &self,
        event_id: Uuid,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let payload_str: Option<String> = conn
            .query_row(
                r#"SELECT payload FROM events WHERE id = ?1"#,
                params![event_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::db)?;
        match payload_str {
            Some(s) => {
                let v: serde_json::Value = serde_json::from_str(&s)
                    .map_err(|e| StoreError::Other(format!("parse event payload: {e}")))?;
                Ok(Some(v))
            }
            None => Ok(None),
        }
    }

    pub fn list_jobs(&self, limit: usize) -> Result<Vec<JobRecord>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                r#"SELECT id, event_id, kind, status, attempts, last_error, updated_at, available_at
                   FROM jobs ORDER BY updated_at DESC LIMIT ?1"#,
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                let available_at = row
                    .get::<_, Option<String>>(7)?
                    .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                    .map(|dt| dt.with_timezone(&Utc));
                Ok(JobRecord {
                    id: parse_uuid(row.get::<_, String>(0)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
                    event_id: parse_uuid(row.get::<_, String>(1)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
                    kind: row.get(2)?,
                    status: JobStatus::parse(&row.get::<_, String>(3)?),
                    attempts: row.get(4)?,
                    last_error: row.get(5)?,
                    updated_at: parse_ts(row.get::<_, String>(6)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            6,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
                    available_at,
                })
            })
            .map_err(StoreError::db)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(StoreError::db)?);
        }
        Ok(out)
    }

    fn append_sync(&self, events: &[SourceEvent]) -> Result<(), StoreError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let tx = conn.transaction().map_err(StoreError::db)?;
        for event in events {
            insert_event(&tx, event)?;
        }
        tx.commit().map_err(StoreError::db)?;
        Ok(())
    }

    fn list_recent_sync(&self, limit: usize) -> Result<Vec<SourceEvent>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let mut stmt = conn
            .prepare(
                r#"SELECT id, source, kind, ts, session_id, payload
                   FROM events ORDER BY ts DESC, rowid DESC LIMIT ?1"#,
            )
            .map_err(StoreError::db)?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok(EventRow {
                    id: row.get(0)?,
                    source: row.get(1)?,
                    kind: row.get(2)?,
                    ts: row.get(3)?,
                    session_id: row.get(4)?,
                    payload: row.get(5)?,
                })
            })
            .map_err(StoreError::db)?;

        let mut events = Vec::new();
        for row in rows {
            let row = row.map_err(StoreError::db)?;
            let mut event = row_to_event(row)?;
            event.artifacts = load_artifacts(&conn, event.id)?;
            events.push(event);
        }
        // list_recent historically returned chronological order (oldest→newest among the window)
        events.reverse();
        Ok(events)
    }

    fn get_sync(&self, id: Uuid) -> Result<Option<SourceEvent>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let row = conn
            .query_row(
                r#"SELECT id, source, kind, ts, session_id, payload FROM events WHERE id = ?1"#,
                params![id.to_string()],
                |row| {
                    Ok(EventRow {
                        id: row.get(0)?,
                        source: row.get(1)?,
                        kind: row.get(2)?,
                        ts: row.get(3)?,
                        session_id: row.get(4)?,
                        payload: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::db)?;

        match row {
            None => Ok(None),
            Some(row) => {
                let mut event = row_to_event(row)?;
                event.artifacts = load_artifacts(&conn, event.id)?;
                Ok(Some(event))
            }
        }
    }

    fn wipe_sync(&self) -> Result<(), StoreError> {
        let _blob_guard = self
            .blob_intake
            .lock()
            .map_err(|_| StoreError::Other("blob intake lock poisoned".into()))?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        conn.execute_batch(
            r#"
                DELETE FROM ocr_docs;
                DELETE FROM browser_visits;
                DELETE FROM derived;
                DELETE FROM jobs;
                DELETE FROM artifacts;
                DELETE FROM events;
                DELETE FROM activity_samples;
                DELETE FROM activity_sample_identities;
                DELETE FROM activity_segments;
                DELETE FROM kv;
                "#,
        )
        .map_err(StoreError::db)?;
        self.blobs.wipe_all()?;
        crate::liveness::wipe(&self.data_dir)?;
        Ok(())
    }

    fn len_sync(&self) -> Result<usize, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .map_err(StoreError::db)?;
        Ok(n as usize)
    }

    /// Total event count (sync). Used by the health monitor to detect
    /// capture stagnation.
    pub fn total_event_count(&self) -> Result<i64, StoreError> {
        Ok(self.len_sync()? as i64)
    }

    /// Count persisted events of a specific kind.
    pub fn event_count_by_kind(&self, kind: &str) -> Result<usize, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Other("lock poisoned".into()))?;
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind = ?1",
                params![kind],
                |row| row.get(0),
            )
            .map_err(StoreError::db)?;
        Ok(count as usize)
    }
}

#[async_trait]
impl EventStore for SqliteStore {
    async fn append(&self, events: Vec<SourceEvent>) -> Result<(), StoreError> {
        self.append_sync(&events)
    }

    async fn list_recent(&self, limit: usize) -> Result<Vec<SourceEvent>, StoreError> {
        self.list_recent_sync(limit)
    }

    async fn get(&self, id: Uuid) -> Result<Option<SourceEvent>, StoreError> {
        self.get_sync(id)
    }

    async fn wipe_all(&self) -> Result<(), StoreError> {
        self.wipe_sync()
    }

    async fn len(&self) -> Result<usize, StoreError> {
        self.len_sync()
    }
}

struct EventRow {
    id: String,
    source: String,
    kind: String,
    ts: String,
    session_id: Option<String>,
    payload: String,
}

fn migrate(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(MIGRATE_V1).map_err(StoreError::db)?;
    let current: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'version'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::db)?;

    let mut v: i64 = current.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0);
    if current.is_none() {
        // Fresh DB after V1 tables: stamp as 1 then upgrade.
        conn.execute(
            "INSERT INTO schema_meta (key, value) VALUES ('version', '1')",
            [],
        )
        .map_err(StoreError::db)?;
        v = 1;
    }

    if v > SCHEMA_VERSION {
        return Err(StoreError::Other(format!(
            "database schema version {v} is newer than supported {SCHEMA_VERSION}"
        )));
    }

    if v < 2 {
        conn.execute_batch(MIGRATE_V2).map_err(StoreError::db)?;
        conn.execute(
            "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
            params!["2"],
        )
        .map_err(StoreError::db)?;
        v = 2;
    }

    if v < 3 {
        let _ = conn.execute("ALTER TABLE jobs ADD COLUMN available_at TEXT", []);
        let _ = conn.execute("ALTER TABLE jobs ADD COLUMN created_at TEXT", []);
        let _ = conn.execute_batch(
            "UPDATE jobs SET available_at = updated_at WHERE available_at IS NULL;
             UPDATE jobs SET created_at = updated_at WHERE created_at IS NULL;",
        );
        // Keep newest open job per (event_id, kind); mark older open as dead.
        let _ = conn.execute_batch(
            r#"
            UPDATE jobs SET status = 'dead', last_error = 'deduped at schema v3'
            WHERE status IN ('pending', 'running')
              AND id NOT IN (
                SELECT id FROM (
                  SELECT id,
                         ROW_NUMBER() OVER (
                           PARTITION BY event_id, kind
                           ORDER BY updated_at DESC, rowid DESC
                         ) AS rn
                  FROM jobs
                  WHERE status IN ('pending', 'running')
                ) WHERE rn = 1
              );
            "#,
        );
        // Fallback if window functions unavailable: delete extras via group (sqlite 3.25+)
        // If above failed, ignore — try unique index.
        let _ = conn.execute_batch(
            r#"
            DELETE FROM derived WHERE id NOT IN (
              SELECT id FROM (
                SELECT id, ROW_NUMBER() OVER (
                  PARTITION BY event_id, kind ORDER BY created_at DESC, rowid DESC
                ) rn FROM derived
              ) WHERE rn = 1
            );
            "#,
        );
        conn.execute_batch(
            r#"
            CREATE INDEX IF NOT EXISTS idx_jobs_claim
              ON jobs(kind, status, available_at, updated_at);
            CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_open_ocr
              ON jobs(event_id, kind)
              WHERE status IN ('pending', 'running');
            CREATE UNIQUE INDEX IF NOT EXISTS idx_derived_event_kind
              ON derived(event_id, kind);
            "#,
        )
        .map_err(StoreError::db)?;
        let _ = MIGRATE_V3;
        conn.execute(
            "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
            params!["3"],
        )
        .map_err(StoreError::db)?;
        v = 3;
    }

    if v < 4 {
        conn.execute_batch(MIGRATE_V4).map_err(StoreError::db)?;
        // FTS5: try trigram, fall back to unicode61.
        let fts = conn.execute_batch(
            r#"
            CREATE VIRTUAL TABLE IF NOT EXISTS ocr_fts USING fts5(
              text,
              content='ocr_docs',
              content_rowid='id',
              tokenize='trigram'
            );
            "#,
        );
        if fts.is_err() {
            conn.execute_batch(
                r#"
                CREATE VIRTUAL TABLE IF NOT EXISTS ocr_fts USING fts5(
                  text,
                  content='ocr_docs',
                  content_rowid='id',
                  tokenize='unicode61'
                );
                "#,
            )
            .map_err(StoreError::db)?;
        }
        conn.execute_batch(
            r#"
            CREATE TRIGGER IF NOT EXISTS ocr_docs_ai AFTER INSERT ON ocr_docs BEGIN
              INSERT INTO ocr_fts(rowid, text) VALUES (new.id, new.text);
            END;
            CREATE TRIGGER IF NOT EXISTS ocr_docs_ad AFTER DELETE ON ocr_docs BEGIN
              INSERT INTO ocr_fts(ocr_fts, rowid, text) VALUES('delete', old.id, old.text);
            END;
            CREATE TRIGGER IF NOT EXISTS ocr_docs_au AFTER UPDATE ON ocr_docs BEGIN
              INSERT INTO ocr_fts(ocr_fts, rowid, text) VALUES('delete', old.id, old.text);
              INSERT INTO ocr_fts(rowid, text) VALUES (new.id, new.text);
            END;
            "#,
        )
        .map_err(StoreError::db)?;
        // Backfill from existing OCR + transcripts (collect first — no nested statements).
        let derived: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare(
                    r#"SELECT event_id, body FROM derived
                       WHERE kind IN ('ocr.v1', 'transcript.v1')"#,
                )
                .map_err(StoreError::db)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(StoreError::db)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(StoreError::db)?);
            }
            out
        };
        for (eid, body) in derived {
            if let Ok(event_id) = Uuid::parse_str(&eid) {
                let _ = upsert_ocr_doc_conn(conn, event_id, &body);
            }
        }
        conn.execute(
            "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
            params!["4"],
        )
        .map_err(StoreError::db)?;
        v = 4;
    }

    if v < 5 {
        conn.execute_batch(MIGRATE_V5).map_err(StoreError::db)?;
        conn.execute(
            "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
            params!["5"],
        )
        .map_err(StoreError::db)?;
        v = 5;
    }

    if v < 6 {
        conn.execute_batch(MIGRATE_V6).map_err(StoreError::db)?;
        conn.execute(
            "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
            params!["6"],
        )
        .map_err(StoreError::db)?;
        v = 6;
    }

    if v < 7 {
        conn.execute_batch(MIGRATE_V7).map_err(StoreError::db)?;
        conn.execute(
            "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
            params!["7"],
        )
        .map_err(StoreError::db)?;
        v = 7;
    }

    if v < 8 {
        conn.execute_batch(MIGRATE_V8).map_err(StoreError::db)?;
        conn.execute(
            "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
            params!["8"],
        )
        .map_err(StoreError::db)?;
        v = 8;
    }

    if v < 9 {
        // ADD COLUMN may already exist on partial upgrades — ignore errors.
        let _ = conn.execute(
            "ALTER TABLE activity_segments ADD COLUMN ls_category_type TEXT",
            [],
        );
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS app_category_cache (
              bundle_id TEXT PRIMARY KEY NOT NULL,
              app_name TEXT,
              category TEXT,
              productivity_level TEXT,
              source TEXT NOT NULL,
              confidence REAL NOT NULL DEFAULT 0,
              brew_token TEXT,
              brew_desc TEXT,
              itunes_genre TEXT,
              last_attempt_at TEXT,
              resolved_at TEXT,
              updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_app_category_cache_source
              ON app_category_cache(source);
            CREATE TABLE IF NOT EXISTS brew_cask_by_bundle (
              bundle_id TEXT PRIMARY KEY NOT NULL,
              cask_token TEXT NOT NULL,
              name TEXT,
              desc TEXT,
              homepage TEXT,
              installs_30d INTEGER,
              updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_brew_cask_token ON brew_cask_by_bundle(cask_token);
            "#,
        )
        .map_err(StoreError::db)?;
        let _ = MIGRATE_V9;
        conn.execute(
            "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
            params!["9"],
        )
        .map_err(StoreError::db)?;
        v = 9;
    }

    if v < 10 {
        conn.execute_batch(MIGRATE_V10).map_err(StoreError::db)?;
        conn.execute(
            "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
            params!["10"],
        )
        .map_err(StoreError::db)?;
        v = 10;
    }

    if v < 11 {
        conn.execute_batch(MIGRATE_V11).map_err(StoreError::db)?;
        conn.execute(
            "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
            params!["11"],
        )
        .map_err(StoreError::db)?;
        v = 11;
    }

    if v < 12 {
        let tx = conn.unchecked_transaction().map_err(StoreError::db)?;
        tx.execute_batch(MIGRATE_V12).map_err(StoreError::db)?;
        tx.execute(
            "UPDATE schema_meta SET value = '12' WHERE key = 'version'",
            [],
        )
        .map_err(StoreError::db)?;
        tx.commit().map_err(StoreError::db)?;
    }
    let _ = v;
    Ok(())
}

fn upsert_ocr_doc_tx(
    tx: &rusqlite::Transaction<'_>,
    event_id: Uuid,
    body_json: &str,
) -> Result<(), StoreError> {
    let (text, confidence, session_id, event_ts) = parse_ocr_body(body_json, event_id)?;
    // Enrich session/ts from events table when missing.
    let (session_id, event_ts) = {
        let row = tx
            .query_row(
                r#"SELECT session_id, ts FROM events WHERE id = ?1"#,
                params![event_id.to_string()],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()
            .map_err(StoreError::db)?;
        match row {
            Some((s, t)) => (session_id.or(s), event_ts.or(t)),
            None => (session_id, event_ts),
        }
    };
    let now = Utc::now().to_rfc3339();
    tx.execute(
        r#"INSERT INTO ocr_docs (event_id, text, confidence, session_id, event_ts, updated_at)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6)
           ON CONFLICT(event_id) DO UPDATE SET
             text=excluded.text,
             confidence=excluded.confidence,
             session_id=excluded.session_id,
             event_ts=excluded.event_ts,
             updated_at=excluded.updated_at"#,
        params![
            event_id.to_string(),
            text,
            confidence,
            session_id,
            event_ts,
            now
        ],
    )
    .map_err(StoreError::db)?;
    Ok(())
}

fn upsert_ocr_doc_conn(
    conn: &Connection,
    event_id: Uuid,
    body_json: &str,
) -> Result<(), StoreError> {
    let (text, confidence, session_id, event_ts) = parse_ocr_body(body_json, event_id)?;
    let (session_id, event_ts) = {
        let row = conn
            .query_row(
                r#"SELECT session_id, ts FROM events WHERE id = ?1"#,
                params![event_id.to_string()],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()
            .map_err(StoreError::db)?;
        match row {
            Some((s, t)) => (session_id.or(s), event_ts.or(t)),
            None => (session_id, event_ts),
        }
    };
    let now = Utc::now().to_rfc3339();
    conn.execute(
        r#"INSERT INTO ocr_docs (event_id, text, confidence, session_id, event_ts, updated_at)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6)
           ON CONFLICT(event_id) DO UPDATE SET
             text=excluded.text,
             confidence=excluded.confidence,
             session_id=excluded.session_id,
             event_ts=excluded.event_ts,
             updated_at=excluded.updated_at"#,
        params![
            event_id.to_string(),
            text,
            confidence,
            session_id,
            event_ts,
            now
        ],
    )
    .map_err(StoreError::db)?;
    Ok(())
}

fn parse_ocr_body(
    body_json: &str,
    event_id: Uuid,
) -> Result<(String, f64, Option<String>, Option<String>), StoreError> {
    let v: serde_json::Value =
        serde_json::from_str(body_json).map_err(|e| StoreError::json(e.to_string()))?;
    let text = v
        .get("text")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let confidence = v.get("confidence").and_then(|x| x.as_f64()).unwrap_or(0.0);
    // session/event_ts may not be in body — filled from events table.
    let _ = event_id;
    Ok((text, confidence, None, None))
}

/// FTS5 query sanitizer: keep letters/numbers/CJK; join with spaces (AND).
/// Drops tokens shorter than 3 chars (trigram tokenizer minimum).
fn sanitize_fts_query(raw: &str) -> String {
    let mut parts = Vec::new();
    let mut cur = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() || is_cjk(ch) {
            cur.push(ch);
        } else if !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
        .into_iter()
        .filter(|p| p.chars().count() >= 3)
        .map(|p| format!("\"{}\"", p.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{4e00}'..='\u{9fff}' // CJK Unified
            | '\u{3400}'..='\u{4dbf}' // Extension A
            | '\u{f900}'..='\u{faff}' // Compatibility
            | '\u{3000}'..='\u{303f}' // CJK punctuation (rarely searched)
    )
}

/// Escape LIKE wildcards; return None if nothing searchable remains.
fn like_pattern(raw: &str) -> Option<String> {
    let trimmed: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if trimmed.is_empty() {
        return None;
    }
    let mut esc = String::with_capacity(trimmed.len() + 2);
    for ch in trimmed.chars() {
        match ch {
            '%' | '_' | '\\' => {
                esc.push('\\');
                esc.push(ch);
            }
            _ => esc.push(ch),
        }
    }
    if esc.is_empty() {
        None
    } else {
        Some(format!("%{esc}%"))
    }
}

fn preview_text(s: &str, max: usize) -> String {
    let t = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= max {
        t
    } else {
        t.chars().take(max).collect::<String>() + "…"
    }
}

fn skill_row(row: &rusqlite::Row<'_>) -> Result<SkillDto, rusqlite::Error> {
    let steps: String = row.get(4)?;
    let apps: String = row.get(5)?;
    Ok(SkillDto {
        name: row.get(0)?,
        trigger: row.get(1)?,
        prompt: row.get(2)?,
        verify: row.get(3)?,
        steps: serde_json::from_str(&steps).unwrap_or_default(),
        apps: serde_json::from_str(&apps).unwrap_or_default(),
        enabled: row.get::<_, i64>(6)? != 0,
        use_count: row.get(7)?,
        last_used_at: row.get(8)?,
        last_suggested_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

/// Promote a slot's suggested skills into the library (upsert by name).
/// Steps/apps are stored as JSON; existing enable/use counters survive.
fn upsert_skills_tx(conn: &Connection, slot: &HistorySlotDto) -> Result<(), StoreError> {
    for sk in &slot.suggested_skills {
        if sk.steps.is_empty() {
            continue;
        }
        let apps: Vec<String> = slot.apps.iter().map(|a| a.app_name.clone()).collect();
        conn.execute(
            r#"INSERT INTO skills (name, trigger, prompt, verify, steps, apps, enabled, use_count, last_used_at, last_suggested_at, updated_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 0, NULL, NULL, ?7)
               ON CONFLICT(name) DO UPDATE SET
                 trigger = excluded.trigger,
                 prompt = excluded.prompt,
                 verify = excluded.verify,
                 steps = excluded.steps,
                 apps = CASE WHEN excluded.apps != '[]' THEN excluded.apps ELSE skills.apps END,
                 updated_at = excluded.updated_at"#,
            params![
                sk.name,
                sk.trigger,
                sk.prompt,
                sk.verify,
                serde_json::to_string(&sk.steps).map_err(StoreError::json)?,
                serde_json::to_string(&apps).map_err(StoreError::json)?,
                Utc::now().to_rfc3339(),
            ],
        )
        .map_err(StoreError::db)?;
    }
    Ok(())
}

fn kv_get(conn: &Connection, key: &str) -> Result<Option<String>, StoreError> {
    conn.query_row("SELECT value FROM kv WHERE key = ?1", params![key], |r| {
        r.get(0)
    })
    .optional()
    .map_err(StoreError::db)
}

fn kv_set(conn: &Connection, key: &str, value: &str) -> Result<(), StoreError> {
    conn.execute(
        r#"INSERT INTO kv (key, value) VALUES (?1, ?2)
           ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
        params![key, value],
    )
    .map_err(StoreError::db)?;
    Ok(())
}

fn insert_event(tx: &rusqlite::Transaction<'_>, event: &SourceEvent) -> Result<(), StoreError> {
    insert_event_with_mode(tx, event, false).map(|_| ())
}

fn insert_event_idempotent(
    tx: &rusqlite::Transaction<'_>,
    event: &SourceEvent,
) -> Result<bool, StoreError> {
    insert_event_with_mode(tx, event, true)
}

fn insert_event_with_mode(
    tx: &rusqlite::Transaction<'_>,
    event: &SourceEvent,
    idempotent: bool,
) -> Result<bool, StoreError> {
    let sequenced_activity = event.source == SourceKind::Activity
        && event.kind == event_kind::ACTIVITY_FOCUS_V1
        && event.payload.get("source_instance_id").is_some();
    if sequenced_activity && !project_activity_event(tx, event)? {
        return Ok(false);
    }
    // Steady-state activity heartbeats only extend the open segment.
    // They must not flood `events` (58k orphan focus rows).
    if event.kind == event_kind::ACTIVITY_FOCUS_V1
        && event
            .payload
            .get("heartbeat")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        if !sequenced_activity {
            project_activity_event(tx, event)?;
        }
        return Ok(true);
    }

    let source = serde_json::to_string(&event.source).map_err(StoreError::json)?;
    let payload = serde_json::to_string(&event.payload).map_err(StoreError::json)?;
    let session = event.session_id.map(|s| s.to_string());
    let created = Utc::now().to_rfc3339();

    let statement = if idempotent {
        r#"INSERT OR IGNORE INTO events (id, source, kind, ts, session_id, payload, created_at)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"#
    } else {
        r#"INSERT INTO events (id, source, kind, ts, session_id, payload, created_at)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"#
    };
    let inserted = tx
        .execute(
            statement,
            params![
                event.id.to_string(),
                source,
                event.kind,
                event.ts.to_rfc3339(),
                session,
                payload,
                created,
            ],
        )
        .map_err(StoreError::db)?;
    if inserted == 0 {
        return Ok(false);
    }

    for (ordinal, art) in event.artifacts.iter().enumerate() {
        tx.execute(
            r#"INSERT INTO artifacts (id, event_id, media_type, path, bytes, content_hash, ordinal)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"#,
            params![
                art.id.to_string(),
                event.id.to_string(),
                art.media_type,
                art.path,
                art.bytes.map(|b| b as i64),
                art.content_hash,
                ordinal as i64,
            ],
        )
        .map_err(StoreError::db)?;
    }
    project_browser_event(tx, event)?;
    if !sequenced_activity {
        project_activity_event(tx, event)?;
    }
    Ok(true)
}

fn productivity_level_str(level: crate::categorization::ProductivityLevel) -> &'static str {
    use crate::categorization::ProductivityLevel::*;
    match level {
        Productive => "productive",
        Neutral => "neutral",
        Distracting => "distracting",
    }
}

/// Compact human duration: "6h 42m" / "12m" / "45s" — for the day summary.
fn fmt_ms_compact(ms: i64) -> String {
    let s = (ms / 1000).max(0) as u64;
    if s < 60 {
        return format!("{s}s");
    }
    let m = s / 60;
    let rem_s = s % 60;
    if m < 60 {
        if rem_s > 0 {
            return format!("{m}m {rem_s}s");
        }
        return format!("{m}m");
    }
    let h = m / 60;
    let rem_m = m % 60;
    if rem_m > 0 {
        format!("{h}h {rem_m}m")
    } else {
        format!("{h}h")
    }
}

/// Persist replay facts and update only the two adjacent sample intervals.
fn project_activity_event(
    tx: &rusqlite::Transaction<'_>,
    event: &SourceEvent,
) -> Result<bool, StoreError> {
    if event.source != SourceKind::Activity || event.kind != event_kind::ACTIVITY_FOCUS_V1 {
        return Ok(true);
    }
    let Some(stream) = event
        .payload
        .get("source_instance_id")
        .and_then(|v| v.as_str())
    else {
        return fold_activity_event(tx, event).map(|_| true);
    };
    let seq = event
        .payload
        .get("source_seq")
        .and_then(|v| v.as_i64())
        .filter(|v| *v > 0)
        .ok_or_else(|| StoreError::Other("invalid activity source sequence".into()))?;
    let mut identity = event.payload.clone();
    if let Some(map) = identity.as_object_mut() {
        for key in [
            "source_seq",
            "source_instance_id",
            "heartbeat",
            "idle_seconds",
        ] {
            map.remove(key);
        }
    }
    // Sanitize even an incorrectly formed producer's locked event.
    if identity.get("is_locked").and_then(|v| v.as_bool()) == Some(true) {
        for key in [
            "app_name",
            "bundle_id",
            "window_title",
            "url",
            "ls_category_type",
            "pid",
            "window_id",
        ] {
            identity[key] = serde_json::Value::Null;
        }
    }
    let payload = serde_json::to_string(&identity).map_err(StoreError::json)?;
    let identity_id = blake3::hash(payload.as_bytes()).to_hex().to_string();
    tx.execute(
        "INSERT OR IGNORE INTO activity_sample_identities(id,payload) VALUES(?1,?2)",
        params![identity_id, payload],
    )
    .map_err(StoreError::db)?;
    let inserted=tx.execute("INSERT OR IGNORE INTO activity_samples(event_id,source_instance_id,source_seq,captured_ms,received_ms,identity_id) VALUES(?1,?2,?3,?4,?5,?6)",params![event.id.to_string(),stream,seq,event.ts.timestamp_millis(),Utc::now().timestamp_millis(),identity_id]).map_err(StoreError::db)?;
    if inserted == 0 {
        let same:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM activity_samples WHERE event_id=?1 AND source_instance_id=?2 AND source_seq=?3 AND captured_ms=?4 AND identity_id=?5)",params![event.id.to_string(),stream,seq,event.ts.timestamp_millis(),identity_id],|r|r.get(0)).map_err(StoreError::db)?;
        return if same {
            Ok(false)
        } else {
            Err(StoreError::Other(
                "conflicting activity replay identity".into(),
            ))
        };
    }
    // A sample contributes only its edge to the next consecutive sample.
    // A late insertion can affect exactly two edges, independent of lifetime size.
    materialize_activity_sample(tx, stream, seq)?;
    if seq > 1 {
        materialize_activity_sample(tx, stream, seq - 1)?;
    }
    Ok(true)
}

/// Observation window (ms) used to merge consecutive heartbeat samples into
/// one activity segment.
///
/// It matches the 30s merge window of the fold path: a sample contributes the
/// edge to its successor only when the gap is shorter than this, so two
/// samples inside one bucket are guaranteed to be adjacent and merging them
/// cannot bridge an observation hole.
const ACTIVITY_SAMPLE_MERGE_WINDOW_MS: i64 = 30_000;

fn materialize_activity_sample(
    tx: &rusqlite::Transaction<'_>,
    stream: &str,
    seq: i64,
) -> Result<(), StoreError> {
    let sample: Option<(String, i64, String, Option<i64>)> = tx.query_row(
        "SELECT s.event_id,s.captured_ms,i.payload,n.captured_ms
         FROM activity_samples s JOIN activity_sample_identities i ON i.id=s.identity_id
         LEFT JOIN activity_samples n ON n.source_instance_id=s.source_instance_id AND n.source_seq=s.source_seq+1
         WHERE s.source_instance_id=?1 AND s.source_seq=?2",
        params![stream, seq], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    ).optional().map_err(StoreError::db)?;
    let Some((_id, captured, payload, next)) = sample else {
        return Ok(());
    };
    let started = DateTime::from_timestamp_millis(captured)
        .ok_or_else(|| StoreError::Other("invalid sample time".into()))?;
    let duration = next
        .and_then(|n| n.checked_sub(captured))
        .filter(|d| (0..30_000).contains(d))
        .unwrap_or(0);
    let ended = started + chrono::Duration::milliseconds(duration);
    let identity: serde_json::Value = serde_json::from_str(&payload).map_err(StoreError::json)?;
    let text = |key: &str| identity.get(key).and_then(|v| v.as_str());
    let app = text("app_name");
    let bundle = text("bundle_id");
    let title = text("window_title");
    let url = text("url");
    let ls = text("ls_category_type");
    let rules = load_user_category_rules(tx)?;
    let cached = load_cached_classification_tx(tx, bundle)?;
    let class = crate::categorization::classify(
        &ActivityFields {
            app_name: app,
            bundle_id: bundle,
            window_title: title,
            url,
            ls_category_type: ls,
        },
        &rules,
        cached.as_ref(),
    );
    if class.category.is_none() {
        if let Some(bid) = bundle.filter(|b| !b.is_empty()) {
            enqueue_pending_tx(tx, bid, app)?;
        }
    }
    let locked = identity
        .get("is_locked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let idle = locked
        || identity
            .get("is_idle")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    let window = serde_json::to_string(&serde_json::json!([
        identity.get("pid"),
        identity.get("window_id")
    ]))
    .map_err(StoreError::json)?;
    // Segment id is keyed by the observation window plus the app/window
    // identity, not by the individual sample. A 5s heartbeat stream would
    // otherwise create one segment row per sample — ~120k rows per stream —
    // and the table grew without bound because nothing ever pruned it.
    //
    // The 30s bucket is what makes merging safe. Two samples inside one
    // bucket are less than 30s apart, so their edges are adjacent and the
    // merged interval is exactly the union of the individual edges: the
    // summed duration and the covered span stay identical to the
    // one-row-per-sample layout. Merging across a longer gap would bridge
    // an observation hole (the heartbeat was missed) and invent active time
    // the user never spent.
    let bucket = captured.div_euclid(ACTIVITY_SAMPLE_MERGE_WINDOW_MS);
    let day = started
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string();
    let seg_identity = format!(
        "{stream:?}|{window:?}|{app:?}|{bundle:?}|{title:?}|{url:?}|{idle}|{locked}|{day}|{bucket}"
    );
    let seg_id = format!("sample:{}", blake3::hash(seg_identity.as_bytes()).to_hex());
    tx.execute(
        "INSERT INTO activity_segments
         (seg_id,day,app_name,bundle_id,window_title,url,started_at,ended_at,duration_ms,is_idle,is_locked,
          category,productivity_level,event_count,updated_at,ls_category_type,source_instance_id,last_source_seq,window_identity)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,CASE WHEN ?9 > 0 THEN 1 ELSE 0 END,?14,?15,?16,?17,?18)
         ON CONFLICT(seg_id) DO UPDATE SET
           started_at=MIN(started_at,excluded.started_at),
           ended_at=MAX(ended_at,excluded.ended_at),
           duration_ms=duration_ms+excluded.duration_ms,
           event_count=event_count+(CASE WHEN excluded.duration_ms > 0 THEN 1 ELSE 0 END),
           category=COALESCE(excluded.category,category),
           productivity_level=COALESCE(excluded.productivity_level,productivity_level),
           ls_category_type=COALESCE(excluded.ls_category_type,ls_category_type),
           last_source_seq=MAX(COALESCE(last_source_seq,-1),COALESCE(excluded.last_source_seq,-1)),
           updated_at=excluded.updated_at",
        params![seg_id,day,
          app,bundle,title,url,started.to_rfc3339(),ended.to_rfc3339(),duration,idle as i64,locked as i64,
          class.category,class.level.map(productivity_level_str),Utc::now().to_rfc3339(),ls,stream,seq,window],
    ).map_err(StoreError::db)?;
    Ok(())
}

fn fold_activity_event(
    tx: &rusqlite::Transaction<'_>,
    event: &SourceEvent,
) -> Result<(), StoreError> {
    if event.source != SourceKind::Activity || event.kind != event_kind::ACTIVITY_FOCUS_V1 {
        return Ok(());
    }

    let app_name = event
        .payload
        .get("app_name")
        .and_then(serde_json::Value::as_str);
    let mut bundle_id = event
        .payload
        .get("bundle_id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty());
    let window_title = event
        .payload
        .get("window_title")
        .and_then(serde_json::Value::as_str);
    let url = event
        .payload
        .get("url")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty());
    let is_idle = event
        .payload
        .get("is_idle")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let is_locked = event
        .payload
        .get("is_locked")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let ts = event.ts;
    let ts_str = ts.to_rfc3339();
    // Local-day bucket (the day the user experienced, not UTC). chrono Local
    // gives us the system timezone; convert the UTC event ts to it.
    let day = ts
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string();

    // Carry-forward bundle when the probe briefly returns name without bid
    // (seen in production: Comet 1/417 events, Ghostty historical null rows).
    let carried_bundle: Option<String>;
    if bundle_id.is_none() {
        if let Some(name) = app_name {
            carried_bundle = tx
                .query_row(
                    r#"SELECT bundle_id FROM activity_segments
                       WHERE app_name = ?1
                         AND bundle_id IS NOT NULL AND bundle_id != ''
                         AND ended_at IS NOT NULL
                         AND (julianday(?2) - julianday(ended_at)) * 86400.0 < 120.0
                         AND (julianday(?2) - julianday(ended_at)) * 86400.0 >= 0.0
                       ORDER BY ended_at DESC LIMIT 1"#,
                    params![name, ts_str],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(StoreError::db)?;
            bundle_id = carried_bundle.as_deref();
        } else {
            carried_bundle = None;
        }
    } else {
        carried_bundle = None;
    }
    let _ = carried_bundle;

    // Classification (user rules → defaults → cache → LS UTI → family).
    let user_rules = load_user_category_rules(tx).unwrap_or_default();
    let ls_category_type = event
        .payload
        .get("ls_category_type")
        .and_then(serde_json::Value::as_str);
    let cached = load_cached_classification_tx(tx, bundle_id)?;
    let classification = crate::categorization::classify(
        &ActivityFields {
            bundle_id,
            app_name,
            window_title,
            url,
            ls_category_type,
        },
        &user_rules,
        cached.as_ref(),
    );

    // Unknown apps enter the enrichment queue (async Homebrew / iTunes).
    if classification.category.is_none() {
        if let Some(bid) = bundle_id {
            if !bid.is_empty() {
                enqueue_pending_tx(tx, bid, app_name)?;
            }
        }
    }

    // Look for a segment with the same identity that ended within the merge
    // window (heartbeat interval + slack). If found, extend it; else close
    // the previous open segment and insert a new one.
    // 30s window covers the 5s heartbeat with margin for scheduler jitter.
    let stream = event
        .payload
        .get("source_instance_id")
        .and_then(|v| v.as_str());
    let seq = event.payload.get("source_seq").and_then(|v| v.as_i64());
    let window_identity = serde_json::to_string(&serde_json::json!([
        event.payload.get("pid"),
        event.payload.get("window_id")
    ]))
    .map_err(StoreError::json)?;
    // A -> B -> A must open a fresh A; searching all matching historical A
    // intervals would erase B and double-count its time.
    let existing: Option<(String,String)> = tx.query_row(r#"
      SELECT seg_id,started_at FROM activity_segments
      WHERE seg_id=(SELECT seg_id FROM activity_segments WHERE source='auto' AND source_instance_id IS ?8 ORDER BY COALESCE(last_source_seq,-1) DESC, ended_at DESC, rowid DESC LIMIT 1)
        AND app_name IS ?1 AND bundle_id IS ?2 AND window_title IS ?3 AND url IS ?4
        AND is_idle=?5 AND is_locked=?6 AND source='auto'
        AND window_identity IS ?9
        AND (?10 IS NULL OR last_source_seq=?10-1)
        AND (julianday(?7)-julianday(ended_at))*86400.0 >= 0
        AND (julianday(?7)-julianday(ended_at))*86400.0 < 30
      "#,params![app_name,bundle_id,window_title,url,is_idle as i64,is_locked as i64,ts_str,stream,window_identity,seq],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(StoreError::db)?;

    let now = Utc::now().to_rfc3339();
    if let Some((seg_id, started_at)) = existing {
        // Extend: recompute duration from the (immutable) start to this event.
        let started_dt = chrono::DateTime::parse_from_rfc3339(&started_at)
            .map(|d| d.with_timezone(&Utc))
            .map_err(|e| StoreError::Other(format!("parse started_at: {e}")))?;
        let duration_ms = (ts - started_dt).num_milliseconds().max(0) as i64;
        tx.execute(
            r#"UPDATE activity_segments
               SET ended_at = ?1,
                   duration_ms = ?2,
                   event_count = event_count + 1,
                   updated_at = ?3, last_source_seq = ?5
               WHERE seg_id = ?4"#,
            params![ts_str, duration_ms, now, seg_id, seq],
        )
        .map_err(StoreError::db)?;
    } else {
        // Identity change (or first sample): finalize the previously open
        // segment so time from its last heartbeat → this event is attributed
        // to the *previous* app/title, not dropped as a 0ms stub.
        close_open_activity_segment(tx, &ts_str, &now, stream, seq)?;

        // New segment. Deterministic id so replays are idempotent. Includes
        // `url` so a browser tab change produces a distinct segment.
        let identity = format!(
            "{stream:?}|{seq:?}|{window_identity}|{app_name:?}|{bundle_id:?}|{window_title:?}|{url:?}|{is_idle}|{is_locked}|{ts_str}"
        );
        let seg_id = blake3::hash(identity.as_bytes()).to_hex().to_string();
        let level_str = classification.level.map(productivity_level_str);
        tx.execute(
            r#"INSERT OR IGNORE INTO activity_segments
               (seg_id, day, app_name, bundle_id, window_title, url,
                started_at, ended_at, duration_ms, is_idle, is_locked,
                category, project, productivity_level, event_count, updated_at,
                ls_category_type, source_instance_id, last_source_seq, window_identity)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10,
                       ?11, NULL, ?12, 1, ?13, ?14, ?15, ?16, ?17)"#,
            params![
                seg_id,
                day,
                app_name,
                bundle_id,
                window_title,
                url,
                ts_str,
                ts_str,
                is_idle as i64,
                is_locked as i64,
                classification.category.as_deref(),
                level_str.as_deref(),
                now,
                ls_category_type,
                stream,
                seq,
                window_identity,
            ],
        )
        .map_err(StoreError::db)?;
    }

    Ok(())
}

/// Close the most recent segment that is still within the merge window and is
/// **not** the incoming identity. Sets `ended_at` / `duration_ms` to `ts`.
fn close_open_activity_segment(
    tx: &rusqlite::Transaction<'_>,
    ts_str: &str,
    now: &str,
    stream: Option<&str>,
    seq: Option<i64>,
) -> Result<(), StoreError> {
    let prev:Option<(String,String)>=tx.query_row(r#"
      SELECT seg_id,started_at FROM activity_segments
      WHERE seg_id=(SELECT seg_id FROM activity_segments WHERE source='auto' AND source_instance_id IS ?2 ORDER BY COALESCE(last_source_seq,-1) DESC,ended_at DESC,rowid DESC LIMIT 1)
        AND (?3 IS NULL OR last_source_seq=?3-1)
        AND (julianday(?1)-julianday(ended_at))*86400.0 >= 0
        AND (julianday(?1)-julianday(ended_at))*86400.0 < 30
      "#,params![ts_str,stream,seq],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(StoreError::db)?;
    let Some((seg_id, started_at)) = prev else {
        return Ok(());
    };
    let started_dt = chrono::DateTime::parse_from_rfc3339(&started_at)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| StoreError::Other(format!("parse started_at for close: {e}")))?;
    let end_dt = chrono::DateTime::parse_from_rfc3339(ts_str)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| StoreError::Other(format!("parse end ts for close: {e}")))?;
    let duration_ms = (end_dt - started_dt).num_milliseconds().max(0) as i64;
    tx.execute(
        r#"UPDATE activity_segments
           SET ended_at = ?1,
               duration_ms = ?2,
               updated_at = ?3
           WHERE seg_id = ?4"#,
        params![ts_str, duration_ms, now, seg_id],
    )
    .map_err(StoreError::db)?;
    Ok(())
}

/// Load user-defined category rules from the `kv` table (JSON array), if any.
fn load_user_category_rules(
    tx: &rusqlite::Transaction<'_>,
) -> Result<Vec<CategoryRule>, StoreError> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT value FROM kv WHERE key = 'activity.category_rules'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(StoreError::db)?;
    match raw {
        Some(json) => serde_json::from_str(&json)
            .map_err(|e| StoreError::Other(format!("parse category rules: {e}"))),
        None => Ok(Vec::new()),
    }
}

fn load_cached_classification_tx(
    tx: &rusqlite::Transaction<'_>,
    bundle_id: Option<&str>,
) -> Result<Option<Classification>, StoreError> {
    let Some(bid) = bundle_id.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let row: Option<(Option<String>, Option<String>)> = tx
        .query_row(
            r#"SELECT category, productivity_level FROM app_category_cache
               WHERE bundle_id = ?1 AND category IS NOT NULL AND source NOT IN ('pending', 'failed')"#,
            params![bid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(StoreError::db)?;
    Ok(row.and_then(|(cat, level)| {
        cat.map(|c| Classification {
            category: Some(c),
            level: level.as_deref().and_then(parse_productivity_level),
        })
    }))
}

fn enqueue_pending_tx(
    tx: &rusqlite::Transaction<'_>,
    bundle_id: &str,
    app_name: Option<&str>,
) -> Result<(), StoreError> {
    let now = Utc::now().to_rfc3339();
    tx.execute(
        r#"INSERT INTO app_category_cache
           (bundle_id, app_name, category, productivity_level, source, confidence, updated_at)
           VALUES (?1, ?2, NULL, NULL, 'pending', 0, ?3)
           ON CONFLICT(bundle_id) DO UPDATE SET
             app_name = COALESCE(excluded.app_name, app_category_cache.app_name),
             updated_at = CASE
               WHEN app_category_cache.source IN ('pending', 'failed')
               THEN excluded.updated_at
               ELSE app_category_cache.updated_at
             END"#,
        params![bundle_id, app_name, now],
    )
    .map_err(StoreError::db)?;
    Ok(())
}

fn reapply_all_segments_tx(
    tx: &rusqlite::Transaction<'_>,
    rules: &[CategoryRule],
) -> Result<(), StoreError> {
    let mut stmt = tx
        .prepare(
            r#"SELECT seg_id, app_name, bundle_id, window_title, ls_category_type, url
               FROM activity_segments WHERE source='auto'"#,
        )
        .map_err(StoreError::db)?;
    let rows: Vec<(
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .map_err(StoreError::db)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::db)?;
    drop(stmt);

    for (seg_id, app_name, bundle_id, window_title, ls, url) in rows {
        let cached = load_cached_classification_tx(tx, bundle_id.as_deref())?;
        let fields = ActivityFields {
            app_name: app_name.as_deref(),
            bundle_id: bundle_id.as_deref(),
            window_title: window_title.as_deref(),
            url: url.as_deref(),
            ls_category_type: ls.as_deref(),
        };
        let c = crate::categorization::classify(&fields, rules, cached.as_ref());
        let level = c.level.map(productivity_level_str);
        tx.execute(
            r#"UPDATE activity_segments
               SET category = ?1, productivity_level = ?2
               WHERE seg_id = ?3"#,
            params![c.category.as_deref(), level.as_deref(), seg_id],
        )
        .map_err(StoreError::db)?;
    }
    Ok(())
}

fn parse_productivity_level(s: &str) -> Option<ProductivityLevel> {
    match s {
        "productive" => Some(ProductivityLevel::Productive),
        "neutral" => Some(ProductivityLevel::Neutral),
        "distracting" => Some(ProductivityLevel::Distracting),
        _ => None,
    }
}

fn project_browser_event(
    tx: &rusqlite::Transaction<'_>,
    event: &SourceEvent,
) -> Result<(), StoreError> {
    if event.source != SourceKind::Browser {
        return Ok(());
    }
    if !matches!(
        event.kind.as_str(),
        "browser.navigation_committed.v1"
            | "browser.document_ready.v1"
            | "browser.visibility_focus_change.v1"
            | "browser.visit_closed.v1"
    ) {
        return Ok(());
    }
    let visit_id = event
        .payload
        .get("visit_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
        .or(event.session_id);
    let Some(visit_id) = visit_id else {
        return Ok(());
    };
    let data = event
        .payload
        .get("data")
        .unwrap_or(&serde_json::Value::Null);
    let is_navigation = event.kind == "browser.navigation_committed.v1";
    let is_ready = event.kind == "browser.document_ready.v1";
    let is_visibility = event.kind == "browser.visibility_focus_change.v1";
    let is_close = event.kind == "browser.visit_closed.v1";
    let max_scroll = data
        .get("max_scroll_ratio")
        .and_then(serde_json::Value::as_f64);
    let active_ms = json_i64(data.get("active_ms"));
    let visible_ms = json_i64(data.get("visible_ms"));
    let background_ms = json_i64(data.get("background_ms"));
    let visible_now = (is_visibility
        && data
            .get("visible")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false))
        || (is_close
            && data
                .get("visible_at_close")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false));
    let identity_source = event
        .artifacts
        .iter()
        .find_map(|artifact| artifact.content_hash.as_deref())
        .or_else(|| data.get("canonical").and_then(serde_json::Value::as_str))
        .or_else(|| event.payload.get("url").and_then(serde_json::Value::as_str));
    let content_id =
        identity_source.map(|value| blake3::hash(value.as_bytes()).to_hex().to_string());
    let existing: Option<(Option<String>, String)> = tx
        .query_row(
            "SELECT content_id, snapshot_hashes FROM browser_visits WHERE visit_id = ?1",
            params![visit_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(StoreError::db)?;
    let effective_content_id = content_id
        .clone()
        .or_else(|| existing.as_ref().and_then(|item| item.0.clone()));
    let revisit_index = if let Some(content_id) = effective_content_id.as_deref() {
        Some(
            tx.query_row(
                "SELECT COUNT(1) FROM browser_visits WHERE content_id = ?1 AND visit_id <> ?2",
                params![content_id, visit_id.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .map_err(StoreError::db)?,
        )
    } else {
        None
    };
    let mut snapshot_hashes: Vec<String> = existing
        .as_ref()
        .and_then(|item| serde_json::from_str(&item.1).ok())
        .unwrap_or_default();
    for hash in event
        .artifacts
        .iter()
        .filter_map(|artifact| artifact.content_hash.clone())
    {
        if !snapshot_hashes.contains(&hash) {
            snapshot_hashes.push(hash);
        }
    }
    let snapshot_hashes = serde_json::to_string(&snapshot_hashes).map_err(StoreError::json)?;
    let now = Utc::now().to_rfc3339();
    tx.execute(
        r#"INSERT INTO browser_visits
           (visit_id, document_id, content_id, url, opened_at, document_ready_at,
            first_visible_at, last_visible_at, closed_at, active_ms, visible_ms,
            background_ms, max_scroll_ratio, revisit_index, opener_tab_id, referrer,
            transition, close_reason, extraction_status, snapshot_hashes, updated_at)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                   ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)
           ON CONFLICT(visit_id) DO UPDATE SET
             document_id=COALESCE(excluded.document_id, browser_visits.document_id),
             content_id=COALESCE(excluded.content_id, browser_visits.content_id),
             url=COALESCE(excluded.url, browser_visits.url),
             opened_at=COALESCE(browser_visits.opened_at, excluded.opened_at),
             document_ready_at=COALESCE(browser_visits.document_ready_at, excluded.document_ready_at),
             first_visible_at=COALESCE(browser_visits.first_visible_at, excluded.first_visible_at),
             last_visible_at=COALESCE(excluded.last_visible_at, browser_visits.last_visible_at),
             closed_at=COALESCE(excluded.closed_at, browser_visits.closed_at),
             active_ms=COALESCE(excluded.active_ms, browser_visits.active_ms),
             visible_ms=COALESCE(excluded.visible_ms, browser_visits.visible_ms),
             background_ms=COALESCE(excluded.background_ms, browser_visits.background_ms),
             max_scroll_ratio=CASE
               WHEN excluded.max_scroll_ratio IS NULL THEN browser_visits.max_scroll_ratio
               WHEN browser_visits.max_scroll_ratio IS NULL THEN excluded.max_scroll_ratio
               ELSE MAX(browser_visits.max_scroll_ratio, excluded.max_scroll_ratio)
             END,
             revisit_index=COALESCE(excluded.revisit_index, browser_visits.revisit_index),
             opener_tab_id=COALESCE(excluded.opener_tab_id, browser_visits.opener_tab_id),
             referrer=COALESCE(excluded.referrer, browser_visits.referrer),
             transition=COALESCE(excluded.transition, browser_visits.transition),
             close_reason=COALESCE(excluded.close_reason, browser_visits.close_reason),
             extraction_status=COALESCE(excluded.extraction_status, browser_visits.extraction_status),
             snapshot_hashes=excluded.snapshot_hashes,
             updated_at=excluded.updated_at"#,
        params![
            visit_id.to_string(),
            event.payload.get("document_id").and_then(serde_json::Value::as_str),
            content_id,
            event.payload.get("url").and_then(serde_json::Value::as_str),
            is_navigation.then(|| event.ts.to_rfc3339()),
            is_ready.then(|| event.ts.to_rfc3339()),
            visible_now.then(|| event.ts.to_rfc3339()),
            visible_now.then(|| event.ts.to_rfc3339()),
            is_close.then(|| event.ts.to_rfc3339()),
            active_ms,
            visible_ms,
            background_ms,
            max_scroll,
            revisit_index,
            json_i64(data.get("opener_tab_id")),
            data.get("referrer").and_then(serde_json::Value::as_str),
            data.get("transition").and_then(serde_json::Value::as_str),
            data.get("close_reason").and_then(serde_json::Value::as_str),
            data.get("extraction_status").and_then(serde_json::Value::as_str),
            snapshot_hashes,
            now,
        ],
    )
    .map_err(StoreError::db)?;
    Ok(())
}

fn json_i64(value: Option<&serde_json::Value>) -> Option<i64> {
    value.and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_f64().map(|number| number.round() as i64))
    })
}

fn upsert_session_tx(
    tx: &rusqlite::Transaction<'_>,
    session: &ActivitySession,
) -> Result<(), StoreError> {
    upsert_session_on(tx, session)
}

fn upsert_session_on(conn: &Connection, session: &ActivitySession) -> Result<(), StoreError> {
    conn.execute(
        r#"INSERT INTO activity_sessions
           (id, started_at, ended_at, primary_app, primary_bundle, trigger, snapshot_count, status)
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
           ON CONFLICT(id) DO UPDATE SET
             ended_at=excluded.ended_at,
             primary_app=excluded.primary_app,
             primary_bundle=excluded.primary_bundle,
             trigger=excluded.trigger,
             snapshot_count=excluded.snapshot_count,
             status=excluded.status"#,
        params![
            session.id.to_string(),
            session.started_at.to_rfc3339(),
            session.ended_at.map(|t| t.to_rfc3339()),
            session.primary_app,
            session.primary_bundle,
            session.trigger,
            session.snapshot_count as i64,
            session.status.as_str(),
        ],
    )
    .map_err(StoreError::db)?;
    Ok(())
}

fn reclaim_stale_running_on(
    conn: &Connection,
    kind: &str,
    now: DateTime<Utc>,
    stale_for: chrono::Duration,
) -> Result<usize, StoreError> {
    let cutoff = (now - stale_for).to_rfc3339();
    let n = conn
        .execute(
            r#"UPDATE jobs
               SET status = 'pending', available_at = ?1, updated_at = ?1,
                   last_error = COALESCE(last_error, 'reclaimed stale running')
               WHERE kind = ?2 AND status = 'running' AND updated_at < ?3"#,
            params![now.to_rfc3339(), kind, cutoff],
        )
        .map_err(StoreError::db)?;
    Ok(n)
}

fn optional_sql_ts(value: Option<String>) -> Option<DateTime<Utc>> {
    value
        .and_then(|value| DateTime::parse_from_rfc3339(&value).ok())
        .map(|value| value.with_timezone(&Utc))
}

fn load_artifacts(conn: &Connection, event_id: Uuid) -> Result<Vec<ArtifactRef>, StoreError> {
    let mut stmt = conn
        .prepare(
            r#"SELECT id, media_type, path, bytes, content_hash
               FROM artifacts WHERE event_id = ?1 ORDER BY ordinal ASC"#,
        )
        .map_err(StoreError::db)?;
    let rows = stmt
        .query_map(params![event_id.to_string()], |row| {
            Ok(ArtifactRef {
                id: parse_uuid(row.get::<_, String>(0)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                media_type: row.get(1)?,
                path: row.get(2)?,
                bytes: row.get::<_, Option<i64>>(3)?.map(|b| b as u64),
                content_hash: row.get(4)?,
            })
        })
        .map_err(StoreError::db)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(StoreError::db)?);
    }
    Ok(out)
}

fn row_to_event(row: EventRow) -> Result<SourceEvent, StoreError> {
    let source: SourceKind = serde_json::from_str(&row.source).map_err(StoreError::json)?;
    let payload = serde_json::from_str(&row.payload).map_err(StoreError::json)?;
    Ok(SourceEvent {
        id: parse_uuid(row.id)?,
        source,
        kind: row.kind,
        ts: parse_ts(row.ts)?,
        session_id: match row.session_id {
            Some(s) => Some(parse_uuid(s)?),
            None => None,
        },
        payload,
        artifacts: Vec::new(),
    })
}

fn parse_uuid(s: impl AsRef<str>) -> Result<Uuid, StoreError> {
    Uuid::parse_str(s.as_ref()).map_err(|e| StoreError::Other(format!("uuid: {e}")))
}

fn parse_ts(s: impl AsRef<str>) -> Result<DateTime<Utc>, StoreError> {
    DateTime::parse_from_rfc3339(s.as_ref())
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| StoreError::Other(format!("timestamp: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EventStore;
    use lumen_types::event_kind;
    use serde_json::json;
    use tempfile::tempdir;

    #[tokio::test]
    async fn append_survives_reopen() {
        let dir = tempdir().unwrap();
        let id = {
            let store = SqliteStore::open(dir.path()).unwrap();
            let mut event = SourceEvent::new(
                SourceKind::Screen,
                event_kind::SCREENSHOT_V1,
                json!({"reason": "test"}),
            );
            let art = store.blobs().put_bytes("image/png", b"png-bytes").unwrap();
            event.artifacts.push(art);
            let id = event.id;
            store.append(vec![event]).await.unwrap();
            assert_eq!(store.len().await.unwrap(), 1);
            id
        };

        let store = SqliteStore::open(dir.path()).unwrap();
        assert_eq!(store.len().await.unwrap(), 1);
        let got = store.get(id).await.unwrap().expect("event");
        assert_eq!(got.kind, event_kind::SCREENSHOT_V1);
        assert_eq!(got.artifacts.len(), 1);
        assert_eq!(
            store.blobs().read_relative(&got.artifacts[0].path).unwrap(),
            b"png-bytes"
        );
    }

    #[tokio::test]
    async fn event_count_by_kind_counts_raw_kind_values() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        store
            .append(vec![
                SourceEvent::new(
                    SourceKind::Audio,
                    event_kind::AUDIO_CHUNK_V1,
                    json!({"text": "one"}),
                ),
                SourceEvent::new(
                    SourceKind::Audio,
                    event_kind::AUDIO_CHUNK_V1,
                    json!({"text": "two"}),
                ),
                SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({})),
            ])
            .await
            .unwrap();

        assert_eq!(
            store
                .event_count_by_kind(event_kind::AUDIO_CHUNK_V1)
                .unwrap(),
            2
        );
        assert_eq!(
            store
                .event_count_by_kind(event_kind::SCREENSHOT_V1)
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .overview_range_counts("1970-01-01", "2999-12-31")
                .unwrap(),
            (3, 0, 2)
        );
    }

    #[tokio::test]
    async fn idempotent_artifact_batch_can_be_replayed_without_duplication() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let event = SourceEvent::new(
            SourceKind::Browser,
            "browser.document_ready.v1",
            json!({"url": "https://example.test/article"}),
        );
        let input = EventWithArtifacts {
            event: event.clone(),
            artifacts: vec![ArtifactInput {
                media_type: "text/markdown".into(),
                bytes: b"Synthetic article body".to_vec(),
            }],
        };

        let first = store
            .append_idempotent_with_artifacts(vec![input.clone()])
            .unwrap();
        let mut conflicting_replay = input;
        conflicting_replay.artifacts[0].bytes = b"Conflicting replay body".to_vec();
        let replay = store
            .append_idempotent_with_artifacts(vec![conflicting_replay])
            .unwrap();

        assert_eq!((first.accepted, first.duplicates), (1, 0));
        assert_eq!((replay.accepted, replay.duplicates), (0, 1));
        let stored = store.get(event.id).await.unwrap().unwrap();
        assert_eq!(stored.artifacts.len(), 1);
        assert_eq!(
            store
                .blobs()
                .read_relative(&stored.artifacts[0].path)
                .unwrap(),
            b"Synthetic article body"
        );
        assert_eq!(
            store.blobs().total_bytes().unwrap(),
            b"Synthetic article body".len() as u64
        );
    }

    #[test]
    fn concurrent_blob_intake_cannot_race_past_the_limit() {
        let dir = tempdir().unwrap();
        let store = std::sync::Arc::new(SqliteStore::open(dir.path()).unwrap());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for body in [b"body-one".to_vec(), b"body-two".to_vec()] {
            let store = std::sync::Arc::clone(&store);
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let record = EventWithArtifacts {
                    event: SourceEvent::new(
                        SourceKind::Browser,
                        "browser.document_ready.v1",
                        json!({}),
                    ),
                    artifacts: vec![ArtifactInput {
                        media_type: "text/markdown".into(),
                        bytes: body,
                    }],
                };
                barrier.wait();
                store
                    .append_idempotent_with_artifacts_up_to(vec![record], 8)
                    .unwrap()
            }));
        }
        let outcomes = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| matches!(outcome, BlobLimitedAppendOutcome::Appended(_)))
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| matches!(outcome, BlobLimitedAppendOutcome::LimitExceeded))
                .count(),
            1
        );
        assert_eq!(store.blobs().total_bytes().unwrap(), 8);
    }

    #[tokio::test]
    async fn source_export_uses_a_monotonic_cursor() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        store
            .append(vec![
                SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({})),
                SourceEvent::new(
                    SourceKind::Browser,
                    "browser.navigation_committed.v1",
                    json!({"visit_id": "00000000-0000-4000-8000-000000000010"}),
                ),
                SourceEvent::new(
                    SourceKind::Browser,
                    "browser.visit_closed.v1",
                    json!({"visit_id": "00000000-0000-4000-8000-000000000010"}),
                ),
            ])
            .await
            .unwrap();

        let first = store
            .list_source_after_cursor(&SourceKind::Browser, 0, 1)
            .unwrap();
        let second = store
            .list_source_after_cursor(&SourceKind::Browser, first[0].cursor, 10)
            .unwrap();

        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert!(second[0].cursor > first[0].cursor);
        assert_eq!(second[0].event.kind, "browser.visit_closed.v1");
    }

    #[test]
    fn browser_visit_projection_is_updated_from_accepted_events() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let visit_id = Uuid::parse_str("00000000-0000-4000-8000-000000000301").unwrap();
        let mut opened = SourceEvent::new(
            SourceKind::Browser,
            "browser.navigation_committed.v1",
            json!({
                "visit_id": visit_id,
                "document_id": "fixture-document",
                "url": "https://example.test/article",
                "data": {"transition": "typed", "opener_tab_id": 7}
            }),
        );
        opened.session_id = Some(visit_id);
        let mut ready = SourceEvent::new(
            SourceKind::Browser,
            "browser.document_ready.v1",
            json!({
                "visit_id": visit_id,
                "document_id": "fixture-document",
                "url": "https://example.test/article",
                "data": {
                    "canonical": "https://example.test/article",
                    "referrer": "https://example.test/index",
                    "extraction_status": "success"
                }
            }),
        );
        ready.session_id = Some(visit_id);
        let mut visible = SourceEvent::new(
            SourceKind::Browser,
            "browser.visibility_focus_change.v1",
            json!({
                "visit_id": visit_id,
                "document_id": "fixture-document",
                "url": "https://example.test/article",
                "data": {"visible": true, "focused": true, "max_scroll_ratio": 0.5}
            }),
        );
        visible.session_id = Some(visit_id);
        let mut closed = SourceEvent::new(
            SourceKind::Browser,
            "browser.visit_closed.v1",
            json!({
                "visit_id": visit_id,
                "document_id": "fixture-document",
                "url": "https://example.test/article",
                "data": {
                    "active_ms": 12000.0,
                    "visible_ms": 15000.0,
                    "background_ms": 3000.0,
                    "visible_at_close": true,
                    "max_scroll_ratio": 0.75,
                    "close_reason": "pagehide"
                }
            }),
        );
        closed.session_id = Some(visit_id);

        store
            .append_idempotent_with_artifacts(vec![
                EventWithArtifacts {
                    event: opened,
                    artifacts: vec![],
                },
                EventWithArtifacts {
                    event: ready,
                    artifacts: vec![ArtifactInput {
                        media_type: "text/markdown".into(),
                        bytes: b"fixture body".to_vec(),
                    }],
                },
                EventWithArtifacts {
                    event: visible,
                    artifacts: vec![],
                },
                EventWithArtifacts {
                    event: closed,
                    artifacts: vec![],
                },
            ])
            .unwrap();

        let visit = store.get_browser_visit(visit_id).unwrap().unwrap();
        assert_eq!(visit.document_id.as_deref(), Some("fixture-document"));
        assert_eq!(visit.active_ms, Some(12_000));
        assert_eq!(visit.visible_ms, Some(15_000));
        assert_eq!(visit.background_ms, Some(3_000));
        assert_eq!(visit.max_scroll_ratio, Some(0.75));
        assert!(visit.content_id.is_some());
        assert!(visit.first_visible_at.is_some());
        assert!(visit.last_visible_at.is_some());
        assert_eq!(visit.revisit_index, Some(0));
        assert_eq!(visit.opener_tab_id, Some(7));
        assert_eq!(
            visit.referrer.as_deref(),
            Some("https://example.test/index")
        );
        assert_eq!(visit.transition.as_deref(), Some("typed"));
        assert_eq!(visit.snapshot_hashes.len(), 1);
        assert_eq!(visit.close_reason.as_deref(), Some("pagehide"));
    }

    #[tokio::test]
    async fn wipe_clears_events_and_blobs() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        store
            .put_and_append(
                SourceEvent::new(SourceKind::Audio, event_kind::AUDIO_CHUNK_V1, json!({})),
                "audio/wav",
                b"RIFF",
            )
            .unwrap();
        assert_eq!(store.len().await.unwrap(), 1);
        store
            .put_liveness_snapshot(
                Utc::now(),
                Some("Safari"),
                None,
                &[crate::LivenessFrameInput {
                    display_id: 1,
                    display_index: 0,
                    is_main: true,
                    media_type: "image/jpeg".into(),
                    width: 2,
                    height: 2,
                    bytes: b"jpeg".to_vec(),
                }],
            )
            .unwrap();
        assert!(store.last_liveness().unwrap().is_some());
        store.wipe_all().await.unwrap();
        assert_eq!(store.len().await.unwrap(), 0);
        assert!(store.list_recent(10).await.unwrap().is_empty());
        assert!(store.last_liveness().unwrap().is_none());
    }

    #[test]
    fn liveness_overwrite_is_not_an_event_or_blob() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        store
            .put_liveness_snapshot(
                Utc::now(),
                Some("Safari"),
                Some("com.apple.Safari"),
                &[crate::LivenessFrameInput {
                    display_id: 1,
                    display_index: 0,
                    is_main: true,
                    media_type: "image/jpeg".into(),
                    width: 8,
                    height: 8,
                    bytes: b"frame-one".to_vec(),
                }],
            )
            .unwrap();
        store
            .put_liveness_snapshot(
                Utc::now(),
                Some("Mail"),
                None,
                &[crate::LivenessFrameInput {
                    display_id: 1,
                    display_index: 0,
                    is_main: true,
                    media_type: "image/jpeg".into(),
                    width: 8,
                    height: 8,
                    bytes: b"frame-two".to_vec(),
                }],
            )
            .unwrap();
        assert_eq!(store.total_event_count().unwrap(), 0);
        assert_eq!(store.blobs().total_bytes().unwrap(), 0);
        let meta = store.last_liveness().unwrap().unwrap();
        assert_eq!(meta.app_name.as_deref(), Some("Mail"));
        assert_eq!(meta.displays.len(), 1);
        assert_eq!(
            std::fs::read(dir.path().join(&meta.displays[0].path)).unwrap(),
            b"frame-two"
        );
    }

    #[test]
    fn skip_pending_jobs_marks_open_rows() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let ev = SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({}));
        let eid = ev.id;
        store.append_event(ev).unwrap();
        store.enqueue_job(eid, "ax_screen").unwrap();
        let n = store
            .skip_pending_jobs("ax_screen", "ax_unavailable")
            .unwrap();
        assert_eq!(n, 1);
        let jobs = store.list_jobs(10).unwrap();
        assert_eq!(jobs[0].status, JobStatus::Skipped);
        assert_eq!(jobs[0].last_error.as_deref(), Some("ax_unavailable"));
        assert_eq!(
            store
                .skip_pending_jobs("ax_screen", "ax_unavailable")
                .unwrap(),
            0
        );
    }

    #[test]
    fn persist_closed_history_slots_keeps_ready_narrative() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let start = Utc::now() - chrono::Duration::minutes(25);
        let end = start + chrono::Duration::minutes(10);
        store
            .add_manual_segment(start, end, "Safari", Some("Inbox"), None, None)
            .unwrap();
        let wrote = store.persist_closed_history_slots().unwrap();
        assert!(wrote >= 1);
        let day = start
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        let listed = store.list_history_slots(&day).unwrap();
        let slot = listed
            .iter()
            .find(|s| s.slot_end <= Utc::now())
            .cloned()
            .expect("closed slot");
        store
            .apply_slot_narrative(
                slot.slot_start,
                "Wrote the PR",
                "Safari on Inbox.",
                "ready",
                None,
            )
            .unwrap();
        store.persist_closed_history_slots().unwrap();
        let again = store.list_history_slots(&day).unwrap();
        let kept = again
            .iter()
            .find(|s| s.slot_start == slot.slot_start)
            .unwrap();
        assert_eq!(kept.title, "Wrote the PR");
        assert_eq!(kept.body, "Safari on Inbox.");
        assert_eq!(kept.narrative_status, "ready");
        let pending = store.list_closed_slots_needing_narrative(8).unwrap();
        assert!(pending.iter().all(|s| s.slot_start != slot.slot_start));
        let missing = store.list_ready_slots_missing_skill(8).unwrap();
        assert!(missing.iter().any(|s| s.slot_start == slot.slot_start));
        store
            .apply_slot_narrative(
                slot.slot_start,
                "Wrote the PR",
                "Safari on Inbox.",
                "ready",
                Some(&[]),
            )
            .unwrap();
        let missing = store.list_ready_slots_missing_skill(8).unwrap();
        assert!(missing.iter().all(|s| s.slot_start != slot.slot_start));
    }

    #[test]
    fn list_narrative_candidates_includes_yesterday_late_slot() {
        use chrono::TimeZone;

        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        // A 23:50 segment on *yesterday*: its slot closes at 00:00, so after
        // the day rolls over it no longer belongs to today's fold.
        let start_local = (chrono::Local::now() - chrono::Duration::days(1))
            .date_naive()
            .and_hms_opt(23, 50, 0)
            .expect("valid time");
        let start = chrono::Local
            .from_local_datetime(&start_local)
            .single()
            .expect("unambiguous time")
            .with_timezone(&Utc);
        let end = start + chrono::Duration::minutes(5);
        store
            .add_manual_segment(start, end, "Safari", Some("Inbox"), None, None)
            .unwrap();

        let floored_start = chrono::Local
            .from_local_datetime(
                &start_local
                    .date()
                    .and_hms_opt(23, 45, 0)
                    .expect("valid time"),
            )
            .single()
            .expect("unambiguous time")
            .with_timezone(&Utc);
        let pending = store.list_closed_slots_needing_narrative(8).unwrap();
        assert!(
            pending.iter().any(|s| s.slot_start == floored_start),
            "yesterday 23:45 closed slot must still be narratable the next day; got {:?}",
            pending.iter().map(|s| s.slot_start).collect::<Vec<_>>()
        );
    }

    #[test]
    fn persist_closed_history_slots_extracts_ax_digest() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let start = Utc::now() - chrono::Duration::minutes(25);
        let end = start + chrono::Duration::minutes(10);
        store
            .add_manual_segment(start, end, "Ghostty", Some("herdr"), None, None)
            .unwrap();

        let mut shot = SourceEvent::new(
            SourceKind::Screen,
            event_kind::SCREENSHOT_V1,
            json!({
                "app_name": "Ghostty",
                "window_title": "herdr",
                "bundle_id": "com.mitchellh.ghostty",
                "pid": 42,
            }),
        );
        shot.ts = start + chrono::Duration::minutes(1);
        let eid = shot.id;
        store.append_event(shot).unwrap();
        store
            .insert_derived(
                eid,
                "ax.v1",
                json!({
                    "payload_version": 1,
                    "text": "herdr\nWelcome to Kimi Code!\n任务转派与历史状态清理机制已经落地",
                    "app_name": "Ghostty",
                    "window_title": "herdr",
                    "document_path": "/Users/chris/source/lumen-navi",
                    "desynced": false,
                })
                .to_string(),
            )
            .unwrap();

        store.persist_closed_history_slots().unwrap();
        let day = start
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        let listed = store.list_history_slots(&day).unwrap();
        let slot = listed
            .iter()
            .find(|s| s.narrative_status == "extracted")
            .cloned()
            .unwrap_or_else(|| {
                panic!(
                    "no extracted slot; listed={:?}",
                    listed
                        .iter()
                        .map(|s| (
                            s.slot_start,
                            s.narrative_status.clone(),
                            s.title.clone(),
                            s.body.clone()
                        ))
                        .collect::<Vec<_>>()
                )
            });
        assert!(
            slot.body.contains("Kimi") || slot.body.contains("任务转派"),
            "body={}",
            slot.body
        );
        assert!(!slot.body.contains("这段时间在Ghostty → herdr上"));

        let pending = store.list_closed_slots_needing_narrative(8).unwrap();
        assert!(pending.iter().any(|s| s.slot_start == slot.slot_start));
    }

    #[tokio::test]
    async fn enqueue_job_persists() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let event = SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({}));
        let eid = event.id;
        store.append(vec![event]).await.unwrap();
        assert!(store.enqueue_job(eid, "ocr_screen").unwrap().is_some());
        assert!(store.enqueue_job(eid, "ocr_screen").unwrap().is_none()); // dedup open
        let jobs = store.list_jobs(10).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].kind, "ocr_screen");
        assert_eq!(jobs[0].status, JobStatus::Pending);

        let claimed = store.claim_pending_jobs("ocr_screen", 10).unwrap();
        assert_eq!(claimed.len(), 1);
        store
            .complete_job(claimed[0].id, JobStatus::Done, None)
            .unwrap();
        // can enqueue again after done? unique only on pending/running — yes
        assert!(store.enqueue_job(eid, "ocr_screen").unwrap().is_some());
    }

    #[tokio::test]
    async fn derived_upsert_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let event = SourceEvent::new(
            SourceKind::Screen,
            lumen_types::event_kind::SCREENSHOT_V1,
            serde_json::json!({}),
        );
        let eid = event.id;
        store.append(vec![event]).await.unwrap();
        let a = store
            .insert_derived(eid, "ocr.v1", r#"{"text":"a"}"#)
            .unwrap();
        let b = store
            .insert_derived(eid, "ocr.v1", r#"{"text":"b"}"#)
            .unwrap();
        assert_eq!(a, b);
        let list = store.list_derived_for_event(eid).unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].2.contains("\"b\""));
    }

    #[tokio::test]
    async fn ocr_search_indexes_on_insert_derived() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let event = SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({}));
        let eid = event.id;
        store.append(vec![event]).await.unwrap();
        store
            .insert_derived(
                eid,
                "ocr.v1",
                r#"{"payload_version":1,"text":"unique-lumen-navi alpha 中文检索","confidence":0.9}"#,
            )
            .unwrap();
        assert_eq!(store.ocr_doc_count().unwrap(), 1);

        let hits = store.search_ocr("unique-lumen-navi", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].event_id, eid);
        assert!(hits[0].text_preview.contains("unique-lumen-navi"));

        let zh = store.search_ocr("中文", 10).unwrap();
        assert_eq!(zh.len(), 1);

        // Reindex rebuilds from derived without loss.
        let n = store.reindex_ocr_docs().unwrap();
        assert_eq!(n, 1);
        assert_eq!(store.ocr_doc_count().unwrap(), 1);
        assert_eq!(store.search_ocr("alpha", 5).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn ocr_search_empty_query_is_empty() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        assert!(store.search_ocr("   ", 10).unwrap().is_empty());
        assert!(store.search_ocr("!!!", 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_timeline_includes_text_and_artifact() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let mut event = SourceEvent::new(
            SourceKind::Screen,
            event_kind::SCREENSHOT_V1,
            json!({"app_name": "Safari", "window_title": "Example"}),
        );
        let art = store.blobs().put_bytes("image/jpeg", b"fake-jpeg").unwrap();
        event.artifacts.push(art);
        let eid = event.id;
        store.append(vec![event]).await.unwrap();
        store
            .insert_derived(
                eid,
                "ocr.v1",
                r#"{"text":"hello timeline preview text","confidence":0.5}"#,
            )
            .unwrap();
        let items = store
            .list_timeline(TimelineQuery {
                limit: 10,
                app_contains: "Safari".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, eid);
        assert_eq!(items[0].app_name.as_deref(), Some("Safari"));
        assert!(items[0]
            .text_preview
            .as_deref()
            .unwrap_or("")
            .contains("timeline"));
        assert_eq!(items[0].media_type.as_deref(), Some("image/jpeg"));
        assert!(items[0].artifact_path.is_some());

        let body = store.build_day_summary_body(&Utc::now().format("%Y-%m-%d").to_string());
        assert!(body.is_ok());
        assert!(body.unwrap().contains("Screenshots"));
    }

    #[tokio::test]
    async fn list_timeline_surfaces_title_missing_reason() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let event = SourceEvent::new(
            SourceKind::Screen,
            event_kind::SCREENSHOT_V1,
            json!({
                "app_name": "Safari",
                "window_title": null,
                "window_title_missing_reason": "no_window"
            }),
        );
        store.append(vec![event]).await.unwrap();
        let items = store
            .list_timeline(TimelineQuery {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(items[0].window_title, None);
        assert_eq!(
            items[0].window_title_missing_reason.as_deref(),
            Some("no_window")
        );
    }

    #[test]
    fn sanitize_fts_keeps_cjk_and_alnum() {
        let q = sanitize_fts_query("hello, 世界检索!!");
        assert!(q.contains("hello"));
        assert!(q.contains("世界检索"));
        // tokens shorter than 3 chars are dropped for trigram FTS
        assert!(sanitize_fts_query("中文").is_empty());
        assert!(like_pattern("中文").is_some());
    }

    fn sequenced_focus(stream: &str, seq: i64, offset: i64, app: &str) -> SourceEvent {
        let mut event = SourceEvent::new(
            SourceKind::Activity,
            event_kind::ACTIVITY_FOCUS_V1,
            json!({
                "app_name":app,"bundle_id":format!("test.{app}"),"window_title":"synthetic","is_idle":false,"is_locked":false,
                "source_instance_id":stream,"source_seq":seq,"window_id":1,"pid":123,"heartbeat":true
            }),
        );
        event.ts = DateTime::parse_from_rfc3339("2026-09-10T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + chrono::Duration::seconds(offset);
        event
    }

    #[test]
    fn sequenced_activity_samples_merge_per_bucket_without_losing_duration() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        // 12 heartbeats, 5s apart, one app. Every heartbeat used to write its
        // own segment row, which is what grew the table without bound.
        for seq in 1..=12i64 {
            store
                .append_event(sequenced_focus("s", seq, (seq - 1) * 5, "Safari"))
                .unwrap();
        }
        let conn = store.conn.lock().unwrap();
        let (rows, total): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(1), COALESCE(SUM(duration_ms),0)
                   FROM activity_segments WHERE seg_id LIKE 'sample:%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(
            rows < 12,
            "heartbeats of one app must merge into fewer rows, got {rows}"
        );
        assert_eq!(
            total, 55_000,
            "merged rows must keep the summed edge duration"
        );
        drop(conn);
    }

    #[test]
    fn sequenced_activity_samples_do_not_bridge_observation_gap() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        // A 60s hole in the heartbeat has to stay a hole: merging across it
        // would invent a minute of active time the user never spent.
        store
            .append_event(sequenced_focus("s", 1, 0, "Safari"))
            .unwrap();
        store
            .append_event(sequenced_focus("s", 2, 60, "Safari"))
            .unwrap();
        let conn = store.conn.lock().unwrap();
        let (rows, total): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(1), COALESCE(SUM(duration_ms),0)
                   FROM activity_segments WHERE seg_id LIKE 'sample:%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(rows, 2, "the two sides of the hole must not merge");
        assert_eq!(
            total, 0,
            "a gap longer than the merge window carries no observed time"
        );
        let widest_ms: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(CAST((julianday(ended_at)-julianday(started_at))*86400000 AS INTEGER)),0)
                   FROM activity_segments WHERE seg_id LIKE 'sample:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            widest_ms <= 30_000,
            "no merged segment may span more than the merge window: {widest_ms}ms"
        );
        drop(conn);
    }

    #[test]
    fn activity_sample_retention_prunes_old_rows_only() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        for seq in 1..=2i64 {
            store
                .append_event(sequenced_focus("s", seq, (seq - 1) * 5, "Safari"))
                .unwrap();
        }
        for seq in 3..=4i64 {
            store
                .append_event(sequenced_focus("s", seq, (seq - 1) * 5, "Mail"))
                .unwrap();
        }
        // A folded (non-heartbeat) segment is the real per-app history and
        // must survive the heartbeat retention.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO activity_segments
                   (seg_id,day,app_name,window_title,started_at,ended_at,duration_ms,is_idle,updated_at)
                 VALUES ('auto-keep','2026-09-10','Safari','old',
                         '2026-09-10T12:00:00.000+00:00','2026-09-10T12:10:00.000+00:00',
                         600000,0,'2026-09-10T12:10:00.000+00:00')",
                [],
            )
            .unwrap();
        }

        // Cutoff between the second and the third heartbeat.
        let cutoff = DateTime::parse_from_rfc3339("2026-09-10T12:00:07Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(store.prune_activity_samples_before(cutoff).unwrap(), 2);

        let conn = store.conn.lock().unwrap();
        let samples_left: i64 = conn
            .query_row("SELECT COUNT(1) FROM activity_samples", [], |r| r.get(0))
            .unwrap();
        assert_eq!(samples_left, 2, "only the samples before the cutoff go");
        let identities_left: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM activity_sample_identities",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(identities_left, 2, "one identity per app");
        drop(conn);

        // The identity of the pruned Safari samples is now unreferenced.
        assert_eq!(store.prune_orphan_activity_sample_identities().unwrap(), 1);
        let conn = store.conn.lock().unwrap();
        let (identities, referenced): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT COUNT(1) FROM activity_sample_identities),
                        (SELECT COUNT(DISTINCT identity_id) FROM activity_samples)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(identities, referenced, "no unreferenced identity may remain");
        drop(conn);

        // Heartbeat segments older than the cutoff go; folded ones stay.
        let before: i64 = {
            let conn = store.conn.lock().unwrap();
            conn.query_row(
                "SELECT COUNT(1) FROM activity_segments WHERE seg_id LIKE 'sample:%'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let pruned = store.prune_activity_segments_before(cutoff).unwrap();
        let conn = store.conn.lock().unwrap();
        let after: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM activity_segments WHERE seg_id LIKE 'sample:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(before - after, pruned as i64);
        let stale: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM activity_segments
                   WHERE seg_id LIKE 'sample:%' AND started_at < ?1",
                params![cutoff.to_rfc3339_opts(chrono::SecondsFormat::Millis, false)],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stale, 0, "no heartbeat segment older than the cutoff");
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM activity_segments WHERE seg_id = 'auto-keep'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 1, "folded segments are the durable history");
        drop(conn);
    }

    #[test]
    fn source_order_replay_matches_live_and_does_not_revive_old_window() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let live = SqliteStore::open(a.path()).unwrap();
        let replay = SqliteStore::open(b.path()).unwrap();
        let mut events = vec![
            sequenced_focus("s", 1, 0, "A"),
            sequenced_focus("s", 2, 5, "B"),
            sequenced_focus("s", 3, 10, "A"),
            sequenced_focus("s", 4, 15, "A"),
        ];
        // Real focus timestamps have submillisecond precision and changed
        // focus events use the general events path, unlike heartbeats.
        for (i, e) in events.iter_mut().enumerate() {
            e.ts += chrono::Duration::microseconds(987 + i as i64 * 333);
            e.payload["heartbeat"] = json!(i == 3);
        }
        for e in &events {
            live.append_event(e.clone()).unwrap();
        }
        for i in [0, 2, 3, 1, 2] {
            replay.append_event(events[i].clone()).unwrap();
        }
        let day = events[0]
            .ts
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        let x = live.list_activity_segments(&day).unwrap();
        let y = replay.list_activity_segments(&day).unwrap();
        assert_eq!(
            serde_json::to_value(&x).unwrap(),
            serde_json::to_value(&y).unwrap()
        );
        assert_eq!(x.iter().map(|r| r.duration_ms).sum::<i64>(), 15_001);
        assert_eq!(
            x.iter()
                .filter(|r| r.app_name.as_deref() == Some("A"))
                .map(|r| r.duration_ms)
                .sum::<i64>(),
            10_001
        );
        assert_eq!(x.len(), 3);
        let conn = replay.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM activity_samples", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            4
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM activity_sample_identities", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn changed_focus_replay_is_idempotent_and_conflicts_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let mut event = sequenced_focus("focus", 1, 0, "A");
        event.payload["heartbeat"] = json!(false);
        store.append_event(event.clone()).unwrap();
        store.append_event(event.clone()).unwrap();
        let record = |event| EventWithArtifacts {
            event,
            artifacts: vec![],
        };
        let result = store
            .append_idempotent_with_artifacts(vec![record(event.clone())])
            .unwrap();
        assert_eq!(
            result,
            IdempotentAppendOutcome {
                accepted: 0,
                duplicates: 1
            }
        );
        let mut conflict = event.clone();
        conflict.payload["window_title"] = json!("different");
        assert!(store.append_event(conflict.clone()).is_err());
        assert!(store
            .append_idempotent_with_artifacts(vec![record(conflict)])
            .is_err());
        let mut reused_sequence = event.clone();
        reused_sequence.id = Uuid::new_v4();
        assert!(store.append_event(reused_sequence).is_err());
        let second = sequenced_focus("focus", 2, 5, "A");
        let mut bad = second.clone();
        bad.payload["source_seq"] = json!(3);
        assert!(store
            .append_idempotent_with_artifacts(vec![record(second), record(bad)])
            .is_err());
        let conn = store.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM activity_samples", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn late_sample_updates_only_adjacent_intervals() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        for seq in (1..=100).filter(|s| *s != 2) {
            store
                .append_event(sequenced_focus("long", seq, seq * 5, "A"))
                .unwrap();
        }
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch("CREATE TEMP TABLE projection_writes(id TEXT);
             CREATE TEMP TRIGGER count_projection_insert AFTER INSERT ON activity_segments BEGIN INSERT INTO projection_writes VALUES(new.seg_id); END;
             CREATE TEMP TRIGGER count_projection_update AFTER UPDATE ON activity_segments BEGIN INSERT INTO projection_writes VALUES(new.seg_id); END;").unwrap();
        }
        store
            .append_event(sequenced_focus("long", 2, 10, "A"))
            .unwrap();
        let conn = store.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM projection_writes", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        let plan: String = conn.query_row("EXPLAIN QUERY PLAN SELECT seg_id FROM activity_segments WHERE julianday(ended_at)>=julianday(?1) AND julianday(started_at)<julianday(?2)",params!["2026-09-10","2026-09-11"],|r|r.get(3)).unwrap();
        assert!(plan.contains("idx_activity_segments_end_time"), "{plan}");
    }

    #[test]
    fn restart_gap_and_window_lifetime_are_not_merged() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        for event in [
            sequenced_focus("before", 1, 0, "A"),
            sequenced_focus("before", 2, 5, "A"),
            sequenced_focus("after", 1, 10, "A"),
            sequenced_focus("after", 2, 15, "A"),
        ] {
            store.append_event(event).unwrap();
        }
        let day = sequenced_focus("s", 1, 0, "A")
            .ts
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        assert_eq!(
            store
                .activity_day_stats(&day, GroupBy::App)
                .unwrap()
                .total_active_ms,
            10_000
        );
        let mut switched = sequenced_focus("after", 3, 20, "A");
        switched.payload["window_id"] = json!(2);
        store.append_event(switched).unwrap();
        let mut heartbeat = sequenced_focus("after", 4, 25, "A");
        heartbeat.payload["window_id"] = json!(2);
        store.append_event(heartbeat).unwrap();
        assert_eq!(
            store
                .list_activity_segments(&day)
                .unwrap()
                .iter()
                .filter(|s| s.source != "gap")
                .count(),
            3
        );
    }

    #[test]
    fn manual_overlay_day_week_and_undo_share_one_accounting_result() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let first = sequenced_focus("s", 1, 0, "A");
        let start = first.ts;
        store.append_event(first).unwrap();
        store
            .append_event(sequenced_focus("s", 2, 20, "A"))
            .unwrap();
        let id = store
            .add_manual_segment(
                start + chrono::Duration::seconds(5),
                start + chrono::Duration::seconds(15),
                "Meeting",
                None,
                None,
                None,
            )
            .unwrap();
        assert!(store
            .add_manual_segment(
                start + chrono::Duration::seconds(10),
                start + chrono::Duration::seconds(18),
                "Conflict",
                None,
                None,
                None
            )
            .is_err());
        let day = start
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        let stats = store.activity_day_stats(&day, GroupBy::App).unwrap();
        let week = store
            .activity_range_stats(&day, &day, GroupBy::App)
            .unwrap();
        assert_eq!(stats.total_active_ms, 20_000);
        assert_eq!(week.total_active_ms, stats.total_active_ms);
        assert_eq!(week.days[0].pulse_score, stats.pulse_score);
        assert_eq!(stats.by_hour.iter().sum::<i64>(), 20_000);
        store.delete_manual_segment(&id).unwrap();
        let rows = store.list_activity_segments(&day).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].duration_ms, 20_000);
    }

    #[test]
    fn cross_midnight_manual_time_is_clipped_and_reversible() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let (_, midnight) = crate::time_accounting::day_bounds("2026-09-10").unwrap();
        let id = store
            .add_manual_segment(
                midnight - chrono::Duration::minutes(10),
                midnight + chrono::Duration::minutes(20),
                "Meeting",
                None,
                None,
                None,
            )
            .unwrap();
        let a = store
            .activity_day_stats("2026-09-10", GroupBy::App)
            .unwrap();
        let b = store
            .activity_day_stats("2026-09-11", GroupBy::App)
            .unwrap();
        assert_eq!(a.total_active_ms, 600_000);
        assert_eq!(b.total_active_ms, 1_200_000);
        assert_eq!(
            store
                .activity_range_stats("2026-09-10", "2026-09-11", GroupBy::App)
                .unwrap()
                .total_active_ms,
            1_800_000
        );
        assert!(store
            .add_manual_segment(midnight, midnight, "Empty", None, None, None)
            .is_err());
        store.delete_manual_segment(&id).unwrap();
        assert_eq!(
            store
                .activity_range_stats("2026-09-10", "2026-09-11", GroupBy::App)
                .unwrap()
                .total_active_ms,
            0
        );
    }

    #[test]
    fn rule_reapply_preserves_source_and_manual_category_and_uses_url() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let mut first = sequenced_focus("s", 1, 0, "Browser");
        first.payload["url"] = json!("https://example.test/project");
        let mut second = sequenced_focus("s", 2, 10, "Browser");
        second.payload["url"] = first.payload["url"].clone();
        store.append_event(first.clone()).unwrap();
        store.append_event(second).unwrap();
        let manual = store
            .add_manual_segment(
                first.ts + chrono::Duration::seconds(20),
                first.ts + chrono::Duration::seconds(30),
                "Browser",
                None,
                Some("Pinned"),
                Some("neutral"),
            )
            .unwrap();
        store
            .save_category_rules_and_reapply(vec![CategoryRule {
                field: crate::MatchField::Url,
                value: "example.test/project".into(),
                category: "Project work".into(),
                level: Some(ProductivityLevel::Productive),
            }])
            .unwrap();
        let day = first
            .ts
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        let rows = store.list_activity_segments(&day).unwrap();
        assert_eq!(
            rows.iter()
                .find(|r| r.source == "auto")
                .unwrap()
                .category
                .as_deref(),
            Some("Project work")
        );
        assert_eq!(
            rows.iter()
                .find(|r| r.seg_id == manual)
                .unwrap()
                .category
                .as_deref(),
            Some("Pinned")
        );
        let conn = store.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM activity_samples", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            kv_get(&conn, "activity.category_rules_revision")
                .unwrap()
                .as_deref(),
            Some("1")
        );
    }

    #[test]
    fn schema_11_upgrade_preserves_legacy_time_and_wipe_removes_replay_facts() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        store.append_event(sequenced_focus("s", 1, 0, "A")).unwrap();
        store
            .append_event(sequenced_focus("s", 2, 20, "A"))
            .unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch("DROP TABLE activity_samples; DROP TABLE activity_sample_identities; DROP INDEX idx_activity_segments_stream; ALTER TABLE activity_segments DROP COLUMN source_instance_id; ALTER TABLE activity_segments DROP COLUMN last_source_seq; ALTER TABLE activity_segments DROP COLUMN window_identity; UPDATE schema_meta SET value='11' WHERE key='version';").unwrap();
        }
        drop(store);
        let store = SqliteStore::open(dir.path()).unwrap();
        let day = sequenced_focus("s", 1, 0, "A")
            .ts
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        assert_eq!(
            store
                .activity_day_stats(&day, GroupBy::App)
                .unwrap()
                .total_active_ms,
            20_000
        );
        store
            .append_event(sequenced_focus("new", 1, 30, "A"))
            .unwrap();
        store.wipe_sync().unwrap();
        let conn = store.conn.lock().unwrap();
        for table in [
            "activity_samples",
            "activity_sample_identities",
            "activity_segments",
        ] {
            assert_eq!(
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn activity_projection_merges_heartbeats_and_splits_on_change() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let base = chrono::DateTime::parse_from_rfc3339("2026-08-07T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mk = |ts_offset: i64, app: &str, is_idle: bool| {
            let mut e = SourceEvent::new(
                SourceKind::Activity,
                event_kind::ACTIVITY_FOCUS_V1,
                json!({
                    "app_name": app,
                    "bundle_id": format!("com.{app}"),
                    "window_title": "doc",
                    "is_idle": is_idle,
                    "is_locked": false,
                    "idle_seconds": if is_idle { 200.0 } else { 1.0 },
                }),
            );
            e.ts = base + chrono::Duration::seconds(ts_offset);
            e.id = Uuid::new_v4();
            e
        };

        // Three heartbeats for Safari (0s, 5s, 10s) — same identity → one segment.
        store.append_event(mk(0, "Safari", false)).unwrap();
        store.append_event(mk(5, "Safari", false)).unwrap();
        store.append_event(mk(10, "Safari", false)).unwrap();
        // Switch to Mail — new segment; Safari must be closed through t=12
        // (time from last Safari heartbeat at 10s → switch is not dropped).
        store.append_event(mk(12, "Mail", false)).unwrap();
        // Idle boundary on Safari — new segment (is_idle=true differs).
        store.append_event(mk(200, "Safari", true)).unwrap();

        let conn = store.conn.lock().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(1) FROM activity_segments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 3,
            "three distinct segments: safari, mail, safari-idle"
        );

        // Safari active segment: closed on switch at t=12 → 12000ms.
        let safari_ms: i64 = conn
            .query_row(
                "SELECT duration_ms FROM activity_segments WHERE app_name = 'Safari' AND is_idle = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            safari_ms, 12_000,
            "previous segment closed on identity change (not stuck at last heartbeat)"
        );

        // Mail only got one sample at t=12; next event is at t=200 (>30s merge
        // window) so we correctly do NOT invent 188s of unobserved Mail time.
        let mail_ms: i64 = conn
            .query_row(
                "SELECT duration_ms FROM activity_segments WHERE app_name = 'Mail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            mail_ms, 0,
            "no close across gaps larger than the merge window"
        );

        drop(conn);
    }

    #[test]
    fn heartbeat_focus_extends_segment_without_event_row() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let base = chrono::DateTime::parse_from_rfc3339("2026-08-15T04:20:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mk = |offset: i64, heartbeat: bool| {
            let mut e = SourceEvent::new(
                SourceKind::Activity,
                event_kind::ACTIVITY_FOCUS_V1,
                json!({
                    "app_name": "Safari",
                    "bundle_id": "com.apple.Safari",
                    "window_title": "Inbox",
                    "is_idle": false,
                    "is_locked": false,
                    "heartbeat": heartbeat,
                }),
            );
            e.ts = base + chrono::Duration::seconds(offset);
            e.id = Uuid::new_v4();
            e
        };
        store.append_event(mk(0, false)).unwrap();
        store.append_event(mk(5, true)).unwrap();
        store.append_event(mk(10, true)).unwrap();
        let conn = store.conn.lock().unwrap();
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM events WHERE kind = 'activity.focus.v1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 1);
        let ms: i64 = conn
            .query_row(
                "SELECT duration_ms FROM activity_segments WHERE app_name = 'Safari'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ms, 10_000);
        drop(conn);
    }

    #[test]
    fn activity_projection_closes_on_title_change() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let base = chrono::DateTime::parse_from_rfc3339("2026-08-07T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mk = |off: i64, title: &str| {
            let mut e = SourceEvent::new(
                SourceKind::Activity,
                event_kind::ACTIVITY_FOCUS_V1,
                json!({
                    "app_name": "Comet",
                    "bundle_id": "ai.perplexity.comet",
                    "window_title": title,
                    "is_idle": false,
                    "is_locked": false,
                }),
            );
            e.ts = base + chrono::Duration::seconds(off);
            e.id = Uuid::new_v4();
            e
        };

        store.append_event(mk(0, "Tab A")).unwrap();
        store.append_event(mk(5, "Tab B")).unwrap(); // title change

        let conn = store.conn.lock().unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(1) FROM activity_segments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
        let a_ms: i64 = conn
            .query_row(
                "SELECT duration_ms FROM activity_segments WHERE window_title = 'Tab A'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(a_ms, 5_000, "title change must close previous tab interval");
        drop(conn);
    }

    #[test]
    fn activity_projection_carries_forward_null_bundle() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let base = chrono::DateTime::parse_from_rfc3339("2026-08-07T11:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mk = |off: i64, bid: Option<&str>| {
            let mut e = SourceEvent::new(
                SourceKind::Activity,
                event_kind::ACTIVITY_FOCUS_V1,
                json!({
                    "app_name": "Comet",
                    "bundle_id": bid,
                    "window_title": "Home",
                    "is_idle": false,
                    "is_locked": false,
                }),
            );
            e.ts = base + chrono::Duration::seconds(off);
            e.id = Uuid::new_v4();
            e
        };

        store
            .append_event(mk(0, Some("ai.perplexity.comet")))
            .unwrap();
        // Probe flake: same app, missing bundle for one poll.
        store.append_event(mk(5, None)).unwrap();
        store
            .append_event(mk(10, Some("ai.perplexity.comet")))
            .unwrap();

        let conn = store.conn.lock().unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(1) FROM activity_segments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "null-bundle poll must not create a second identity");
        let (bid, ms): (Option<String>, i64) = conn
            .query_row(
                "SELECT bundle_id, duration_ms FROM activity_segments",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(bid.as_deref(), Some("ai.perplexity.comet"));
        assert_eq!(ms, 10_000);
        drop(conn);
    }

    /// Navigating from github.com to gmail.com within one Safari window must
    /// open two separate activity segments, each accruing its own duration —
    /// this is what enables per-website time tracking ("github.com: 45m")
    /// from the existing `url` column + `MatchField::Domain` rules. The url is
    /// part of the segment identity, so a tab change is a segment change.
    #[test]
    fn activity_projection_splits_on_url_change() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let base = chrono::DateTime::parse_from_rfc3339("2026-08-09T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mk = |off: i64, url: Option<&str>| {
            let mut e = SourceEvent::new(
                SourceKind::Activity,
                event_kind::ACTIVITY_FOCUS_V1,
                json!({
                    "app_name": "Safari",
                    "bundle_id": "com.apple.Safari",
                    "window_title": "tab",
                    "url": url,
                    "is_idle": false,
                    "is_locked": false,
                }),
            );
            e.ts = base + chrono::Duration::seconds(off);
            e.id = Uuid::new_v4();
            e
        };

        // 10s on github, then 10s on gmail within the same window.
        store
            .append_event(mk(0, Some("https://github.com/foo/bar")))
            .unwrap();
        store
            .append_event(mk(10, Some("https://github.com/foo/bar")))
            .unwrap();
        store
            .append_event(mk(20, Some("https://mail.google.com/inbox")))
            .unwrap();
        store
            .append_event(mk(30, Some("https://mail.google.com/inbox")))
            .unwrap();

        let conn = store.conn.lock().unwrap();
        let rows: Vec<(Option<String>, i64)> = conn
            .prepare("SELECT url, duration_ms FROM activity_segments ORDER BY started_at")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        drop(conn);

        assert_eq!(
            rows.len(),
            2,
            "two distinct URLs must produce two segments, got {rows:?}"
        );
        // github started at t=0 and closed at t=20 (when gmail began), so 20s;
        // gmail ran t=20 → t=30, so 10s. Total time is preserved across the split.
        assert_eq!(rows[0].0.as_deref(), Some("https://github.com/foo/bar"));
        assert_eq!(rows[0].1, 20_000, "github segment should cover 0→20s");
        assert_eq!(rows[1].0.as_deref(), Some("https://mail.google.com/inbox"));
        assert_eq!(rows[1].1, 10_000, "gmail segment should cover 20→30s");
    }

    /// A single-sample app that never gets a follow-up event stays at 0ms.
    /// `activity_day_stats` must not list it in top_apps — the 0ms row is real
    /// data but not a meaningful ranking entry, and the timeline already hides
    /// 0ms segments elsewhere.
    #[test]
    fn activity_day_stats_hides_zero_duration_apps() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let base = chrono::DateTime::parse_from_rfc3339("2026-08-07T11:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mk = |off: i64, app: &str, bid: &str| {
            let mut e = SourceEvent::new(
                SourceKind::Activity,
                event_kind::ACTIVITY_FOCUS_V1,
                json!({
                    "app_name": app,
                    "bundle_id": bid,
                    "window_title": "win",
                    "is_idle": false,
                    "is_locked": false,
                }),
            );
            e.ts = base + chrono::Duration::seconds(off);
            e.id = Uuid::new_v4();
            e
        };

        // Safari gets two samples 10s apart -> 10000ms (closed on switch).
        store
            .append_event(mk(0, "Safari", "com.apple.Safari"))
            .unwrap();
        store
            .append_event(mk(10, "Safari", "com.apple.Safari"))
            .unwrap();
        // Comet gets exactly one sample, then focus leaves to Activity Monitor.
        // The switch closes Comet at 30s; only the final Activity Monitor
        // sample has no observed trailing interval.
        store
            .append_event(mk(20, "Comet", "ai.perplexity.comet"))
            .unwrap();
        store
            .append_event(mk(30, "Activity Monitor", "com.apple.ActivityMonitor"))
            .unwrap();

        // The day is bucketed in local time from ts; derive it the same way.
        let day = base
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        let stats = store.activity_day_stats(&day, GroupBy::App).unwrap();

        let names: Vec<&str> = stats.top_apps.iter().map(|a| a.app_name.as_str()).collect();
        assert!(
            names.contains(&"Comet"),
            "Comet must receive the observed 20s to 30s interval, got: {:?}",
            names
        );
        assert!(
            !names.contains(&"Activity Monitor"),
            "0ms Activity Monitor must not appear in top_apps, got: {:?}",
            names
        );
        assert!(
            names.contains(&"Safari"),
            "Safari (>0ms) must appear in top_apps, got: {:?}",
            names
        );
    }

    /// Out-of-order insertion (late-arriving event with an earlier ts) must not
    /// produce a spurious 0ms segment. Events arrive [t0, t10, t5] but should
    /// be projected as if inserted [t0, t5, t10].
    #[test]
    fn activity_projection_tolerates_out_of_order_insertion() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let base = chrono::DateTime::parse_from_rfc3339("2026-08-07T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mk = |off: i64| {
            let mut e = SourceEvent::new(
                SourceKind::Activity,
                event_kind::ACTIVITY_FOCUS_V1,
                json!({
                    "app_name": "Ghostty",
                    "bundle_id": "com.mitchellh.ghostty",
                    "window_title": "shell",
                    "is_idle": false,
                    "is_locked": false,
                }),
            );
            e.ts = base + chrono::Duration::seconds(off);
            e.id = Uuid::new_v4();
            e
        };

        // Batch-insert in non-monotonic order via the bulk append path so the
        // sort-by-ts inside append_idempotent_with_artifacts_up_to is exercised.
        let records = vec![
            EventWithArtifacts {
                event: mk(0),
                artifacts: vec![],
            },
            EventWithArtifacts {
                event: mk(10),
                artifacts: vec![],
            },
            EventWithArtifacts {
                event: mk(5),
                artifacts: vec![],
            },
        ];
        let outcome = store
            .append_idempotent_with_artifacts_up_to(records, u64::MAX)
            .unwrap();
        match outcome {
            BlobLimitedAppendOutcome::Appended(o) => {
                assert_eq!(o.accepted, 3, "all three events should be accepted");
            }
            other => panic!("expected Appended, got {:?}", other),
        }

        let conn = store.conn.lock().unwrap();
        let (n, total_ms): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(1), COALESCE(SUM(duration_ms), 0) FROM activity_segments",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        // One merged segment covering [0, 10s] = 10000ms. Without the sort, the
        // t5 event would land outside the merge window and create a 0ms row.
        assert_eq!(n, 1, "out-of-order events must merge into one segment");
        assert_eq!(
            total_ms, 10_000,
            "segment must cover the full 10s, got {}ms",
            total_ms
        );
        drop(conn);
    }

    #[test]
    fn activity_projection_classifies_known_apps() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();

        let mut e = SourceEvent::new(
            SourceKind::Activity,
            event_kind::ACTIVITY_FOCUS_V1,
            json!({
                "app_name": "Code",
                "bundle_id": "com.microsoft.VSCode",
                "window_title": "main.rs",
                "is_idle": false,
                "is_locked": false,
            }),
        );
        e.id = Uuid::new_v4();
        store.append_event(e).unwrap();

        let conn = store.conn.lock().unwrap();
        let (cat, level): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT category, productivity_level FROM activity_segments WHERE bundle_id = 'com.microsoft.VSCode'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        drop(conn);
        assert_eq!(cat.as_deref(), Some("Development"));
        assert_eq!(level.as_deref(), Some("productive"));
    }

    #[test]
    fn unknown_app_enqueued_and_resolved_from_brew_cache() {
        use crate::enrichment::BrewCaskRow;
        use lumen_types::{event_kind, SourceEvent, SourceKind};
        use serde_json::json;

        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();

        // Seed brew index as if ensure_brew_index had run.
        store
            .upsert_brew_row(&BrewCaskRow {
                bundle_id: "ai.perplexity.comet".into(),
                cask_token: "comet".into(),
                name: Some("Comet".into()),
                desc: Some("Web browser with integrated AI assistant".into()),
                homepage: Some("https://www.perplexity.ai/comet".into()),
                installs_30d: Some(307),
            })
            .unwrap();

        // But remove default-rule advantage: use a synthetic unknown bundle
        // that only brew index knows.
        store
            .upsert_brew_row(&BrewCaskRow {
                bundle_id: "com.example.rarebrowser".into(),
                cask_token: "rarebrowser".into(),
                name: Some("RareBrowser".into()),
                desc: Some("Web browser for research".into()),
                homepage: None,
                installs_30d: Some(10),
            })
            .unwrap();

        let mut e = SourceEvent::new(
            SourceKind::Activity,
            event_kind::ACTIVITY_FOCUS_V1,
            json!({
                "app_name": "RareBrowser",
                "bundle_id": "com.example.rarebrowser",
                "window_title": "home",
                "is_idle": false,
                "is_locked": false,
            }),
        );
        e.id = Uuid::new_v4();
        store.append_event(e).unwrap();

        // Initially uncategorized → pending cache.
        {
            let conn = store.conn.lock().unwrap();
            let cat: Option<String> = conn
                .query_row(
                    "SELECT category FROM activity_segments WHERE bundle_id = 'com.example.rarebrowser'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(cat.is_none());
            let src: String = conn
                .query_row(
                    "SELECT source FROM app_category_cache WHERE bundle_id = 'com.example.rarebrowser'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(src, "pending");
        }

        // Offline enrichment (local brew index only).
        let report = store.process_category_enrichment(10, false).unwrap();
        assert!(report.resolved >= 1);

        let conn = store.conn.lock().unwrap();
        let cat: Option<String> = conn
            .query_row(
                "SELECT category FROM activity_segments WHERE bundle_id = 'com.example.rarebrowser'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cat.as_deref(), Some("Browsing"));
    }

    #[test]
    fn busy_timeout_is_set_on_app_connection() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        assert_eq!(store.busy_timeout_ms().unwrap(), 5000);
    }

    #[test]
    fn recover_closes_open_sessions_at_last_event_not_now() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let started = DateTime::parse_from_rfc3339("2026-07-17T06:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let last = DateTime::parse_from_rfc3339("2026-07-17T06:10:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let sid = Uuid::new_v4();
        store
            .upsert_session(&ActivitySession {
                id: sid,
                started_at: started,
                ended_at: None,
                primary_app: Some("Safari".into()),
                primary_bundle: Some("com.apple.Safari".into()),
                trigger: "focus_change".into(),
                snapshot_count: 3,
                status: SessionStatus::Open,
            })
            .unwrap();
        let mut ev = SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({}))
            .with_session(sid);
        ev.ts = last;
        store.append_event(ev).unwrap();

        let empty_sid = Uuid::new_v4();
        store
            .upsert_session(&ActivitySession {
                id: empty_sid,
                started_at: started,
                ended_at: None,
                primary_app: Some("Ghostty".into()),
                primary_bundle: None,
                trigger: "interval".into(),
                snapshot_count: 0,
                status: SessionStatus::Open,
            })
            .unwrap();

        let report = store
            .recover_after_unclean_shutdown(&RecoveryPolicy::default())
            .unwrap();
        assert_eq!(report.sessions_closed, 2);
        let closed = store.get_session(sid).unwrap().unwrap();
        assert_eq!(closed.status, SessionStatus::Closed);
        assert_eq!(closed.ended_at, Some(last));
        let empty = store.get_session(empty_sid).unwrap().unwrap();
        assert_eq!(empty.ended_at, Some(started));

        let again = store
            .recover_after_unclean_shutdown(&RecoveryPolicy::default())
            .unwrap();
        assert_eq!(again.sessions_closed, 0);
    }

    #[test]
    fn apply_activity_transition_is_atomic() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let sid = Uuid::new_v4();
        let started = Utc::now();
        let session = ActivitySession {
            id: sid,
            started_at: started,
            ended_at: Some(started),
            primary_app: Some("Safari".into()),
            primary_bundle: Some("com.apple.Safari".into()),
            trigger: "focus_change".into(),
            snapshot_count: 1,
            status: SessionStatus::Closed,
        };
        let ev = SourceEvent::new(
            SourceKind::Activity,
            event_kind::SESSION_ENDED_V1,
            json!({"application_session_id": sid}),
        )
        .with_session(sid);
        store
            .apply_activity_transition(std::slice::from_ref(&session), std::slice::from_ref(&ev))
            .unwrap();
        let row = store.get_session(sid).unwrap().unwrap();
        assert_eq!(row.status, SessionStatus::Closed);
    }

    #[test]
    fn recover_is_atomic_on_injected_failure() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let sid = Uuid::new_v4();
        store
            .upsert_session(&ActivitySession {
                id: sid,
                started_at: Utc::now(),
                ended_at: None,
                primary_app: Some("Safari".into()),
                primary_bundle: None,
                trigger: "focus_change".into(),
                snapshot_count: 1,
                status: SessionStatus::Open,
            })
            .unwrap();
        let err = store
            .recover_after_unclean_shutdown_failing_after_sessions(&RecoveryPolicy::default())
            .unwrap_err();
        assert!(err.to_string().contains("injected"));
        let still = store.get_session(sid).unwrap().unwrap();
        assert_eq!(still.status, SessionStatus::Open);
        assert!(still.ended_at.is_none());
    }

    #[test]
    fn recover_skips_disabled_and_reclaims_stale_running() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let ev = SourceEvent::new(SourceKind::Audio, event_kind::AUDIO_CHUNK_V1, json!({}));
        let eid = ev.id;
        store.append_event(ev).unwrap();
        let transcribe = store.enqueue_job(eid, "transcribe_audio").unwrap().unwrap();
        let ocr_event = SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({}));
        let oid = ocr_event.id;
        store.append_event(ocr_event).unwrap();
        let ocr = store.enqueue_job(oid, "ocr_screen").unwrap().unwrap();
        store
            .test_set_job_row(
                ocr.id,
                "running",
                Utc::now() - chrono::Duration::minutes(20),
            )
            .unwrap();

        let policy = RecoveryPolicy {
            now: Utc::now(),
            reclaim_kinds: vec![ReclaimKind {
                kind: "ocr_screen".into(),
                stale_running: chrono::Duration::minutes(5),
            }],
            skip_kinds: vec![("transcribe_audio".into(), "asr_disabled_on_boot".into())],
        };
        let report = store.recover_after_unclean_shutdown(&policy).unwrap();
        assert_eq!(report.jobs_skipped, 1);
        assert_eq!(report.jobs_reclaimed, 1);
        let again = store.recover_after_unclean_shutdown(&policy).unwrap();
        assert_eq!(again.jobs_skipped, 0);
        assert_eq!(again.jobs_reclaimed, 0);

        let jobs = store.list_jobs(10).unwrap();
        let t = jobs.iter().find(|j| j.id == transcribe.id).unwrap();
        assert_eq!(t.status, JobStatus::Skipped);
        assert_eq!(t.last_error.as_deref(), Some("asr_disabled_on_boot"));
        let o = jobs.iter().find(|j| j.id == ocr.id).unwrap();
        assert_eq!(o.status, JobStatus::Pending);
    }

    #[test]
    fn recover_uses_per_kind_stale_thresholds() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let ev = SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({}));
        let eid = ev.id;
        store.append_event(ev).unwrap();
        let ocr = store.enqueue_job(eid, "ocr_screen").unwrap().unwrap();
        let ax = store.enqueue_job(eid, "ax_screen").unwrap().unwrap();
        let now = DateTime::parse_from_rfc3339("2026-08-15T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        store
            .test_set_job_row(ocr.id, "running", now - chrono::Duration::minutes(10))
            .unwrap();
        store
            .test_set_job_row(ax.id, "running", now - chrono::Duration::minutes(10))
            .unwrap();
        let report = store
            .recover_after_unclean_shutdown(&RecoveryPolicy {
                now,
                reclaim_kinds: vec![
                    ReclaimKind {
                        kind: "ocr_screen".into(),
                        stale_running: chrono::Duration::minutes(5),
                    },
                    ReclaimKind {
                        kind: "ax_screen".into(),
                        stale_running: chrono::Duration::minutes(30),
                    },
                ],
                skip_kinds: vec![],
            })
            .unwrap();
        assert_eq!(report.jobs_reclaimed, 1);
        let jobs = store.list_jobs(10).unwrap();
        assert_eq!(
            jobs.iter().find(|j| j.id == ocr.id).unwrap().status,
            JobStatus::Pending
        );
        assert_eq!(
            jobs.iter().find(|j| j.id == ax.id).unwrap().status,
            JobStatus::Running
        );
    }

    #[test]
    fn busy_timeout_waits_out_cross_connection_lock() {
        let dir = tempdir().unwrap();
        let store = std::sync::Arc::new(SqliteStore::open(dir.path()).unwrap());
        let db_path = dir.path().join("meta/navi.db");
        let blocker = Connection::open(&db_path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        let writer = std::sync::Arc::clone(&store);
        let handle = std::thread::spawn(move || {
            writer.append_event(SourceEvent::new(
                SourceKind::Other("test".into()),
                "daemon.boot.v1",
                json!({}),
            ))
        });
        std::thread::sleep(std::time::Duration::from_millis(80));
        blocker.execute_batch("COMMIT;").unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn roast_summary_attributes_user_activity_over_dwell() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let day = "2026-08-16";

        {
            let conn = store.conn.lock().unwrap();
            // Two foreground episodes of the same long title: 10:00-10:10
            // (user clicks once at 10:00:30, then walks away) and a second
            // episode 11:00-11:02 that starts exactly on a user submit.
            let segs = [
                (
                    "s1",
                    "2026-08-16T10:00:00+00:00",
                    "2026-08-16T10:10:00+00:00",
                    600_000,
                    "Installer",
                    "claude session jsonl",
                ),
                (
                    "s2",
                    "2026-08-16T11:00:00+00:00",
                    "2026-08-16T11:02:00+00:00",
                    120_000,
                    "Ghostty",
                    "herdr",
                ),
            ];
            for (id, st, en, ms, app, title) in segs {
                conn.execute(
                    "INSERT INTO activity_segments
                       (seg_id, day, app_name, window_title, started_at, ended_at,
                        duration_ms, is_idle, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?5)",
                    params![id, day, app, title, st, en, ms],
                )
                .unwrap();
            }
            // Interaction events: a click during episode 1, a submit exactly at
            // the start of episode 2. Payloads carry app/title context.
            for (kind, ts, app, title, extra) in [
                (
                    "mouse.click.v1",
                    "2026-08-16T10:00:30+00:00",
                    "Installer",
                    "claude session jsonl",
                    "{}",
                ),
                (
                    "keyboard.submit.v1",
                    "2026-08-16T11:00:00.500+00:00",
                    "Ghostty",
                    "herdr",
                    "{}",
                ),
            ] {
                conn.execute(
                    "INSERT INTO events (id, source, kind, ts, payload, created_at)
                     VALUES (?1, 'screen', ?2, ?3, ?4, ?3)",
                    params![
                        Uuid::new_v4().to_string(),
                        kind,
                        ts,
                        serde_json::json!({"app_name": app, "window_title": title, "extra": extra})
                            .to_string()
                    ],
                )
                .unwrap();
            }
        }

        let s = store.day_roast_summary(day).unwrap();

        // Precise signal wins over the coarse counter.
        assert_eq!(s.attribution.as_deref(), Some("interactions"));

        // Title dwell is the full 10 min, but user activity only the 45s tail
        // after the click — the "sat foreground while user was away" case.
        let t = s
            .notable_titles
            .iter()
            .find(|t| t.title.contains("claude session"))
            .unwrap();
        assert_eq!(t.dwell_ms, 600_000);
        assert_eq!(t.user_active_ms, 45_000);
        assert_eq!(t.clicks, 1);
        assert_eq!(t.submits, 0);

        // Episode 1 started before any interaction → passive; episode 2 began
        // within 1.5s of a submit → user-driven.
        assert_eq!(s.switches_user, Some(1));
        assert_eq!(s.switches_passive, Some(1));
        assert_eq!(s.context_switches, 2);
    }

    #[test]
    fn roast_summary_falls_back_to_input_stats_and_none() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let day = "2026-08-16";

        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO activity_segments
                   (seg_id, day, app_name, window_title, started_at, ended_at,
                    duration_ms, is_idle, updated_at)
                 VALUES ('s1', ?1, 'App', 'some long title', '2026-08-16T10:00:00+00:00',
                         '2026-08-16T10:05:00+00:00', 300_000, 0, '2026-08-16T10:00:00+00:00')",
                params![day],
            )
            .unwrap();
            // Day A: one non-zero input.stats.v1 counter flush whose interval
            // ends right at the segment start → the switch is user-driven.
            conn.execute(
                "INSERT INTO events (id, source, kind, ts, payload, created_at)
                 VALUES (?1, 'screen', 'input.stats.v1', '2026-08-16T10:00:00+00:00', ?2,
                         '2026-08-16T10:00:00+00:00')",
                params![
                    Uuid::new_v4().to_string(),
                    serde_json::json!({"mouse_left": 4}).to_string()
                ],
            )
            .unwrap();
        }
        let a = store.day_roast_summary(day).unwrap();
        assert_eq!(a.attribution.as_deref(), Some("input.stats"));
        assert!(a.user_active_ms.unwrap_or(0) > 0);
        assert_eq!(a.switches_user, Some(1)); // switch falls inside the coarse window

        // Day B: no behavioral signal at all — attribution must be absent.
        let b = store.day_roast_summary("2026-08-17").unwrap();
        assert_eq!(b.attribution, None);
        assert_eq!(b.user_active_ms, None);
        assert_eq!(b.switches_user, None);
    }

    #[test]
    fn ai_threads_and_roast_archive_roundtrip() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();

        // Chat: create → append exchange → list/messages/title backfill.
        let t = store.ai_create_thread("").unwrap();
        store
            .ai_append_exchange(&t.id, "帮我总结今天", "好的，这是总结", Some("先想想"))
            .unwrap();
        store
            .ai_append_exchange(&t.id, "再详细一点", "补充如下", None)
            .unwrap();

        let threads = store.ai_list_threads(10).unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].id, t.id);
        assert_eq!(threads[0].title, "帮我总结今天");
        assert_eq!(threads[0].message_count, 4);

        let msgs = store.ai_list_messages(&t.id).unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].content, "帮我总结今天");
        assert_eq!(msgs[1].role, "assistant");
        assert_eq!(msgs[1].reasoning.as_deref(), Some("先想想"));
        // User message must sort before its reply.
        assert!(msgs[0].created_at <= msgs[1].created_at);

        // Append into a deleted thread recreates it instead of FK-failing.
        store.ai_delete_thread(&t.id).unwrap();
        assert!(store.ai_list_threads(10).unwrap().is_empty());
        store
            .ai_append_exchange(&t.id, "继续", "继续了", None)
            .unwrap();
        assert_eq!(store.ai_list_messages(&t.id).unwrap().len(), 2);

        // Roast archive: save → per-day list (newest first) → index.
        let r1 = store
            .roast_save("2026-08-14", "glm-4.7", "第一条", None)
            .unwrap();
        let r2 = store
            .roast_save("2026-08-14", "glm-4.7", "第二条", Some("想过了"))
            .unwrap();
        store
            .roast_save("2026-08-13", "glm-4.7", "昨天", None)
            .unwrap();

        let day_list = store.roast_list_for_day("2026-08-14").unwrap();
        assert_eq!(day_list.len(), 2);
        assert_eq!(day_list[0].id, r2.id);
        assert_eq!(day_list[1].id, r1.id);

        let index = store.roast_index().unwrap();
        assert_eq!(index.len(), 2);
        let aug14 = index.iter().find(|e| e.day == "2026-08-14").unwrap();
        assert_eq!(aug14.count, 2);
    }

    #[test]
    fn storage_pruning_and_maintenance_lifecycle() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();

        // 1. Enqueue and finish jobs
        let ev = SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({}));
        let eid = ev.id;
        store.append_event(ev).unwrap();
        let job = store.enqueue_job(eid, "ocr_screen").unwrap().unwrap();
        store.complete_job(job.id, JobStatus::Done, None).unwrap();

        // Older cutoff deletes the completed job
        let future_cutoff = Utc::now() + chrono::Duration::hours(1);
        let pruned = store.prune_completed_jobs(future_cutoff).unwrap();
        assert_eq!(pruned, 1);

        // 2. Append screenshot event with artifact
        let ev2 = SourceEvent::new(
            SourceKind::Screen,
            event_kind::SCREENSHOT_V1,
            json!({"test": 1}),
        );
        let ev2_id = ev2.id;
        let record = EventWithArtifacts {
            event: ev2,
            artifacts: vec![ArtifactInput {
                media_type: "image/jpeg".into(),
                bytes: b"fake-screenshot-data".to_vec(),
            }],
        };
        store
            .append_idempotent_with_artifacts_up_to(vec![record], u64::MAX)
            .unwrap();

        assert_eq!(store.blobs.total_bytes().unwrap(), 20);

        // Pruning with future cutoff removes the screenshot artifact and blob file
        let report = store
            .prune_screenshot_artifacts_before(future_cutoff)
            .unwrap();
        assert_eq!(report.artifacts_pruned, 1);
        assert_eq!(report.blobs_deleted, 1);
        assert_eq!(report.bytes_reclaimed, 20);
        assert_eq!(store.blobs.total_bytes().unwrap(), 0);

        // Event payload itself remains intact in events table (zero text/metadata loss!)
        let payload = store.get_event_payload(ev2_id).unwrap();
        assert!(payload.is_some());

        // 3. Maintenance report
        let maint = store
            .maintenance_with_retention(&lumen_config::RetentionConfig::default())
            .unwrap();
        assert!(maint.fts_optimized);
        assert!(maint.total_quota_met);

        // 4. PRAGMA journal_size_limit keeps the WAL file bounded after
        //    checkpoints (64 MiB).
        let jsl: i64 = {
            let conn = store.conn.lock().unwrap();
            conn.query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(jsl, 64 * 1024 * 1024);
    }

    /// Seed one event with one artifact body, return its blob relative path.
    fn seed_with_blob(
        store: &SqliteStore,
        kind: &str,
        media: &str,
        body: &[u8],
        ts: DateTime<Utc>,
    ) -> String {
        let mut event = SourceEvent::new(SourceKind::Screen, kind, json!({"seeded": true}));
        event.ts = ts;
        let record = EventWithArtifacts {
            event,
            artifacts: vec![ArtifactInput {
                media_type: media.into(),
                bytes: body.to_vec(),
            }],
        };
        store
            .append_idempotent_with_artifacts(vec![record])
            .unwrap();
        let conn = store.conn.lock().unwrap();
        conn.query_row(
            "SELECT a.path FROM artifacts a JOIN events e ON a.event_id = e.id
             WHERE e.ts = ?1",
            params![ts.to_rfc3339()],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn event_count(store: &SqliteStore) -> i64 {
        let conn = store.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(1) FROM events", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn total_quota_trims_media_oldest_first_across_kinds() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let now = Utc::now();

        let old_shot = seed_with_blob(
            &store,
            event_kind::SCREENSHOT_V1,
            "image/jpeg",
            &[7u8; 100],
            now - chrono::Duration::days(10),
        );
        let old_audio = seed_with_blob(
            &store,
            event_kind::AUDIO_CHUNK_V1,
            "audio/wav",
            &[9u8; 100],
            now - chrono::Duration::days(9),
        );
        let fresh_shot = seed_with_blob(
            &store,
            event_kind::SCREENSHOT_V1,
            "image/jpeg",
            &[11u8; 100],
            now,
        );

        // The trim target is 90% of the cap. Pick the cap so that target sits
        // between the 2nd-oldest and 3rd-oldest blob: both old blobs must go,
        // the newest survives.
        let before = store.data_dir_usage().unwrap();
        let cap = (before - 150) * 10 / 9;
        let report = store.enforce_total_retention_quota(cap, 0).unwrap();

        assert_eq!(report.artifacts_pruned, 2);
        assert_eq!(report.blobs_deleted, 2);
        assert_eq!(report.media_bytes_reclaimed, 200);
        assert_eq!(event_count(&store), 3, "media trim must keep event rows");
        assert!(store.blobs().read_relative(&old_shot).is_err());
        assert!(store.blobs().read_relative(&old_audio).is_err());
        assert!(store.blobs().read_relative(&fresh_shot).is_ok());
    }

    #[test]
    fn total_quota_deep_prunes_old_metadata_and_keeps_recent_searchable() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let now = Utc::now();

        // Old event: media + a large derived OCR body (also lands in ocr_docs + FTS).
        let old_blob = seed_with_blob(
            &store,
            event_kind::SCREENSHOT_V1,
            "image/jpeg",
            &[3u8; 64],
            now - chrono::Duration::days(10),
        );
        let old_event_id: Uuid = {
            let conn = store.conn.lock().unwrap();
            conn.query_row(
                "SELECT id FROM events WHERE ts < ?1",
                params![(now - chrono::Duration::days(9)).to_rfc3339()],
                |r| r.get(0),
            )
            .map(|s: String| Uuid::parse_str(&s).unwrap())
            .unwrap()
        };
        let big_body = json!({ "text": "x".repeat(1_000_000) }).to_string();
        store
            .insert_derived(old_event_id, "ocr.v1", big_body)
            .unwrap();

        // Recent metadata-only event: must survive the freshness floor
        // (metadata_min_age_days = 1).
        let fresh_event = SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({}));
        store.append_event(fresh_event).unwrap();

        let before = store.data_dir_usage().unwrap();
        // Media alone (64B) cannot free the required 50KB → tier 2 must fire,
        // and the tail VACUUM must hand the freed pages back to the OS.
        let report = store
            .enforce_total_retention_quota(before - 50_000, 1)
            .unwrap();

        assert!(report.quota_met, "final usage {} vs cap {}", report.final_usage_bytes, before - 50_000);
        assert_eq!(event_count(&store), 1, "only the recent event survives");
        assert!(store.blobs().read_relative(&old_blob).is_err());

        let (derived_left, ocr_left) = {
            let conn = store.conn.lock().unwrap();
            let d: i64 = conn
                .query_row("SELECT COUNT(1) FROM derived", [], |r| r.get(0))
                .unwrap();
            let o: i64 = conn
                .query_row("SELECT COUNT(1) FROM ocr_docs", [], |r| r.get(0))
                .unwrap();
            (d, o)
        };
        assert_eq!((derived_left, ocr_left), (0, 0));

        // Re-ingesting the same event id is still replay-safe after deep prune.
        assert!(store.get_event_payload(old_event_id).unwrap().is_none());
    }

    #[test]
    fn orphan_sweep_removes_unreferenced_blobs_and_stale_tmp() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();

        let referenced = seed_with_blob(
            &store,
            event_kind::SCREENSHOT_V1,
            "image/jpeg",
            b"referenced-body",
            Utc::now(),
        );
        let orphan = store.blobs().put_bytes("image/jpeg", b"orphan-body").unwrap();
        let stale_tmp = dir.path().join("tmp").join("stale.part");
        std::fs::write(&stale_tmp, b"partial").unwrap();

        let report = store
            .sweep_orphan_blobs_with_max_age(std::time::Duration::ZERO)
            .unwrap();

        assert_eq!(report.files_deleted, 2);
        assert!(store.blobs().read_relative(&referenced).is_ok());
        assert!(store.blobs().read_relative(&orphan.path).is_err());
        assert!(!stale_tmp.exists());
    }

    #[test]
    fn intake_scoped_to_data_dir_budgets_whole_directory() {
        let dir = tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let mk_record = || {
            let event = SourceEvent::new(SourceKind::Screen, event_kind::SCREENSHOT_V1, json!({}));
            EventWithArtifacts {
                event,
                artifacts: vec![ArtifactInput {
                    media_type: "image/jpeg".into(),
                    bytes: vec![1u8; 1024],
                }],
            }
        };

        let usage = store.data_dir_usage().unwrap();
        // 1KB of new media pushes total usage past a budget pinned just above
        // current usage → whole-directory scope must reject…
        let outcome = store
            .append_idempotent_with_artifacts_up_to_scoped(
                vec![mk_record()],
                usage + 100,
                UsageScope::DataDir,
            )
            .unwrap();
        assert!(matches!(outcome, BlobLimitedAppendOutcome::LimitExceeded));

        // …and admit once the budget leaves room.
        let outcome = store
            .append_idempotent_with_artifacts_up_to_scoped(
                vec![mk_record()],
                usage + 10_000,
                UsageScope::DataDir,
            )
            .unwrap();
        assert!(matches!(
            outcome,
            BlobLimitedAppendOutcome::Appended(_)
        ));
    }
}
