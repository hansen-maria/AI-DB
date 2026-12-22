//! ============================================================================
//! Handlers for Bakta job persistence
//!
//! Routes:
//!   POST   /api/job/{job_id}/bakta  → save_bakta_job
//!   GET    /api/job/{job_id}/bakta  → get_bakta_job
//!   DELETE /api/job/{job_id}/bakta  → delete_bakta_job
//!   POST   /api/job/{job_id}/bakta/ingest → ingest_bakta_results
//!   POST   /api/job/{job_id}/bakta/run    → start_bakta_run
//!
//! Reading (GET) is public for anyone who knows the job ID (share link);
//! save / delete / ingest / run require the job owner (cookie or API token).
//!
//! Two kinds of runs share the state: runs the web interface drives itself
//! (origin "browser", saved with POST …/bakta) and runs the server
//! orchestrates (origin "server", started with POST …/bakta/run, see
//! `services::bakta_runner`). While a server run is active, the web
//! interface can neither overwrite nor delete its state.
//! ============================================================================

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use axum_extra::extract::CookieJar;

use chrono::{DateTime, Utc};

use crate::auth::{authorize_owner, owner_from_request, validate_owner};
use crate::services::bakta_runner::{
    looks_like_protein, refresh_result_files, select_sequences, spawn_claimed,
    BAKTFOLD_UNSUPPORTED_MESSAGE,
};
use crate::services::ingest::verify_and_ingest;

use crate::models::{
    BaktaJobStateResponse, BaktaRunRequest, ErrorResponse, IngestCustomAnnotationsRequest,
    IngestCustomAnnotationsResponse, JobStatus, SaveBaktaJobRequest, SaveBaktaJobResponse,
    StoredBaktaJob, BAKTA_ORIGIN_BROWSER, BAKTA_ORIGIN_SERVER, BAKTA_STATUS_INIT,
    BAKTA_WORKFLOW_BAKTA, BAKTA_WORKFLOW_BAKTFOLD,
};

use crate::state::AppState;

type ApiError = (StatusCode, Json<ErrorResponse>);

fn api_error(status: StatusCode, detail: impl Into<String>) -> ApiError {
    (status, Json(ErrorResponse::new(detail)))
}

/// A run the web interface started but stopped reporting on (tab closed)
/// for this long no longer blocks a new run.
const STALE_BROWSER_RUN_HOURS: i64 = 2;

/// Refuses changes by the web interface while a server run is active.
fn ensure_no_active_server_run(state: &AppState, job_id: &str) -> Result<(), ApiError> {
    match state.load_bakta_job(job_id) {
        Ok(Some(run)) if run.origin == BAKTA_ORIGIN_SERVER && run.is_active() => Err(api_error(
            StatusCode::CONFLICT,
            "A Bakta run on the server is in progress for this job",
        )),
        _ => Ok(()),
    }
}

/// `true` if an unfinished browser run has not reported for a while.
fn is_stale_browser_run(run: &StoredBaktaJob) -> bool {
    run.origin == BAKTA_ORIGIN_BROWSER
        && DateTime::parse_from_rfc3339(&run.updated_at)
            .map(|t| Utc::now() - t.with_timezone(&Utc))
            .map(|age| age > chrono::Duration::hours(STALE_BROWSER_RUN_HOURS))
            .unwrap_or(true)
}

/// Save (upsert) Bakta job state.
/// Idempotent – called on every progress step and when the job finishes.
#[utoipa::path(
    post,
    path = "/api/job/{job_id}/bakta",
    params(("job_id" = String, Path, description = "AI-DB job ID")),
    request_body = SaveBaktaJobRequest,
    responses(
        (status = 200, description = "State saved",    body = SaveBaktaJobResponse),
        (status = 403, description = "Not the job owner", body = ErrorResponse),
        (status = 409, description = "A server-side Bakta run is in progress", body = ErrorResponse),
        (status = 404, description = "Job not found",  body = ErrorResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    ),
    tag = "bakta"
)]
pub async fn save_bakta_job(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Json(request): Json<SaveBaktaJobRequest>,
) -> Result<Json<SaveBaktaJobResponse>, (StatusCode, Json<ErrorResponse>)> {
    authorize_owner(&state, &job_id, &jar, &headers)?;
    ensure_no_active_server_run(&state, &job_id)?;

    // Only count towards the "Bakta jobs started" KPI on the first save for this
    // AI-DB job – subsequent calls are progress-tick upserts of the same job.
    let is_new_bakta_job = state.load_bakta_job(&job_id).ok().flatten().is_none();

    state.upsert_bakta_job(&job_id, &request).map_err(|e| {
        tracing::error!("Failed to save bakta state for job {job_id}: {e}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new(e)),
        )
    })?;

    if is_new_bakta_job {
        state.record_bakta_job_started_kpi();
    }

    tracing::debug!(
        "Bakta state saved | job={job_id} | bakta_id={} | status={} | {}%",
        request.bakta_job_id,
        request.status,
        request.progress_percent,
    );

    Ok(Json(SaveBaktaJobResponse { saved: true }))
}

