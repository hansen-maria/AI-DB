//! ============================================================================
//! Server-side Bakta runs (`POST /api/job/{job_id}/bakta/run`)
//!
//! The server forwards the unmatched protein sequences of a job to the Bakta
//! Web API, polls until Bakta is done, keeps the result URLs and adds the
//! annotations to the AI-DB annotations DB through the same verification as
//! `POST /api/job/{job_id}/bakta/ingest`. Web interface and CLI use the same
//! runs; a run survives closed browser tabs, ended CLI processes and server
//! restarts (unfinished runs are resumed at startup).
//!
//! Configuration (environment):
//!   AI_DB_BAKTA_FORWARDING         on (default) | off
//!   AI_DB_BAKTA_API                Bakta API base URL (see `bakta_api`)
//!   AI_DB_BAKTA_MAX_PARALLEL       runs talking to Bakta at once (default 2)
//!   AI_DB_MAX_ACTIVE_BAKTA_RUNS    unfinished runs per owner (default 2)
//!   AI_DB_BAKTA_POLL_SECS          status poll interval (default 15)
//!   AI_DB_BAKTA_MAX_WAIT_MINUTES   give up after this long (default 120)
//!
//! Only plain Bakta (`bakta_proteins`) runs on the server for now: the Bakta
//! Web API has no Baktfold workflow for protein input yet
//! (`PROTEIN_BAKTFOLD_SUPPORTED`).
//! ============================================================================

use std::collections::HashSet;
use std::env;
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use tokio::sync::Semaphore;

use crate::models::{
    CustomAnnotationEntry, IngestCustomAnnotationsResponse, SequenceInfo, StoredBaktaJob,
    BAKTA_STATUS_ERROR, BAKTA_STATUS_RUNNING, BAKTA_STATUS_SUCCESSFUL, SOURCE_AIDB_DB,
};
use crate::services::bakta_api::{
    BaktaApi, BaktaHttpClient, JobRef, UPLOAD_PROTEIN_FASTA, WORKFLOW_BAKTA_PROTEINS,
};
use crate::services::bakta_results::{ingest_entries, summary_json, BaktaJson};
use crate::services::ingest::verify_and_ingest;
use crate::state::AppState;

/// The Bakta Web API offers Baktfold only for genome input (`baktfold run`
/// on a genome Bakta JSON), not `baktfold proteins`. Flip this once it does
/// and add the second stage to `drive`.
pub const PROTEIN_BAKTFOLD_SUPPORTED: bool = false;

/// Message for `workflow: "baktfold"` while it is not supported
pub const BAKTFOLD_UNSUPPORTED_MESSAGE: &str =
    "Bakta + Baktfold is not available for protein sequences yet: the Bakta Web API \
     does not support Baktfold for protein input. Use plain Bakta.";

/// `workflow_stage` while the job is being created on Bakta (init, upload,
/// start). A run found in this stage after a restart starts over.
const STAGE_SUBMITTING: &str = "submitting";

/// Consecutive failed status queries tolerated before a run is given up
const MAX_STATUS_FAILURES: u32 = 5;

/// Longest Bakta log excerpt kept in an error message
const MAX_LOG_CHARS: usize = 1500;

/// Retries of a start Bakta could not carry out yet (see `start_is_retryable`);
/// with doubling pauses ~30 s in total.
const START_RETRIES: u32 = 4;

/// Settings of the server-side runs, from the environment.
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub poll_interval: Duration,
    pub max_wait: Duration,
    /// Unfinished runs per owner
    pub max_runs_per_owner: usize,
    /// First pause before starting a Bakta job again that Bakta does not
    /// know yet ("Job not found"); doubles with each retry.
    pub start_retry_delay: Duration,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(15),
            max_wait: Duration::from_secs(120 * 60),
            max_runs_per_owner: 2,
            start_retry_delay: Duration::from_secs(2),
        }
    }
}

fn env_number(name: &str, default: u64) -> u64 {
    match env::var(name).ok().map(|v| v.trim().to_string()) {
        None => default,
        Some(v) if v.is_empty() => default,
        Some(v) => v.parse().unwrap_or_else(|_| {
            tracing::warn!("Invalid {name} '{v}', using {default}");
            default
        }),
    }
}

