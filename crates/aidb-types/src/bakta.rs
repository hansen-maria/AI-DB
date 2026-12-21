//! ============================================================================
//! Data models for Bakta job persistence
//! ============================================================================

use serde::{Deserialize, Serialize};

use crate::custom_db::IngestCustomAnnotationsResponse;

/// `origin` of a run the web interface started and drives itself (it talks
/// to the Bakta API directly and saves its progress here).
pub const BAKTA_ORIGIN_BROWSER: &str = "browser";
/// `origin` of a run the server orchestrates (`POST /api/job/{id}/bakta/run`).
pub const BAKTA_ORIGIN_SERVER: &str = "server";

/// Workflow: plain Bakta annotation
pub const BAKTA_WORKFLOW_BAKTA: &str = "bakta";
/// Workflow: Bakta followed by Baktfold (structure-based, slower)
pub const BAKTA_WORKFLOW_BAKTFOLD: &str = "baktfold";

/// Run status values (`StoredBaktaJob::status`)
pub const BAKTA_STATUS_INIT: &str = "INIT";
pub const BAKTA_STATUS_RUNNING: &str = "RUNNING";
pub const BAKTA_STATUS_SUCCESSFUL: &str = "SUCCESSFUL";
pub const BAKTA_STATUS_ERROR: &str = "ERROR";

fn default_workflow_mode() -> String {
    BAKTA_WORKFLOW_BAKTA.to_string()
}

fn default_origin() -> String {
    BAKTA_ORIGIN_BROWSER.to_string()
}

fn default_true() -> bool {
    true
}

/// Persisted Bakta job state – one row per AI-DB job.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StoredBaktaJob {
    pub job_id: String,
    pub bakta_job_id: String,
    /// Secret of the job on the Bakta server. Only sent to the owner of the
    /// AI-DB job (empty and omitted for everyone else).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bakta_secret: String,
    /// "nucleotide" | "protein"
    pub sequence_type: String,
    /// "INIT" | "RUNNING" | "SUCCESSFUL" | "ERROR"
    pub status: String,
    pub progress_label: String,
    pub progress_percent: i64,
    /// JSON of BaktaResultFiles | BaktaProteinsResultFiles | BaktfoldResultFiles (all S3 URLs).
    /// Refreshed on every reload of a completed job so presigned URLs stay valid.
    pub result_files_json: Option<String>,
    /// Full BaktaAnnotationSummary JSON (stats + features + file URLs).
    /// Set once on first SUCCESSFUL completion.
    pub result_json: Option<String>,
    /// "bakta" (default, plain annotation) | "baktfold" (also runs Baktfold –
    /// finds more but takes considerably longer). Defaults to "bakta" for rows
    /// persisted before this field existed.
    #[serde(default = "default_workflow_mode")]
    pub workflow_mode: String,
    /// Only meaningful when workflow_mode == "baktfold" and sequence_type ==
    /// "protein": Baktfold has no combined protein workflow on the Bakta API,
    /// so it runs as two chained jobs. "bakta_proteins" | "baktfold" tracks
    /// which leg is currently in flight so a resumed session continues into
    /// stage 2 automatically once stage 1 finishes. Unused (None) for the
    /// nucleotide combined workflow, which is a single job.
    #[serde(default)]
    pub workflow_stage: Option<String>,
    /// "browser" (the web interface drives the run) | "server" (started with
    /// `POST /api/job/{id}/bakta/run`). Rows from before this field: "browser".
    #[serde(default = "default_origin")]
    pub origin: String,
    /// Number of sequences sent to Bakta (server runs)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_count: Option<i64>,
    /// Why a server run failed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Whether the results are added to the AI-DB annotations DB (server runs)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contribute: Option<bool>,
    /// Whether matches from the AI-DB annotations DB were sent along (server runs)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recheck: Option<bool>,
    /// Result of adding the annotations to the AI-DB annotations DB
    /// (server runs with `contribute`, once the run succeeded)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingest: Option<IngestCustomAnnotationsResponse>,
    pub created_at: String,
    pub updated_at: String,
}

impl StoredBaktaJob {
    /// `true` while the run has not reached SUCCESSFUL or ERROR.
    pub fn is_active(&self) -> bool {
        self.status != BAKTA_STATUS_SUCCESSFUL && self.status != BAKTA_STATUS_ERROR
    }