/// Load the Bakta state of an AI-DB job (runs of the web interface and of
/// the server). Returns 404 when no Bakta run has been started for the job.
///
/// The Bakta secret is only sent to the owner, and only for runs of the web
/// interface (it needs it to continue polling); server runs keep it on the
/// server. For finished server runs, expired result links are renewed.
#[utoipa::path(
    get,
    path = "/api/job/{job_id}/bakta",
    params(("job_id" = String, Path, description = "AI-DB job ID")),
    responses(
        (status = 200, description = "State found",     body = BaktaJobStateResponse),
        (status = 404, description = "No state found",  body = ErrorResponse),
        (status = 500, description = "Database error",  body = ErrorResponse),
    ),
    tag = "bakta"
)]
pub async fn get_bakta_job(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Json<BaktaJobStateResponse>, ApiError> {
    let requester = owner_from_request(&jar, &headers);
    let is_owner = state
        .jobs()
        .get(&job_id)
        .is_some_and(|job| validate_owner(job.owner_id.as_ref(), requester.as_ref()));

    let mut stored = match state.load_bakta_job(&job_id) {
        Ok(Some(stored)) => stored,
        Ok(None) => {
            return Err(api_error(
                StatusCode::NOT_FOUND,
                format!("No Bakta state found for job {job_id}"),
            ))
        }
        Err(e) => {
            tracing::error!("Failed to load bakta state for job {job_id}: {e}");
            return Err(api_error(StatusCode::INTERNAL_SERVER_ERROR, e));
        }
    };

    refresh_result_files(&state, &mut stored).await;
    if !is_owner || stored.origin == BAKTA_ORIGIN_SERVER {
        redact_secret(&mut stored);
    }
    Ok(Json(BaktaJobStateResponse { state: stored }))
}

/// Removes the Bakta secret, also from the summary the web interface stored
/// (`secret`, and `webViewerUrl`, which contains it).
fn redact_secret(stored: &mut StoredBaktaJob) {
    stored.bakta_secret.clear();
    if let Some(summary) = stored.result_json.as_deref() {
        if let Ok(serde_json::Value::Object(mut map)) = serde_json::from_str(summary) {
            map.remove("secret");
            map.remove("webViewerUrl");
            stored.result_json = Some(serde_json::Value::Object(map).to_string());
        }
    }
}

/// Delete persisted Bakta job state. Idempotent – returns 200 even when no row existed.
#[utoipa::path(
    delete,
    path = "/api/job/{job_id}/bakta",
    params(("job_id" = String, Path, description = "AI-DB job ID")),
    responses(
        (status = 200, description = "State deleted (or never existed)"),
        (status = 403, description = "Not the job owner", body = ErrorResponse),
        (status = 409, description = "A server-side Bakta run is in progress", body = ErrorResponse),
        (status = 404, description = "Job not found", body = ErrorResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    ),
    tag = "bakta"
)]
pub async fn delete_bakta_job(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)> {
    authorize_owner(&state, &job_id, &jar, &headers)?;
    ensure_no_active_server_run(&state, &job_id)?;

    state.delete_bakta_job(&job_id).map_err(|e| {
        tracing::error!("Failed to delete bakta state for job {job_id}: {e}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new(e)),
        )
    })?;

    Ok(StatusCode::OK)
}

// ── POST /api/job/:job_id/bakta/ingest ────────────────────────────────────────