/// Shared state of the server-side runs (part of `AppState`).
pub struct Forwarding {
    /// `None` when forwarding is switched off or the HTTP client failed
    api: Option<BaktaHttpClient>,
    /// Runs talking to Bakta at the same time
    permits: Semaphore,
    /// Jobs with a run task in this process (guards against double starts)
    running: Mutex<HashSet<String>>,
    pub config: RunnerConfig,
}

impl Forwarding {
    pub fn from_env() -> Self {
        let enabled = !matches!(
            env::var("AI_DB_BAKTA_FORWARDING")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "off" | "0" | "false" | "no"
        );
        let api = if enabled {
            match BaktaHttpClient::from_env() {
                Ok(api) => Some(api),
                Err(e) => {
                    tracing::error!("Bakta forwarding disabled: {e}");
                    None
                }
            }
        } else {
            tracing::info!("Bakta forwarding disabled (AI_DB_BAKTA_FORWARDING)");
            None
        };
        let defaults = RunnerConfig::default();
        let config = RunnerConfig {
            poll_interval: Duration::from_secs(
                env_number("AI_DB_BAKTA_POLL_SECS", defaults.poll_interval.as_secs()).max(1),
            ),
            max_wait: Duration::from_secs(
                env_number(
                    "AI_DB_BAKTA_MAX_WAIT_MINUTES",
                    defaults.max_wait.as_secs() / 60,
                )
                .max(1)
                    * 60,
            ),
            max_runs_per_owner: env_number(
                "AI_DB_MAX_ACTIVE_BAKTA_RUNS",
                defaults.max_runs_per_owner as u64,
            )
            .max(1) as usize,
            start_retry_delay: defaults.start_retry_delay,
        };
        let parallel = env_number("AI_DB_BAKTA_MAX_PARALLEL", 2).max(1) as usize;
        Self {
            api,
            permits: Semaphore::new(parallel),
            running: Mutex::new(HashSet::new()),
            config,
        }
    }

    /// `true` if the server can run Bakta itself.
    pub fn enabled(&self) -> bool {
        self.api.is_some()
    }

    /// Marks `job_id` as running in this process. `false` if it already is.
    pub fn claim(&self, job_id: &str) -> bool {
        self.running.lock().insert(job_id.to_string())
    }

    /// Undoes `claim` (also when a start is refused after claiming).
    pub fn release(&self, job_id: &str) {
        self.running.lock().remove(job_id);
    }
}

// ── Choosing the sequences ───────────────────────────────────────────────────

/// Sequences to forward: the unmatched ones, with `recheck` also the matches
/// from the AI-DB annotations DB. Only sequences with stored text.
pub fn select_sequences(sequences: &[SequenceInfo], recheck: bool) -> Vec<(String, String)> {
    sequences
        .iter()
        .filter(|s| match s.annotation_source.as_deref() {
            None => true,
            Some(SOURCE_AIDB_DB) => recheck,
            Some(_) => false,
        })
        .filter_map(|s| {
            s.sequence
                .as_ref()
                .filter(|seq| !seq.is_empty())
                .map(|seq| (s.id.clone(), seq.clone()))
        })
        .collect()
}

/// Protein or nucleotide? Same rule as `detectSequenceType` in bakta.ts:
/// letters that only occur in proteins (E, F, I, L, P, Q) in the first 10
/// sequences (200 characters each).
pub fn looks_like_protein(sequences: &[(String, String)]) -> bool {
    sequences
        .iter()
        .take(10)
        .flat_map(|(_, seq)| seq.chars().take(200))
        .any(|c| matches!(c.to_ascii_uppercase(), 'E' | 'F' | 'I' | 'L' | 'P' | 'Q'))
}

fn fasta(sequences: &[(String, String)]) -> Vec<u8> {
    let mut out = String::new();
    for (id, seq) in sequences {
        out.push('>');
        out.push_str(id);
        out.push('\n');
        out.push_str(seq);
        out.push('\n');
    }
    out.into_bytes()
}

// ── Where a run keeps its state ──────────────────────────────────────────────

/// What a run needs from the server (implemented by `AppState`; a fake in
/// the tests).
pub trait RunStore: Send + Sync {
    fn save(&self, run: &StoredBaktaJob);
    fn job_exists(&self, job_id: &str) -> bool;
    /// `None` if the job no longer exists
    fn sequences(&self, job_id: &str, recheck: bool) -> Option<Vec<(String, String)>>;
    fn ingest(
        &self,
        job_id: &str,
        entries: &[CustomAnnotationEntry],
    ) -> Result<IngestCustomAnnotationsResponse, String>;
}

