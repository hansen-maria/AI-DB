//! ============================================================================
//! Application State
//! ============================================================================

use parking_lot::RwLock;
use rusqlite::{Connection, OpenFlags};
use std::{
    collections::HashMap,
    env,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use crate::models::{JobResponse, JobStatus};
use crate::services::bakta_runner::Forwarding;
use crate::storage;

/// Default path for jobs database
const DEFAULT_JOBS_DB: &str = "/data/jobs.db";

/// Default path for the KPI database (separate, persistent volume –
/// distinct from jobs.db, which is only retained for 30 days)
const DEFAULT_KPI_DB: &str = "/kpi-db/kpi.db";

/// Default path for the BakRep DB (read-only)
const DEFAULT_BAKREP_DB: &str = "/bakrep-db/bakrep.db";

/// Default for `AI_DB_MAX_ACTIVE_JOBS`: jobs per owner that may be pending or
/// processing at the same time.
const DEFAULT_MAX_ACTIVE_JOBS: usize = 10;

/// Reads the per-owner job limit: unset → default, `0`/`off`/`none` → no
/// limit, invalid → default (with a warning).
fn parse_job_limit(raw: Option<&str>) -> Option<usize> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(DEFAULT_MAX_ACTIVE_JOBS);
    };
    if matches!(raw.to_ascii_lowercase().as_str(), "0" | "off" | "none") {
        return None;
    }
    match raw.parse::<usize>() {
        Ok(n) => Some(n),
        Err(_) => {
            tracing::warn!(
                "Invalid AI_DB_MAX_ACTIVE_JOBS '{raw}', using {DEFAULT_MAX_ACTIVE_JOBS}"
            );
            Some(DEFAULT_MAX_ACTIVE_JOBS)
        }
    }
}

/// Number of jobs of `owner_id` that are pending or processing.
fn count_active_jobs(jobs: &HashMap<String, JobResponse>, owner_id: &str) -> usize {
    jobs.values()
        .filter(|job| job.owner_id.as_deref() == Some(owner_id))
        .filter(|job| matches!(job.status, JobStatus::Pending | JobStatus::Processing))
        .count()
}

/// Application state shared across all handlers
#[derive(Clone)]
pub struct AppState {
    /// In-memory job cache
    jobs: Arc<RwLock<HashMap<String, JobResponse>>>,
    /// Path to Bakta SQLite database (read-only)
    bakta_db_path: Option<PathBuf>,
    /// Path to jobs database (open connections on-demand).
    /// Jobs (and their Bakta/Psos state) are purged after 30 days – this DB
    /// is intentionally NOT treated as long-term storage.
    jobs_db_path: PathBuf,
    /// Path to the KPI database (open connections on-demand). Deliberately a
    /// SEPARATE file/volume from jobs.db: KPI counters are permanent and must
    /// survive independently of the 30-day job retention policy and of
    /// whatever happens to the jobs volume.
    kpi_db_path: PathBuf,
    /// Path to AI-DB annotations DB (read-write, same schema as Bakta DB)
    custom_annotations_db_path: PathBuf,
    /// Path to the BakRep DB (read-only, same schema as the AI-DB annotations DB).
    /// `None` when not configured / not present – lookups then skip it.
    bakrep_db_path: Option<PathBuf>,
    /// Set once the provenance/status schema was ensured on the annotations DB
    custom_schema_ready: Arc<AtomicBool>,
    /// Jobs per owner that may be pending or processing at the same time
    /// (`AI_DB_MAX_ACTIVE_JOBS`); `None` = no limit.
    max_active_jobs: Option<usize>,
    /// Server-side Bakta runs (configuration, queue, running jobs)
    forwarding: Arc<Forwarding>,
}