/// Store Bakta annotation results of this job in the AI-DB annotations DB.
///
/// * Only hashes of this job's *unmatched* sequences and of its AI-DB
///   annotations DB matches (re-check) are accepted; the length must match and
///   all fields are validated. Everything else is counted as `rejected`.
/// * New hashes are inserted. Existing entries are never overwritten – only
///   empty fields are filled in (`updated`); entries that already contain
///   everything submitted are `unchanged`.
/// * Each accepted entry counts as a sighting of the hash by this job
///   (`seen_count`, at most once per job).
#[utoipa::path(
    post,
    path = "/api/job/{job_id}/bakta/ingest",
    params(("job_id" = String, Path, description = "AI-DB job ID")),
    request_body = IngestCustomAnnotationsRequest,
    responses(
        (status = 200, description = "Entries processed",  body = IngestCustomAnnotationsResponse),
        (status = 403, description = "Not the job owner",  body = ErrorResponse),
        (status = 404, description = "Job not found",      body = ErrorResponse),
        (status = 500, description = "Database error",     body = ErrorResponse),
    ),
    tag = "bakta"
)]
pub async fn ingest_bakta_results(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Json(request): Json<IngestCustomAnnotationsRequest>,
) -> Result<Json<IngestCustomAnnotationsResponse>, (StatusCode, Json<ErrorResponse>)> {
    authorize_owner(&state, &job_id, &jar, &headers)?;
    let response = verify_and_ingest(&state, &job_id, &request.entries).map_err(|e| {
        tracing::error!("Ingest failed for job {job_id}: {e}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new(e)),
        )
    })?;
    Ok(Json(response))
}

// ── POST /api/job/:job_id/bakta/run ───────────────────────────────────────────