impl RunStore for AppState {
    fn save(&self, run: &StoredBaktaJob) {
        if let Err(e) = self.save_bakta_run(run) {
            tracing::warn!("Bakta run for job {}: {e}", run.job_id);
        }
    }

    fn job_exists(&self, job_id: &str) -> bool {
        self.jobs().contains_key(job_id)
    }

    fn sequences(&self, job_id: &str, recheck: bool) -> Option<Vec<(String, String)>> {
        let jobs = self.jobs();
        let job = jobs.get(job_id)?;
        Some(select_sequences(
            job.sequences.as_deref().unwrap_or_default(),
            recheck,
        ))
    }

    fn ingest(
        &self,
        job_id: &str,
        entries: &[CustomAnnotationEntry],
    ) -> Result<IngestCustomAnnotationsResponse, String> {
        verify_and_ingest(self, job_id, entries)
    }
}

// ── Starting and resuming ────────────────────────────────────────────────────

/// Runs `run` in the background. The caller has claimed the job
/// (`Forwarding::claim`) and saved the initial state.
pub fn spawn_claimed(state: AppState, run: StoredBaktaJob) {
    let forwarding = state.forwarding();
    let job_id = run.job_id.clone();
    tokio::spawn(async move {
        let Some(api) = forwarding.api.clone() else {
            forwarding.release(&job_id);
            return;
        };
        // Queue: only a few runs talk to Bakta at once
        let permit = forwarding.permits.acquire().await;
        let finished = drive(&api, &state, run, &forwarding.config).await;
        drop(permit);
        forwarding.release(&job_id);
        if let Some(run) = finished {
            tracing::info!(
                "Bakta run for job {job_id} finished: {}{}",
                run.status,
                run.error_message
                    .as_deref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            );
        }
    });
}

/// Resumes the unfinished server-side runs after a restart.
pub fn resume_unfinished(state: &AppState) {
    if !state.forwarding().enabled() {
        return;
    }
    let runs = match state.active_server_bakta_runs() {
        Ok(runs) => runs,
        Err(e) => {
            tracing::warn!("Cannot resume Bakta runs: {e}");
            return;
        }
    };
    for run in runs {
        if state.forwarding().claim(&run.job_id) {
            tracing::info!("Resuming Bakta run for job {}", run.job_id);
            spawn_claimed(state.clone(), run);
        }
    }
}

// ── Fresh result links ───────────────────────────────────────────────────────

/// Result links of Bakta are presigned and expire. Links older than this are
/// renewed when the state of a finished server run is read.
const RESULT_LINK_MAX_AGE_MINUTES: i64 = 10;

/// Renews the result file links of a finished server run (best effort: on
/// failure the stored links are kept).
pub async fn refresh_result_files(state: &AppState, run: &mut StoredBaktaJob) {
    if run.origin != crate::models::BAKTA_ORIGIN_SERVER
        || run.status != BAKTA_STATUS_SUCCESSFUL
        || run.bakta_job_id.is_empty()
        || run.bakta_secret.is_empty()
    {
        return;
    }
    let fresh_enough = DateTime::parse_from_rfc3339(&run.updated_at)
        .map(|t| Utc::now() - t.with_timezone(&Utc))
        .map(|age| age < chrono::Duration::minutes(RESULT_LINK_MAX_AGE_MINUTES))
        .unwrap_or(false);
    if fresh_enough {
        return;
    }
    let forwarding = state.forwarding();
    let Some(api) = forwarding.api.as_ref() else {
        return;
    };
    let job = JobRef {
        job_id: run.bakta_job_id.clone(),
        secret: run.bakta_secret.clone(),
    };
    match api.result_files(&job).await {
        Ok(files) => {
            run.result_files_json = serde_json::to_string(&files).ok();
            run.result_json = run
                .result_json
                .as_deref()
                .map(|summary| with_files(summary, &run.workflow_mode, &files));
            run.updated_at = Utc::now().to_rfc3339();
            RunStore::save(state, run);
        }
        Err(e) => tracing::warn!(
            "Cannot renew the Bakta result links of job {}: {e}",
            run.job_id
        ),
    }
}