    /// Result file URLs (presigned, they expire) by kind, e.g. `json`, `tsv`,
    /// `faa`, `hypotheticals_tsv`. Empty while there are none.
    pub fn result_files(&self) -> std::collections::BTreeMap<String, String> {
        self.result_files_json
            .as_deref()
            .and_then(|json| {
                serde_json::from_str::<std::collections::BTreeMap<String, Option<String>>>(json)
                    .ok()
            })
            .map(|files| {
                files
                    .into_iter()
                    .filter_map(|(kind, url)| url.filter(|u| !u.is_empty()).map(|u| (kind, u)))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Request body for `POST /api/job/{job_id}/bakta/run`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BaktaRunRequest {
    /// "bakta" (default) | "baktfold"
    #[serde(default = "default_workflow_mode")]
    pub workflow: String,
    /// Also send the matches from the AI-DB annotations DB (re-check: the
    /// result only fills empty fields, it never overwrites)
    #[serde(default)]
    pub recheck: bool,
    /// Add the results to the AI-DB annotations DB (default: yes; only MD5
    /// hashes and annotations are stored, never the sequences)
    #[serde(default = "default_true")]
    pub contribute: bool,
}

impl Default for BaktaRunRequest {
    fn default() -> Self {
        Self {
            workflow: default_workflow_mode(),
            recheck: false,
            contribute: true,
        }
    }
}

/// Request body for POST /api/job/{job_id}/bakta
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SaveBaktaJobRequest {
    pub bakta_job_id: String,
    pub bakta_secret: String,
    pub sequence_type: String,
    pub status: String,
    pub progress_label: String,
    pub progress_percent: i64,
    /// Fresh S3 result file URLs – sent whenever new URLs are obtained from Bakta.
    pub result_files_json: Option<String>,
    /// Full summary JSON – sent once on first successful completion.
    pub result_json: Option<String>,
    /// See `StoredBaktaJob::workflow_mode`. Defaults to "bakta" so older
    /// frontend builds that don't send this field keep working unchanged.
    #[serde(default = "default_workflow_mode")]
    pub workflow_mode: String,
    /// See `StoredBaktaJob::workflow_stage`.
    #[serde(default)]
    pub workflow_stage: Option<String>,
}

/// Response body for POST /api/job/{job_id}/bakta
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SaveBaktaJobResponse {
    pub saved: bool,
}

/// Response body for GET /api/job/{job_id}/bakta
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BaktaJobStateResponse {
    pub state: StoredBaktaJob,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_request_defaults_to_plain_bakta_with_contribution() {
        let request: BaktaRunRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(request.workflow, BAKTA_WORKFLOW_BAKTA);
        assert!(!request.recheck);
        assert!(request.contribute);
    }

    #[test]
    fn old_rows_are_browser_runs_and_the_secret_can_be_omitted() {
        let json = r#"{"job_id":"j","bakta_job_id":"b","sequence_type":"protein",
            "status":"RUNNING","progress_label":"","progress_percent":10,
            "result_files_json":null,"result_json":null,
            "created_at":"t","updated_at":"t"}"#;
        let state: StoredBaktaJob = serde_json::from_str(json).unwrap();
        assert_eq!(state.origin, BAKTA_ORIGIN_BROWSER);
        assert!(state.bakta_secret.is_empty());
        assert!(state.is_active());
        assert!(!serde_json::to_string(&state)
            .unwrap()
            .contains("bakta_secret"));
    }

    #[test]
    fn result_files_skip_missing_urls() {
        let mut state: StoredBaktaJob = serde_json::from_str(
            r#"{"job_id":"j","bakta_job_id":"b","sequence_type":"protein",
            "status":"SUCCESSFUL","progress_label":"","progress_percent":100,
            "result_files_json":null,"result_json":null,
            "created_at":"t","updated_at":"t"}"#,
        )
        .unwrap();
        assert!(state.result_files().is_empty());
        state.result_files_json =
            Some(r#"{"json":"https://s3/x.json","tsv":"https://s3/x.tsv","faa":null}"#.into());
        let files = state.result_files();
        assert_eq!(files.len(), 2);
        assert_eq!(files["tsv"], "https://s3/x.tsv");
        assert!(!state.is_active());
    }
}