/// Forward the job's unmatched protein sequences to Bakta, run by the server.
///
/// The server creates the Bakta job, polls it, keeps the result file URLs and
/// – unless `contribute` is false – adds the annotations to the AI-DB
/// annotations DB (same verification as `…/bakta/ingest`). Follow the run
/// with `GET /api/job/{job_id}/bakta`; it continues when the client goes away
/// and after a server restart.
///
/// Protein sequences only. `workflow: "baktfold"` is refused while the Bakta
/// Web API has no Baktfold for protein input.
#[utoipa::path(
    post,
    path = "/api/job/{job_id}/bakta/run",
    params(("job_id" = String, Path, description = "AI-DB job ID")),
    request_body = BaktaRunRequest,
    responses(
        (status = 202, description = "Run started or queued; follow it with GET /api/job/{job_id}/bakta", body = BaktaJobStateResponse),
        (status = 403, description = "Not the job owner", body = ErrorResponse),
        (status = 404, description = "Job not found", body = ErrorResponse),
        (status = 409, description = "Job not completed yet, or a Bakta run is already in progress", body = ErrorResponse),
        (status = 422, description = "Nothing to forward, no protein input, or workflow not available", body = ErrorResponse),
        (status = 429, description = "Too many unfinished Bakta runs of this owner", body = ErrorResponse),
        (status = 503, description = "Forwarding is not available on this server", body = ErrorResponse),
    ),
    tag = "bakta"
)]
pub async fn start_bakta_run(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Json(request): Json<BaktaRunRequest>,
) -> Result<(StatusCode, Json<BaktaJobStateResponse>), ApiError> {
    let owner_id = authorize_owner(&state, &job_id, &jar, &headers)?;
    let forwarding = state.forwarding();
    if !forwarding.enabled() {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Forwarding to Bakta is not available on this server",
        ));
    }
    match request.workflow.as_str() {
        BAKTA_WORKFLOW_BAKTA => {}
        BAKTA_WORKFLOW_BAKTFOLD => {
            return Err(api_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                BAKTFOLD_UNSUPPORTED_MESSAGE,
            ))
        }
        other => {
            return Err(api_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Unknown workflow '{other}' (expected 'bakta' or 'baktfold')"),
            ))
        }
    }

    // What would be sent
    let sequences = {
        let jobs = state.jobs();
        let job = jobs
            .get(&job_id)
            .ok_or_else(|| api_error(StatusCode::NOT_FOUND, format!("Job not found: {job_id}")))?;
        if job.status != JobStatus::Completed {
            return Err(api_error(
                StatusCode::CONFLICT,
                "The job is not completed; Bakta can run once the hash lookup has finished",
            ));
        }
        select_sequences(
            job.sequences.as_deref().unwrap_or_default(),
            request.recheck,
        )
    };
    if sequences.is_empty() {
        let hint = if request.recheck {
            ""
        } else {
            " (matches from the AI-DB annotations DB can be re-checked with recheck: true)"
        };
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("No unmatched sequences to forward{hint}"),
        ));
    }
    if !looks_like_protein(&sequences) {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The server forwards protein sequences only; use the web interface for \
             nucleotide sequences",
        ));
    }

    // One run per job: claim it in this process, then check what is stored
    if !forwarding.claim(&job_id) {
        return Err(api_error(
            StatusCode::CONFLICT,
            "A Bakta run for this job is already in progress",
        ));
    }
    let refuse = |error: ApiError| {
        forwarding.release(&job_id);
        Err(error)
    };
    if let Ok(Some(existing)) = state.load_bakta_job(&job_id) {
        if existing.is_active() && !is_stale_browser_run(&existing) {
            let detail = if existing.origin == BAKTA_ORIGIN_SERVER {
                "A Bakta run for this job is already in progress"
            } else {
                "A Bakta run started in the web interface is still in progress for this job"
            };
            return refuse(api_error(StatusCode::CONFLICT, detail));
        }
    }
    let active_runs = state.active_server_bakta_runs().unwrap_or_default();
    let owned = {
        let jobs = state.jobs();
        active_runs
            .iter()
            .filter(|run| {
                jobs.get(&run.job_id)
                    .and_then(|job| job.owner_id.as_deref())
                    == Some(owner_id.as_str())
            })
            .count()
    };
    let limit = forwarding.config.max_runs_per_owner;
    if owned >= limit {
        return refuse(api_error(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "You already have {owned} Bakta runs in progress (limit: {limit}). \
                 Please wait until one of them has finished."
            ),
        ));
    }

    let now = Utc::now().to_rfc3339();
    let run = StoredBaktaJob {
        job_id: job_id.clone(),
        bakta_job_id: String::new(),
        bakta_secret: String::new(),
        sequence_type: "protein".to_string(),
        status: BAKTA_STATUS_INIT.to_string(),
        progress_label: "Queued".to_string(),
        progress_percent: 0,
        result_files_json: None,
        result_json: None,
        workflow_mode: request.workflow.clone(),
        workflow_stage: None,
        origin: BAKTA_ORIGIN_SERVER.to_string(),
        submitted_count: Some(sequences.len() as i64),
        error_message: None,
        contribute: Some(request.contribute),
        recheck: Some(request.recheck),
        ingest: None,
        created_at: now.clone(),
        updated_at: now,
    };
    if let Err(e) = state.save_bakta_run(&run) {
        tracing::error!("Failed to save bakta run for job {job_id}: {e}");
        return refuse(api_error(StatusCode::INTERNAL_SERVER_ERROR, e));
    }
    state.record_bakta_job_started_kpi();
    tracing::info!(
        "Bakta run for job {job_id} queued: {} sequences, contribute={}",
        sequences.len(),
        request.contribute
    );
    spawn_claimed(state.clone(), run.clone());

    Ok((
        StatusCode::ACCEPTED,
        Json(BaktaJobStateResponse { state: run }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(origin: &str, updated_at: &str) -> StoredBaktaJob {
        StoredBaktaJob {
            job_id: "j".to_string(),
            bakta_job_id: "b".to_string(),
            bakta_secret: "top-secret".to_string(),
            sequence_type: "protein".to_string(),
            status: "RUNNING".to_string(),
            progress_label: String::new(),
            progress_percent: 30,
            result_files_json: None,
            result_json: Some(
                r#"{"jobID":"b","secret":"top-secret","webViewerUrl":"https://x?secret=top-secret","stats":{}}"#
                    .to_string(),
            ),
            workflow_mode: "bakta".to_string(),
            workflow_stage: None,
            origin: origin.to_string(),
            submitted_count: None,
            error_message: None,
            contribute: None,
            recheck: None,
            ingest: None,
            created_at: updated_at.to_string(),
            updated_at: updated_at.to_string(),
        }
    }

    #[test]
    fn the_secret_is_removed_everywhere() {
        let mut state = stored(BAKTA_ORIGIN_BROWSER, "2026-12-21T10:00:00+00:00");
        redact_secret(&mut state);
        let json = serde_json::to_string(&state).unwrap();
        assert!(!json.contains("top-secret"), "{json}");
        assert!(json.contains("stats"));
    }

    #[test]
    fn only_old_browser_runs_are_stale() {
        let old = (Utc::now() - chrono::Duration::hours(3)).to_rfc3339();
        let recent = Utc::now().to_rfc3339();
        assert!(is_stale_browser_run(&stored(BAKTA_ORIGIN_BROWSER, &old)));
        assert!(!is_stale_browser_run(&stored(
            BAKTA_ORIGIN_BROWSER,
            &recent
        )));
        assert!(!is_stale_browser_run(&stored(BAKTA_ORIGIN_SERVER, &old)));
    }
}