/// `summary` (JSON) with its result file links replaced by `files`.
fn with_files(
    summary: &str,
    workflow_mode: &str,
    files: &std::collections::BTreeMap<String, String>,
) -> String {
    let key = if workflow_mode == crate::models::BAKTA_WORKFLOW_BAKTFOLD {
        "resultFilesBaktfold"
    } else {
        "resultFilesProtein"
    };
    match serde_json::from_str::<serde_json::Value>(summary) {
        Ok(mut value) if value.is_object() => {
            value[key] = serde_json::to_value(files).unwrap_or_default();
            value.to_string()
        }
        _ => summary.to_string(),
    }
}

// ── The run itself ───────────────────────────────────────────────────────────

/// Takes a run from its current state to SUCCESSFUL or ERROR and returns
/// the final state. `None` when the AI-DB job was deleted meanwhile (then
/// nothing is saved any more).
pub async fn drive<A: BaktaApi, S: RunStore>(
    api: &A,
    store: &S,
    mut run: StoredBaktaJob,
    config: &RunnerConfig,
) -> Option<StoredBaktaJob> {
    match drive_inner(api, store, &mut run, config).await {
        Ok(()) => Some(run),
        Err(Stop::JobDeleted) => None,
        Err(Stop::Failed(message)) => {
            run.status = BAKTA_STATUS_ERROR.to_string();
            run.progress_label = "Error".to_string();
            run.error_message = Some(message);
            run.workflow_stage = None;
            store.save(&run);
            Some(run)
        }
    }
}

enum Stop {
    JobDeleted,
    Failed(String),
}

impl From<String> for Stop {
    fn from(message: String) -> Self {
        Stop::Failed(message)
    }
}

fn update<S: RunStore>(
    store: &S,
    run: &mut StoredBaktaJob,
    label: &str,
    percent: i64,
) -> Result<(), Stop> {
    if !store.job_exists(&run.job_id) {
        return Err(Stop::JobDeleted);
    }
    run.progress_label = label.to_string();
    run.progress_percent = percent;
    store.save(run);
    Ok(())
}