impl AppState {
    pub fn new() -> Self {
        // Get Bakta database path from environment variable
        let bakta_db_path = env::var("BAKTA_DB")
            .ok()
            .map(|p| PathBuf::from(p).join("bakta.db"))
            .or_else(|| {
                // Fallback paths
                let fallback_paths = [
                    PathBuf::from("/bakta-db/bakta.db"),
                    PathBuf::from("/opt/bakta-db/bakta.db"),
                    PathBuf::from("/mnt/bakta-db/db/bakta.db"),
                ];
                fallback_paths.into_iter().find(|p| p.exists())
            });

        if let Some(ref path) = bakta_db_path {
            if path.exists() {
                tracing::info!("Bakta database found at: {:?}", path);
            } else {
                tracing::warn!(
                    "Bakta database path configured but file not found: {:?}",
                    path
                );
            }
        } else {
            tracing::warn!("No Bakta database configured. Set BAKTA_DB environment variable.");
            tracing::warn!("Hash lookups will return no matches.");
        }

        // Initialize jobs database path
        let jobs_db_path = env::var("AI_DB_JOBS_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(DEFAULT_JOBS_DB));

        // Initialize KPI database path – SEPARATE from jobs_db_path on purpose.
        // Points at its own persistent volume, independent of the 30-day
        // job-retention policy and of jobs.db's lifecycle.
        let kpi_db_path = env::var("AI_DB_KPI_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(DEFAULT_KPI_DB));

        // Initialize AI-DB annotations DB path
        // Defaults to same directory as jobs DB so it ends up in the same volume
        let custom_annotations_db_path = env::var("AI_DB_CUSTOM_ANNOTATIONS_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                jobs_db_path
                    .parent()
                    .unwrap_or(std::path::Path::new("/data"))
                    .join("custom_annotations.db")
            });

        // BakRep DB (optional, read-only). Missing file = feature off, no error.
        let bakrep_db_path = {
            let path = env::var("AI_DB_BAKREP_DB")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(DEFAULT_BAKREP_DB));
            if path.exists() {
                tracing::info!("BakRep DB found at {:?}", path);
                Some(path)
            } else {
                tracing::info!("No BakRep DB at {:?} – BakRep lookups disabled", path);
                None
            }
        };

        // Ensure parent directories exist
        if let Some(parent) = jobs_db_path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent).ok();
            }
        }
        if let Some(parent) = kpi_db_path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent).ok();
            }
        }

        // Initialize the database schema
        let jobs_db =
            storage::init_database(&jobs_db_path).expect("Failed to initialize jobs database");

        // Replace raw owner secrets (cookie values / API tokens) by digests
        if let Err(e) = storage::migrate_owner_ids_to_digest(&jobs_db) {
            tracing::error!("Failed to migrate job owner ids to digests: {}", e);
        }

        // Initialize psos_results table
        if let Err(e) = storage::init_psos_table(&jobs_db) {
            tracing::warn!("Failed to initialize psos_results table: {}", e);
        }

        // Initialize bakta_jobs table
        if let Err(e) = storage::init_bakta_table(&jobs_db) {
            tracing::warn!("Failed to initialize bakta_jobs table: {}", e);
        }

        // Initialize KPI tables in their OWN database file (not jobs_db!) so
        // they're unaffected by job cleanup and live on their own volume.
        match Connection::open(&kpi_db_path) {
            Ok(kpi_conn) => {
                if let Err(e) = storage::init_kpi_tables(&kpi_conn) {
                    tracing::warn!("Failed to initialize KPI tables: {}", e);
                } else {
                    tracing::info!("KPI database ready at {:?}", kpi_db_path);
                    if let Err(e) = storage::migrate_kpi_owner_ids_to_digest(&kpi_conn) {
                        tracing::error!("Failed to migrate KPI owner ids to digests: {}", e);
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to open KPI database at {:?}: {}. \
                     KPI recording will be skipped until this is fixed. \
                     Run ./setup-kpi-volume.sh on the server to provision this volume.",
                    kpi_db_path,
                    e
                );
            }
        }

        // AI-DB annotations DB is created by setup-custom-annotations-db.sh on the host.
        // We only check existence here – the Rust code never creates or migrates it.
        if custom_annotations_db_path.exists() {
            tracing::info!(
                "AI-DB annotations DB found at {:?}",
                custom_annotations_db_path
            );
        } else {
            tracing::warn!(
                "AI-DB annotations DB not found at {:?}. \
                 Hash lookups will use the Bakta DB only. \
                 Run ./setup-custom-annotations-db.sh on the server to enable ingestion.",
                custom_annotations_db_path
            );
        }

        // Cleanup old jobs on startup
        if let Err(e) = storage::cleanup_old_jobs(&jobs_db) {
            tracing::warn!("Failed to cleanup old jobs: {}", e);
        }

        // Cleanup orphaned psos results
        if let Err(e) = storage::cleanup_orphaned_psos_results(&jobs_db) {
            tracing::warn!("Failed to cleanup orphaned psos results: {}", e);
        }

        // Cleanup orphaned bakta job states
        if let Err(e) = storage::cleanup_orphaned_bakta_jobs(&jobs_db) {
            tracing::warn!("Failed to cleanup orphaned bakta job states: {}", e);
        }

        // Load existing jobs into memory
        let jobs_map = Self::load_jobs_from_db(&jobs_db);
        let job_count = jobs_map.len();

        // Drop the connection - we'll open new ones as needed
        drop(jobs_db);

        tracing::info!("Loaded {} existing jobs from database", job_count);

        let max_active_jobs = parse_job_limit(env::var("AI_DB_MAX_ACTIVE_JOBS").ok().as_deref());
        match max_active_jobs {
            Some(limit) => tracing::info!("At most {limit} active jobs per owner"),
            None => tracing::info!("No limit for active jobs per owner"),
        }

        let state = Self {
            jobs: Arc::new(RwLock::new(jobs_map)),
            bakta_db_path,
            jobs_db_path,
            kpi_db_path,
            custom_annotations_db_path,
            bakrep_db_path,
            custom_schema_ready: Arc::new(AtomicBool::new(false)),
            max_active_jobs,
            forwarding: Arc::new(Forwarding::from_env()),
        };

        // Additive migration of the annotations DB (status / provenance), if it exists
        let _ = state.open_custom_annotations_db();

        state
    }

    /// Load all jobs from database
    fn load_jobs_from_db(conn: &Connection) -> HashMap<String, JobResponse> {
        use crate::models::SequenceInfo;
        use chrono::Utc;

        let mut jobs_map = HashMap::new();

        let mut stmt = match conn.prepare(
            "SELECT job_id, owner_id, status, created_at, updated_at, filename,
                    sequence_count, processed_count, hash_matches, alignment_matches,
                    error_message, sequences FROM jobs",
        ) {
            Ok(stmt) => stmt,
            Err(e) => {
                tracing::error!("Failed to prepare statement: {}", e);
                return jobs_map;
            }
        };

        let job_iter = match stmt.query_map([], |row| {
            let status_str: String = row.get(2)?;
            let status = match status_str.as_str() {
                "pending" => JobStatus::Pending,
                "processing" => JobStatus::Processing,
                "completed" => JobStatus::Completed,
                _ => JobStatus::Failed,
            };

            let created_at_str: String = row.get(3)?;
            let updated_at_str: String = row.get(4)?;

            let sequences_json: Option<String> = row.get(11)?;
            let sequences: Option<Vec<SequenceInfo>> =
                sequences_json.and_then(|json| serde_json::from_str(&json).ok());

            Ok(JobResponse {
                job_id: row.get(0)?,
                owner_id: row.get(1)?,
                status,
                created_at: chrono::DateTime::parse_from_rfc3339(&created_at_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
                updated_at: chrono::DateTime::parse_from_rfc3339(&updated_at_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
                filename: row.get(5)?,
                sequence_count: row.get::<_, i64>(6)? as usize,
                processed_count: row.get::<_, i64>(7)? as usize,
                hash_matches: row.get::<_, i64>(8)? as usize,
                alignment_matches: row.get::<_, i64>(9)? as usize,
                error_message: row.get(10)?,
                sequences,
            })
        }) {
            Ok(iter) => iter,
            Err(e) => {
                tracing::error!("Failed to query jobs: {}", e);
                return jobs_map;
            }
        };

        for job in job_iter.flatten() {
            jobs_map.insert(job.job_id.clone(), job);
        }

        jobs_map
    }

    /// Opens a new connection to the jobs database
    pub fn open_jobs_db(&self) -> Option<Connection> {
        Connection::open(&self.jobs_db_path)
            .map_err(|e| {
                tracing::error!("Failed to open jobs database: {}", e);
                e
            })
            .ok()
    }

    /// Opens a new connection to the KPI database. This is a SEPARATE file
    /// from jobs.db, living on its own persistent volume – KPI data must
    /// survive independently of job cleanup and of the jobs volume's lifecycle.
    pub fn open_kpi_db(&self) -> Option<Connection> {
        Connection::open(&self.kpi_db_path)
            .map_err(|e| {
                tracing::error!("Failed to open KPI database: {}", e);
                e
            })
            .ok()
    }

    /// Opens a read-only connection to the Bakta database
    pub fn open_db_connection(&self) -> Option<Connection> {
        self.bakta_db_path.as_ref().and_then(|path| {
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| {
                    tracing::error!("Failed to open Bakta database: {}", e);
                    e
                })
                .ok()
        })
    }

    /// Opens a read-only connection to the BakRep DB, if one is installed.
    pub fn open_bakrep_db(&self) -> Option<Connection> {
        self.bakrep_db_path.as_ref().and_then(|path| {
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| {
                    tracing::error!("Failed to open BakRep DB: {}", e);
                    e
                })
                .ok()
        })
    }

    /// Returns the BakRep DB path if installed
    pub fn bakrep_db_path(&self) -> Option<&PathBuf> {
        self.bakrep_db_path.as_ref()
    }

    /// Opens a read-write connection to the AI-DB annotations DB.
    /// Returns None if the DB file does not exist (setup script not yet run)
    /// or if the connection cannot be established.
    pub fn open_custom_annotations_db(&self) -> Option<Connection> {
        if !self.custom_annotations_db_path.exists() {
            // Logged at startup already; no need to repeat on every call
            return None;
        }
        let conn = Connection::open(&self.custom_annotations_db_path)
            .map_err(|e| {
                tracing::error!("Failed to open AI-DB annotations DB: {}", e);
                e
            })
            .ok()?;

        // One-time, idempotent, additive migration: `hash_sightings` counter.
        // Existing data is kept.
        if !self.custom_schema_ready.load(Ordering::Acquire) {
            match storage::ensure_annotations_schema(&conn) {
                Ok(()) => self.custom_schema_ready.store(true, Ordering::Release),
                Err(e) => {
                    tracing::error!("Failed to migrate AI-DB annotations DB schema: {}", e);
                    return None;
                }
            }
        }
        Some(conn)
    }

    /// Ingest verified annotation entries from job `job_id`. Never overwrites
    /// existing values, only fills empty fields; see `storage::ingest_custom_annotations`.
    pub fn ingest_custom_annotations(
        &self,
        entries: &[crate::models::CustomAnnotationEntry],
        job_id: &str,
    ) -> Result<storage::IngestStats, String> {
        let conn = self
            .open_custom_annotations_db()
            .ok_or_else(|| "Failed to open AI-DB annotations DB".to_string())?;
        storage::ingest_custom_annotations(&conn, entries, job_id)
            .map_err(|e| format!("Ingest failed: {e}"))
    }

    /// Returns the Bakta database path if configured
    pub fn bakta_db_path(&self) -> Option<&PathBuf> {
        self.bakta_db_path.as_ref()
    }

    /// Returns a read lock on the jobs cache
    pub fn jobs(&self) -> parking_lot::RwLockReadGuard<'_, HashMap<String, JobResponse>> {
        self.jobs.read()
    }

    /// Jobs per owner that may be pending or processing at the same time;
    /// `None` = no limit.
    pub fn max_active_jobs(&self) -> Option<usize> {
        self.max_active_jobs
    }

    /// Server-side Bakta runs
    pub fn forwarding(&self) -> Arc<Forwarding> {
        Arc::clone(&self.forwarding)
    }

    /// Number of jobs of `owner_id` that are pending or processing.
    pub fn active_job_count(&self, owner_id: &str) -> usize {
        count_active_jobs(&self.jobs.read(), owner_id)
    }

    /// Returns a write lock on the jobs cache
    pub fn jobs_mut(&self) -> parking_lot::RwLockWriteGuard<'_, HashMap<String, JobResponse>> {
        self.jobs.write()
    }

    /// Saves a job to both memory and database
    pub fn save_job(&self, job: &JobResponse) {
        // Save to database
        if let Some(conn) = self.open_jobs_db() {
            if let Err(e) = storage::save_job(&conn, job) {
                tracing::error!("Failed to persist job {}: {}", job.job_id, e);
            }
        }

        // Update memory cache
        self.jobs.write().insert(job.job_id.clone(), job.clone());
    }

    /// Deletes a job from both memory and database
    pub fn delete_job(&self, job_id: &str) -> bool {
        // Delete psos results first
        if let Some(conn) = self.open_jobs_db() {
            if let Err(e) = storage::delete_psos_results(&conn, job_id) {
                tracing::warn!("Failed to delete psos results for job {}: {}", job_id, e);
            }
        }

        // Delete bakta state
        if let Some(conn) = self.open_jobs_db() {
            if let Err(e) = storage::delete_bakta_job(&conn, job_id) {
                tracing::warn!("Failed to delete bakta state for job {}: {}", job_id, e);
            }
        }

        // Delete from database
        let db_deleted = if let Some(conn) = self.open_jobs_db() {
            storage::delete_job(&conn, job_id).unwrap_or(false)
        } else {
            false
        };

        // Remove from memory
        let mem_deleted = self.jobs.write().remove(job_id).is_some();

        db_deleted || mem_deleted
    }

    // ========================================================================
    // Psos Results Methods
    // ========================================================================

    /// Save Psos results to database
    pub fn save_psos_results(
        &self,
        job_id: &str,
        results: &[crate::models::PsosResult],
    ) -> Result<usize, String> {
        let conn = self
            .open_jobs_db()
            .ok_or_else(|| "Failed to open database".to_string())?;

        storage::save_psos_results(&conn, job_id, results)
            .map_err(|e| format!("Failed to save psos results: {}", e))?;

        let count = storage::count_psos_results(&conn, job_id)
            .map_err(|e| format!("Failed to count psos results: {}", e))?;

        Ok(count)
    }

    /// Load Psos results from database
    pub fn load_psos_results(
        &self,
        job_id: &str,
    ) -> Result<Vec<crate::models::PsosResult>, String> {
        let conn = self
            .open_jobs_db()
            .ok_or_else(|| "Failed to open database".to_string())?;

        storage::load_psos_results(&conn, job_id)
            .map_err(|e| format!("Failed to load psos results: {}", e))
    }

    /// Count Psos results for a job
    pub fn count_psos_results(&self, job_id: &str) -> usize {
        self.open_jobs_db()
            .and_then(|conn| storage::count_psos_results(&conn, job_id).ok())
            .unwrap_or(0)
    }

    // ========================================================================
    // Bakta Job State Methods
    // ========================================================================

    /// Upsert Bakta job state (called on every progress step).
    pub fn upsert_bakta_job(
        &self,
        job_id: &str,
        req: &crate::models::SaveBaktaJobRequest,
    ) -> Result<(), String> {
        let conn = self
            .open_jobs_db()
            .ok_or_else(|| "Failed to open database".to_string())?;

        storage::upsert_bakta_job(&conn, job_id, req)
            .map_err(|e| format!("Failed to upsert bakta job state: {e}"))
    }

    /// Load persisted Bakta state for an AI-DB job.
    pub fn load_bakta_job(
        &self,
        job_id: &str,
    ) -> Result<Option<crate::models::StoredBaktaJob>, String> {
        let conn = self
            .open_jobs_db()
            .ok_or_else(|| "Failed to open database".to_string())?;

        storage::load_bakta_job(&conn, job_id)
            .map_err(|e| format!("Failed to load bakta job state: {e}"))
    }

    /// Save the complete state of a server-side Bakta run.
    pub fn save_bakta_run(&self, run: &crate::models::StoredBaktaJob) -> Result<(), String> {
        let conn = self
            .open_jobs_db()
            .ok_or_else(|| "Failed to open database".to_string())?;
        storage::save_bakta_run(&conn, run).map_err(|e| format!("Failed to save bakta run: {e}"))
    }

    /// Server-side Bakta runs that have not finished yet.
    pub fn active_server_bakta_runs(&self) -> Result<Vec<crate::models::StoredBaktaJob>, String> {
        let conn = self
            .open_jobs_db()
            .ok_or_else(|| "Failed to open database".to_string())?;
        storage::load_active_server_runs(&conn)
            .map_err(|e| format!("Failed to load active bakta runs: {e}"))
    }

    /// Delete persisted Bakta state for an AI-DB job. Idempotent.
    pub fn delete_bakta_job(&self, job_id: &str) -> Result<(), String> {
        let conn = self
            .open_jobs_db()
            .ok_or_else(|| "Failed to open database".to_string())?;

        storage::delete_bakta_job(&conn, job_id)
            .map(|_| ())
            .map_err(|e| format!("Failed to delete bakta job state: {e}"))
    }

    // ========================================================================
    // KPI / Analytics Methods
    //
    // All of these use open_kpi_db() (a separate DB file/volume from
    // open_jobs_db()) so KPI data is fully decoupled from the 30-day job
    // retention policy and from jobs.db's lifecycle.
    // ========================================================================

    /// Records a finalized job (Completed or Failed) for monthly KPI tracking.
    /// Call exactly once per job, when it reaches its final state.
    pub fn record_job_kpi(&self, job: &crate::models::JobResponse, matches: storage::MatchCounts) {
        let Some(conn) = self.open_kpi_db() else {
            tracing::warn!("Failed to open KPI database for recording");
            return;
        };
        if let Err(e) = storage::record_job_completion(&conn, job, matches) {
            tracing::warn!("Failed to record job KPI for {}: {}", job.job_id, e);
        }
    }

    /// Records a job *retry* completion. Doesn't double-count jobs_created/jobs_failed.
    pub fn record_job_retry_kpi(
        &self,
        job: &crate::models::JobResponse,
        matches: storage::MatchCounts,
    ) {
        let Some(conn) = self.open_kpi_db() else {
            tracing::warn!("Failed to open KPI database for recording");
            return;
        };
        if let Err(e) = storage::record_job_retry_completion(&conn, job, matches) {
            tracing::warn!("Failed to record job retry KPI for {}: {}", job.job_id, e);
        }
    }

    /// Records that a new Bakta job was started (first save only, not every progress tick).
    pub fn record_bakta_job_started_kpi(&self) {
        let Some(conn) = self.open_kpi_db() else {
            tracing::warn!("Failed to open KPI database for recording");
            return;
        };
        if let Err(e) = storage::record_bakta_job_started(&conn) {
            tracing::warn!("Failed to record bakta_jobs_started KPI: {}", e);
        }
    }

    /// Records `count` Psos-analyzed sequences for monthly KPI tracking.
    pub fn record_psos_analyses_kpi(&self, count: usize) {
        let Some(conn) = self.open_kpi_db() else {
            tracing::warn!("Failed to open KPI database for recording");
            return;
        };
        if let Err(e) = storage::record_psos_analyses(&conn, count) {
            tracing::warn!("Failed to record psos_analyses KPI: {}", e);
        }
    }

    /// Loads the monthly KPI overview from the KPI database (jobs, matches,
    /// Bakta/Psos counts, active owners). Combine with
    /// `get_aidb_growth_by_month()` at the call site for the full picture,
    /// since that data lives in yet another separate database.
    pub fn get_kpi_overview(&self) -> Result<Vec<crate::storage::KpiMonthRow>, String> {
        let conn = self
            .open_kpi_db()
            .ok_or_else(|| "Failed to open KPI database".to_string())?;
        storage::get_kpi_overview(&conn).map_err(|e| format!("KPI query failed: {e}"))
    }

    /// Loads AI-DB annotations DB growth by month as a lookup map (month -> new sequences).
    pub fn get_aidb_growth_by_month(&self) -> HashMap<String, i64> {
        self.open_custom_annotations_db()
            .and_then(|conn| storage::get_aidb_growth_by_month(&conn).ok())
            .map(|rows| rows.into_iter().collect())
            .unwrap_or_default()
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn job(id: &str, owner: Option<&str>, status: JobStatus) -> JobResponse {
        JobResponse {
            job_id: id.to_string(),
            status,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            filename: None,
            sequence_count: 0,
            processed_count: 0,
            hash_matches: 0,
            alignment_matches: 0,
            sequences: None,
            error_message: None,
            owner_id: owner.map(str::to_string),
        }
    }

    #[test]
    fn only_pending_and_processing_jobs_of_the_owner_count() {
        let jobs: HashMap<String, JobResponse> = [
            job("1", Some("a"), JobStatus::Pending),
            job("2", Some("a"), JobStatus::Processing),
            job("3", Some("a"), JobStatus::Completed),
            job("4", Some("a"), JobStatus::Failed),
            job("5", Some("b"), JobStatus::Processing),
            job("6", None, JobStatus::Pending),
        ]
        .into_iter()
        .map(|j| (j.job_id.clone(), j))
        .collect();
        assert_eq!(count_active_jobs(&jobs, "a"), 2);
        assert_eq!(count_active_jobs(&jobs, "b"), 1);
        assert_eq!(count_active_jobs(&jobs, "c"), 0);
    }

    #[test]
    fn job_limit_is_read_from_the_environment_value() {
        assert_eq!(parse_job_limit(None), Some(DEFAULT_MAX_ACTIVE_JOBS));
        assert_eq!(parse_job_limit(Some("")), Some(DEFAULT_MAX_ACTIVE_JOBS));
        assert_eq!(parse_job_limit(Some("12")), Some(12));
        assert_eq!(parse_job_limit(Some(" 3 ")), Some(3));
        for off in ["0", "off", "NONE"] {
            assert_eq!(parse_job_limit(Some(off)), None, "{off}");
        }
        assert_eq!(parse_job_limit(Some("many")), Some(DEFAULT_MAX_ACTIVE_JOBS));
    }
}