async fn drive_inner<A: BaktaApi, S: RunStore>(
    api: &A,
    store: &S,
    run: &mut StoredBaktaJob,
    config: &RunnerConfig,
) -> Result<(), Stop> {
    let workflow_mode = run.workflow_mode.clone();

    // 1. Create the job on Bakta, upload, start (again, if a restart
    //    interrupted this step)
    if run.bakta_job_id.is_empty() || run.workflow_stage.as_deref() == Some(STAGE_SUBMITTING) {
        let sequences = store
            .sequences(&run.job_id, run.recheck.unwrap_or(false))
            .ok_or(Stop::JobDeleted)?;
        if sequences.is_empty() {
            return Err("No unmatched sequences to forward".to_string().into());
        }
        run.submitted_count = Some(sequences.len() as i64);
        run.workflow_stage = Some(STAGE_SUBMITTING.to_string());
        update(store, run, "Creating the Bakta job…", 5)?;

        let name = format!("aidb-{}", run.job_id.get(..8).unwrap_or(&run.job_id));
        let init = api.init_job(&name, WORKFLOW_BAKTA_PROTEINS).await?;
        run.bakta_job_id = init.job.job_id.clone();
        run.bakta_secret = init.job.secret.clone();
        let link = init
            .upload(UPLOAD_PROTEIN_FASTA)
            .ok_or_else(|| "Bakta returned no upload link for protein FASTA".to_string())?
            .clone();

        update(
            store,
            run,
            &format!("Uploading {} protein sequences…", sequences.len()),
            15,
        )?;
        api.upload(&link, fasta(&sequences)).await?;

        update(store, run, "Starting Bakta…", 25)?;
        start_with_retries(api, &init.job, &run.job_id, config).await?;
        run.status = BAKTA_STATUS_RUNNING.to_string();
        run.workflow_stage = None;
        update(store, run, "Bakta is annotating the proteins…", 25)?;
    }

    let job = JobRef {
        job_id: run.bakta_job_id.clone(),
        secret: run.bakta_secret.clone(),
    };

    // 2. Wait for Bakta (measured from the start of the run, so a restart
    //    does not extend the limit)
    let started = run_started(run);
    let mut failures = 0;
    loop {
        let elapsed = (Utc::now() - started).to_std().unwrap_or_default();
        if elapsed >= config.max_wait {
            return Err(format!(
                "Bakta did not finish within {} minutes",
                config.max_wait.as_secs() / 60
            )
            .into());
        }
        tokio::time::sleep(config.poll_interval).await;

        let status = match api.job_status(&job).await {
            Ok(status) => {
                failures = 0;
                status
            }
            Err(e) if failures < MAX_STATUS_FAILURES => {
                failures += 1;
                tracing::warn!("Bakta status for job {} failed: {e}", run.job_id);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        match status.as_deref() {
            Some("successful") => break,
            Some("error") => {
                let logs = api.logs(&job).await.unwrap_or_default();
                return Err(with_log_tail("Bakta reported an error", &logs).into());
            }
            other => {
                let elapsed = (Utc::now() - started).to_std().unwrap_or_default();
                let percent = 25
                    + (60.0 * elapsed.as_secs_f64() / config.max_wait.as_secs_f64().max(1.0))
                        .min(60.0) as i64;
                let label = format!(
                    "Bakta is annotating the proteins… ({})",
                    other.unwrap_or("queued")
                );
                update(store, run, &label, percent)?;
            }
        }
    }

    // 3. Results
    update(store, run, "Retrieving the results…", 88)?;
    let files = api.result_files(&job).await?;
    let json_url = files
        .get("json")
        .ok_or_else(|| "Bakta returned no JSON result".to_string())?;
    let json = BaktaJson::parse(&api.fetch(json_url).await?)?;
    run.result_files_json = serde_json::to_string(&files).ok();
    run.result_json =
        Some(summary_json(&run.bakta_job_id, &workflow_mode, &files, &json).to_string());

    // 4. Add the annotations to the AI-DB annotations DB (opt-out)
    let mut label = "Done".to_string();
    if run.contribute.unwrap_or(true) {
        update(
            store,
            run,
            "Adding the annotations to the AI-DB annotations DB…",
            95,
        )?;
        let entries = ingest_entries(&json, &workflow_mode);
        match store.ingest(&run.job_id, &entries) {
            Ok(result) => run.ingest = Some(result),
            Err(e) => {
                // The Bakta results are there; only the contribution failed
                tracing::warn!("Ingest of Bakta run for job {} failed: {e}", run.job_id);
                label = "Done (the annotations could not be added to the AI-DB annotations DB)"
                    .to_string();
            }
        }
    }

    run.status = BAKTA_STATUS_SUCCESSFUL.to_string();
    update(store, run, &label, 100)
}

/// `true` for start errors after which the job was not started, so starting
/// again is safe:
///
/// * "Job not found": right after init and upload, Bakta sometimes does not
///   know the job yet;
/// * 502/503/504: Bakta (or its workflow service behind it) is briefly
///   unavailable – Bakta passes this on inside a 400.
fn start_is_retryable(error: &str) -> bool {
    let error = error.to_lowercase();
    [
        "not found",
        "502 bad gateway",
        "503 service unavailable",
        "504 gateway timeout",
    ]
    .iter()
    .any(|pattern| error.contains(pattern))
}

/// Starts the Bakta job, retrying with growing pauses while Bakta cannot
/// carry out the start yet (`start_is_retryable`); every other error ends
/// the run.
async fn start_with_retries<A: BaktaApi>(
    api: &A,
    job: &JobRef,
    aidb_job_id: &str,
    config: &RunnerConfig,
) -> Result<(), String> {
    let mut delay = config.start_retry_delay;
    let mut attempt = 0;
    loop {
        match api.start_job(job, WORKFLOW_BAKTA_PROTEINS).await {
            Ok(()) => return Ok(()),
            Err(e) if attempt < START_RETRIES && start_is_retryable(&e) => {
                attempt += 1;
                tracing::warn!(
                    "Bakta job {} of AI-DB job {aidb_job_id} could not be started \
                     (attempt {attempt}): {e}; retrying in {} s",
                    job.job_id,
                    delay.as_secs_f32()
                );
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Start of the run (`created_at`), now if unreadable.
fn run_started(run: &StoredBaktaJob) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&run.created_at)
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

/// `message`, plus the end of the Bakta log if there is one.
fn with_log_tail(message: &str, logs: &str) -> String {
    let logs = logs.trim();
    if logs.is_empty() {
        return message.to_string();
    }
    let count = logs.chars().count();
    let tail: String = logs
        .chars()
        .skip(count.saturating_sub(MAX_LOG_CHARS))
        .collect();
    format!("{message}. Bakta log (end):\n{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{BAKTA_ORIGIN_SERVER, BAKTA_STATUS_INIT};
    use crate::services::bakta_api::{InitResponse, UploadLink};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const RESULT: &str = r#"{"stats":{"no_cdss":1},"features":[
        {"type":"cds","length":3,"aa_hexdigest":"0123456789abcdef0123456789abcdef",
         "product":"Protein X","psc":{"uniref90_id":"UniRef90_X"}}]}"#;

    /// Bakta that reports `running` `running_polls` times, then `final_status`.
    struct FakeBakta {
        running_polls: usize,
        final_status: &'static str,
        polls: AtomicUsize,
        uploaded: Mutex<Vec<u8>>,
        /// Starts answered with "Job not found" before one succeeds
        start_failures: AtomicUsize,
    }

    impl FakeBakta {
        fn new(running_polls: usize, final_status: &'static str) -> Self {
            Self {
                running_polls,
                final_status,
                polls: AtomicUsize::new(0),
                uploaded: Mutex::new(Vec::new()),
                start_failures: AtomicUsize::new(0),
            }
        }

        fn failing_starts(self, count: usize) -> Self {
            self.start_failures.store(count, Ordering::SeqCst);
            self
        }
    }

    impl BaktaApi for FakeBakta {
        async fn init_job(&self, _name: &str, _kind: &str) -> Result<InitResponse, String> {
            Ok(InitResponse {
                job: JobRef {
                    job_id: "bakta-1".to_string(),
                    secret: "secret-1".to_string(),
                },
                uploads: vec![UploadLink {
                    upload_kind: UPLOAD_PROTEIN_FASTA.to_string(),
                    url: "https://s3/upload".to_string(),
                    headers: HashMap::new(),
                }],
            })
        }

        async fn upload(&self, _link: &UploadLink, body: Vec<u8>) -> Result<(), String> {
            *self.uploaded.lock() = body;
            Ok(())
        }

        async fn start_job(&self, _job: &JobRef, _kind: &str) -> Result<(), String> {
            let left = self.start_failures.load(Ordering::SeqCst);
            if left > 0 {
                self.start_failures.store(left - 1, Ordering::SeqCst);
                return Err(r#"Bakta API start failed (400 Bad Request): "Job not found""#.into());
            }
            Ok(())
        }

        async fn job_status(&self, _job: &JobRef) -> Result<Option<String>, String> {
            let n = self.polls.fetch_add(1, Ordering::SeqCst);
            Ok(Some(if n < self.running_polls {
                "running".to_string()
            } else {
                self.final_status.to_string()
            }))
        }

        async fn result_files(&self, _job: &JobRef) -> Result<BTreeMap<String, String>, String> {
            Ok(BTreeMap::from([
                ("json".to_string(), "https://s3/r.json".to_string()),
                ("tsv".to_string(), "https://s3/r.tsv".to_string()),
            ]))
        }

        async fn fetch(&self, _url: &str) -> Result<Vec<u8>, String> {
            Ok(RESULT.as_bytes().to_vec())
        }

        async fn logs(&self, _job: &JobRef) -> Result<String, String> {
            Ok("stage failed: out of memory".to_string())
        }
    }

    #[derive(Default)]
    struct FakeStore {
        saved: Mutex<Vec<StoredBaktaJob>>,
        ingested: Mutex<usize>,
        deleted: bool,
    }

    impl RunStore for FakeStore {
        fn save(&self, run: &StoredBaktaJob) {
            self.saved.lock().push(run.clone());
        }
        fn job_exists(&self, _job_id: &str) -> bool {
            !self.deleted
        }
        fn sequences(&self, _job_id: &str, _recheck: bool) -> Option<Vec<(String, String)>> {
            (!self.deleted).then(|| vec![("p1".to_string(), "MKV".to_string())])
        }
        fn ingest(
            &self,
            _job_id: &str,
            entries: &[CustomAnnotationEntry],
        ) -> Result<IngestCustomAnnotationsResponse, String> {
            *self.ingested.lock() += entries.len();
            Ok(IngestCustomAnnotationsResponse {
                ingested: entries.len(),
                updated: 0,
                unchanged: 0,
                rejected: 0,
                total: entries.len(),
            })
        }
    }

    fn new_run(contribute: bool) -> StoredBaktaJob {
        StoredBaktaJob {
            job_id: "3f2b8c1e-5d4a-4e7b-9a6c-1d2e3f4a5b6c".to_string(),
            bakta_job_id: String::new(),
            bakta_secret: String::new(),
            sequence_type: "protein".to_string(),
            status: BAKTA_STATUS_INIT.to_string(),
            progress_label: "Queued".to_string(),
            progress_percent: 0,
            result_files_json: None,
            result_json: None,
            workflow_mode: "bakta".to_string(),
            workflow_stage: None,
            origin: BAKTA_ORIGIN_SERVER.to_string(),
            submitted_count: None,
            error_message: None,
            contribute: Some(contribute),
            recheck: Some(false),
            ingest: None,
            created_at: Utc::now().to_rfc3339(),
            updated_at: Utc::now().to_rfc3339(),
        }
    }

    fn fast() -> RunnerConfig {
        RunnerConfig {
            poll_interval: Duration::from_millis(1),
            max_wait: Duration::from_secs(60),
            max_runs_per_owner: 2,
            start_retry_delay: Duration::from_millis(1),
        }
    }

    #[tokio::test]
    async fn a_job_bakta_does_not_know_yet_is_started_again() {
        let api = FakeBakta::new(0, "successful").failing_starts(2);
        let store = FakeStore::default();
        let run = drive(&api, &store, new_run(false), &fast()).await.unwrap();
        assert_eq!(run.status, BAKTA_STATUS_SUCCESSFUL);
    }

    #[test]
    fn only_errors_without_a_start_are_retried() {
        assert!(start_is_retryable(
            r#"Bakta API start failed (400 Bad Request): "Job not found""#
        ));
        assert!(start_is_retryable(
            r#"Bakta API start failed (400 Bad Request): "HTTP status server error (503 Service Unavailable) for url (https://workflows.bakta.computational.bio/api/v1/workflows/bakta/submit)""#
        ));
        assert!(start_is_retryable(
            "Bakta API start failed (504 Gateway Timeout): "
        ));
        assert!(!start_is_retryable(
            "Bakta API start failed (400 Bad Request): invalid config"
        ));
        assert!(!start_is_retryable(
            "Bakta API start failed: error sending request"
        ));
    }

    #[tokio::test]
    async fn starting_gives_up_after_the_retries() {
        let api = FakeBakta::new(0, "successful").failing_starts(10);
        let store = FakeStore::default();
        let run = drive(&api, &store, new_run(false), &fast()).await.unwrap();
        assert_eq!(run.status, BAKTA_STATUS_ERROR);
        assert!(run.error_message.unwrap().contains("Job not found"));
    }

    #[tokio::test]
    async fn a_successful_run_keeps_results_and_contributes() {
        let api = FakeBakta::new(2, "successful");
        let store = FakeStore::default();
        let run = drive(&api, &store, new_run(true), &fast()).await.unwrap();

        assert_eq!(run.status, BAKTA_STATUS_SUCCESSFUL);
        assert_eq!(run.progress_percent, 100);
        assert_eq!(run.bakta_job_id, "bakta-1");
        assert_eq!(run.submitted_count, Some(1));
        assert_eq!(run.result_files()["tsv"], "https://s3/r.tsv");
        assert!(run
            .result_json
            .as_deref()
            .unwrap()
            .contains("resultFilesProtein"));
        assert_eq!(run.ingest.as_ref().map(|i| i.ingested), Some(1));
        assert_eq!(*store.ingested.lock(), 1);
        assert_eq!(*api.uploaded.lock(), b">p1\nMKV\n".to_vec());
        // Progress was saved along the way
        assert!(store.saved.lock().len() > 4);
    }

    #[tokio::test]
    async fn opting_out_skips_the_contribution() {
        let api = FakeBakta::new(0, "successful");
        let store = FakeStore::default();
        let run = drive(&api, &store, new_run(false), &fast()).await.unwrap();
        assert_eq!(run.status, BAKTA_STATUS_SUCCESSFUL);
        assert!(run.ingest.is_none());
        assert_eq!(*store.ingested.lock(), 0);
    }

    #[tokio::test]
    async fn a_bakta_error_ends_the_run_with_the_log() {
        let api = FakeBakta::new(1, "error");
        let store = FakeStore::default();
        let run = drive(&api, &store, new_run(true), &fast()).await.unwrap();
        assert_eq!(run.status, BAKTA_STATUS_ERROR);
        let message = run.error_message.unwrap();
        assert!(message.contains("out of memory"), "{message}");
        assert_eq!(
            store.saved.lock().last().unwrap().status,
            BAKTA_STATUS_ERROR
        );
    }

    #[tokio::test]
    async fn a_resumed_run_only_polls() {
        let api = FakeBakta::new(0, "successful");
        let store = FakeStore::default();
        let mut run = new_run(false);
        run.bakta_job_id = "bakta-7".to_string();
        run.bakta_secret = "s".to_string();
        run.status = BAKTA_STATUS_RUNNING.to_string();
        let run = drive(&api, &store, run, &fast()).await.unwrap();
        assert_eq!(run.status, BAKTA_STATUS_SUCCESSFUL);
        assert_eq!(run.bakta_job_id, "bakta-7"); // no new job
        assert!(api.uploaded.lock().is_empty());
    }

    #[tokio::test]
    async fn a_deleted_job_stops_the_run_silently() {
        let api = FakeBakta::new(0, "successful");
        let store = FakeStore {
            deleted: true,
            ..FakeStore::default()
        };
        assert!(drive(&api, &store, new_run(true), &fast()).await.is_none());
        assert!(store.saved.lock().is_empty());
    }

    #[tokio::test]
    async fn runs_give_up_after_the_time_limit() {
        let api = FakeBakta::new(usize::MAX, "successful");
        let store = FakeStore::default();
        let mut run = new_run(false);
        run.created_at = (Utc::now() - chrono::Duration::hours(3)).to_rfc3339();
        let run = drive(&api, &store, run, &fast()).await.unwrap();
        assert_eq!(run.status, BAKTA_STATUS_ERROR);
        assert!(run.error_message.unwrap().contains("did not finish"));
    }

    fn sequence(id: &str, source: Option<&str>, seq: Option<&str>) -> SequenceInfo {
        SequenceInfo {
            id: id.to_string(),
            md5_hash: None,
            length: seq.map(str::len).unwrap_or(0),
            sequence: seq.map(str::to_string),
            annotation: None,
            annotation_source: source.map(str::to_string),
            annotation_release: None,
            seen_count: None,
            uniparc_id: None,
            ncbi_nrp_id: None,
            uniref100_id: None,
            product: None,
            gene: None,
            cog_category: None,
            ec_ids: None,
            go_ids: None,
        }
    }

    #[test]
    fn unmatched_and_optionally_aidb_matches_are_forwarded() {
        let sequences = [
            sequence("u1", None, Some("MKLV")),
            sequence("u2", None, None), // no text stored
            sequence("a1", Some(SOURCE_AIDB_DB), Some("MPQE")),
            sequence("b1", Some("bakta_db"), Some("MEEE")),
        ];
        let ids =
            |list: Vec<(String, String)>| list.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        assert_eq!(ids(select_sequences(&sequences, false)), ["u1"]);
        assert_eq!(ids(select_sequences(&sequences, true)), ["u1", "a1"]);
    }

    #[test]
    fn protein_detection_matches_the_web_interface() {
        let seq = |s: &str| vec![("x".to_string(), s.to_string())];
        assert!(looks_like_protein(&seq("MKLVEQ")));
        assert!(!looks_like_protein(&seq("ATGCGTACGTTAGC")));
        assert!(!looks_like_protein(&[]));
    }

    #[test]
    fn renewed_links_replace_the_ones_in_the_summary() {
        let files = BTreeMap::from([("json".to_string(), "https://s3/new.json".to_string())]);
        let summary = r#"{"jobID":"b1","resultFilesProtein":{"json":"https://s3/old.json"}}"#;
        let updated: serde_json::Value =
            serde_json::from_str(&with_files(summary, "bakta", &files)).unwrap();
        assert_eq!(updated["resultFilesProtein"]["json"], "https://s3/new.json");
        assert_eq!(updated["jobID"], "b1");
        assert_eq!(with_files("not json", "bakta", &files), "not json");
    }

    #[test]
    fn log_tails_are_short() {
        assert_eq!(with_log_tail("failed", "  "), "failed");
        let long = "x".repeat(MAX_LOG_CHARS + 10);
        let message = with_log_tail("failed", &long);
        assert!(message.ends_with(&"x".repeat(MAX_LOG_CHARS)));
        assert!(message.len() < MAX_LOG_CHARS + 50);
    }
}
