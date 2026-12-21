//! ============================================================================
//! Client for the Bakta Web API (V2, protein workflows)
//!
//! Used by the server-side Bakta runs (`services::bakta_runner`). Mirrors the
//! V2 calls of `frontend/src/api/bakta.ts`:
//!
//!   init   POST /v2/job/init    {name, workflow_kind}  → job ref + upload links
//!   upload PUT  <presigned URL> (headers of the link sent unchanged)
//!   start  POST /v2/job/start   {job, workflow_kind, config: {}}
//!   list   POST /v2/job/list    {jobs: [job]}          → status (lowercase)
//!   result POST /v2/job/result  job                    → presigned result URLs
//!   logs   GET  /v2/job/logs?job_id=&secret=
//!
//! The base URL comes from `AI_DB_BAKTA_API` (default: the public Bakta API).
//! The calls sit behind the `BaktaApi` trait so the runner can be tested
//! without network access.
//! ============================================================================

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

/// Public Bakta API (stable)
pub const DEFAULT_BAKTA_API: &str = "https://api.bakta.computational.bio/api";

/// Timeout of an ordinary API call
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Uploads and result downloads may be large
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Longest error body passed on (logs, error messages)
const MAX_ERROR_CHARS: usize = 300;

/// Workflow kind of the plain protein annotation
pub const WORKFLOW_BAKTA_PROTEINS: &str = "bakta_proteins";
/// Upload slot for the protein FASTA
pub const UPLOAD_PROTEIN_FASTA: &str = "protein_fasta";

/// Job handle on the Bakta server (V2, snake_case)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRef {
    pub job_id: String,
    pub secret: String,
}

/// Presigned upload link of an initialised job
#[derive(Debug, Clone, Deserialize)]
pub struct UploadLink {
    pub upload_kind: String,
    pub url: String,
    /// Headers that must be sent unchanged with the PUT (part of the signature)
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InitResponse {
    pub job: JobRef,
    #[serde(default)]
    pub uploads: Vec<UploadLink>,
}

impl InitResponse {
    pub fn upload(&self, kind: &str) -> Option<&UploadLink> {
        self.uploads.iter().find(|u| u.upload_kind == kind)
    }
}

#[derive(Debug, Deserialize)]
struct ListResponse {
    #[serde(default)]
    jobs: Vec<ListedJob>,
    #[serde(default)]
    failed_jobs: Vec<ListedJob>,
}

#[derive(Debug, Deserialize)]
struct ListedJob {
    job_id: String,
    status: String,
}

#[derive(Debug, Deserialize)]
struct ResultResponse {
    result: ResultBody,
}

#[derive(Debug, Deserialize)]
struct ResultBody {
    #[serde(default)]
    files: BTreeMap<String, Option<String>>,
}

#[derive(Debug, Deserialize)]
struct LogsResponse {
    #[serde(default)]
    stages: Vec<StageLog>,
}

#[derive(Debug, Deserialize)]
struct StageLog {
    #[serde(default)]
    stage: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    content: String,
}

/// The Bakta API calls a run needs. Errors are short, user-presentable texts.
///
/// The futures are `Send`, so runs can be spawned on the tokio runtime.
pub trait BaktaApi: Send + Sync {
    fn init_job(
        &self,
        name: &str,
        workflow_kind: &str,
    ) -> impl Future<Output = Result<InitResponse, String>> + Send;

    fn upload(
        &self,
        link: &UploadLink,
        body: Vec<u8>,
    ) -> impl Future<Output = Result<(), String>> + Send;

    fn start_job(
        &self,
        job: &JobRef,
        workflow_kind: &str,
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Lowercase status (`init`, `running`, `successful`, `error`), `None`
    /// while the job is not listed yet.
    fn job_status(
        &self,
        job: &JobRef,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send;

    /// Result file URLs by kind (`json`, `tsv`, `faa`, `hypotheticals_tsv`, …).
    /// Presigned: they expire, ask again for fresh ones.
    fn result_files(
        &self,
        job: &JobRef,
    ) -> impl Future<Output = Result<BTreeMap<String, String>, String>> + Send;

    /// Downloads a (presigned) result file.
    fn fetch(&self, url: &str) -> impl Future<Output = Result<Vec<u8>, String>> + Send;

    /// All stage logs, for error messages.
    fn logs(&self, job: &JobRef) -> impl Future<Output = Result<String, String>> + Send;
}

/// `BaktaApi` over HTTP.
#[derive(Debug, Clone)]
pub struct BaktaHttpClient {
    http: reqwest::Client,
    /// Base URL without trailing slash, e.g. `https://api.bakta.computational.bio/api`
    base: String,
}

impl BaktaHttpClient {
    /// Client for `AI_DB_BAKTA_API` (or the public Bakta API).
    pub fn from_env() -> Result<Self, String> {
        let base = std::env::var("AI_DB_BAKTA_API")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BAKTA_API.to_string());
        Self::new(&base)
    }

    pub fn new(base: &str) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("ai-db-api/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("Cannot create the Bakta API client: {e}"))?;
        Ok(Self {
            http,
            base: base.trim().trim_end_matches('/').to_string(),
        })
    }

    fn v2(&self, path: &str) -> String {
        format!("{}/v2/{path}", self.base)
    }

    async fn post_json<B: Serialize + ?Sized>(
        &self,
        what: &str,
        path: &str,
        body: &B,
    ) -> Result<reqwest::Response, String> {
        let response = self
            .http
            .post(self.v2(path))
            .timeout(REQUEST_TIMEOUT)
            .json(body)
            .send()
            .await
            .map_err(|e| format!("Bakta API {what} failed: {e}"))?;
        check(what, response).await
    }
}

/// Turns a non-2xx response into a short error text.
async fn check(what: &str, response: reqwest::Response) -> Result<reqwest::Response, String> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    Err(format!(
        "Bakta API {what} failed ({status}): {}",
        shorten(body.trim(), MAX_ERROR_CHARS)
    ))
}

fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let tail: String = text.chars().take(max_chars).collect();
        format!("{tail}…")
    }
}

/// Status of `job` in a `/job/list` response body.
fn parse_status(body: &str, job: &JobRef) -> Result<Option<String>, String> {
    let list: ListResponse = serde_json::from_str(body)
        .map_err(|e| format!("Bakta API list: unexpected response ({e})"))?;
    if let Some(failed) = list.failed_jobs.iter().find(|j| j.job_id == job.job_id) {
        return Err(format!(
            "Bakta job {} could not be queried: {}",
            job.job_id, failed.status
        ));
    }
    Ok(list
        .jobs
        .iter()
        .find(|j| j.job_id == job.job_id)
        .map(|j| j.status.to_lowercase()))
}

/// Non-empty result URLs of a `/job/result` response body.
fn parse_result_files(body: &str) -> Result<BTreeMap<String, String>, String> {
    let result: ResultResponse = serde_json::from_str(body)
        .map_err(|e| format!("Bakta API result: unexpected response ({e})"))?;
    Ok(result
        .result
        .files
        .into_iter()
        .filter_map(|(kind, url)| url.filter(|u| !u.is_empty()).map(|u| (kind, u)))
        .collect())
}

fn header_map(headers: &HashMap<String, String>) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("Bakta API upload: invalid header name '{name}'"))?;
        let value = HeaderValue::from_str(value)
            .map_err(|_| "Bakta API upload: invalid header value".to_string())?;
        map.insert(name, value);
    }
    Ok(map)
}

impl BaktaApi for BaktaHttpClient {
    async fn init_job(&self, name: &str, workflow_kind: &str) -> Result<InitResponse, String> {
        let body = serde_json::json!({ "name": name, "workflow_kind": workflow_kind });
        self.post_json("init", "job/init", &body)
            .await?
            .json::<InitResponse>()
            .await
            .map_err(|e| format!("Bakta API init: unexpected response ({e})"))
    }

    async fn upload(&self, link: &UploadLink, body: Vec<u8>) -> Result<(), String> {
        // No Content-Type, exactly like Bakta Web's own uploads; the headers
        // handed out with the link are part of the signature.
        let response = self
            .http
            .put(&link.url)
            .headers(header_map(&link.headers)?)
            .body(body)
            .timeout(TRANSFER_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("Upload to Bakta failed: {e}"))?;
        check("upload", response).await.map(|_| ())
    }

    async fn start_job(&self, job: &JobRef, workflow_kind: &str) -> Result<(), String> {
        let body = serde_json::json!({
            "job": job,
            "workflow_kind": workflow_kind,
            "config": {},
        });
        self.post_json("start", "job/start", &body)
            .await
            .map(|_| ())
    }

    async fn job_status(&self, job: &JobRef) -> Result<Option<String>, String> {
        let body = serde_json::json!({ "jobs": [job] });
        let text = self
            .post_json("list", "job/list", &body)
            .await?
            .text()
            .await
            .map_err(|e| format!("Bakta API list failed: {e}"))?;
        parse_status(&text, job)
    }

    async fn result_files(&self, job: &JobRef) -> Result<BTreeMap<String, String>, String> {
        let text = self
            .post_json("result", "job/result", job)
            .await?
            .text()
            .await
            .map_err(|e| format!("Bakta API result failed: {e}"))?;
        parse_result_files(&text)
    }

    async fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
        let response = self
            .http
            .get(url)
            .timeout(TRANSFER_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("Downloading a Bakta result failed: {e}"))?;
        let response = check("result download", response).await?;
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| format!("Downloading a Bakta result failed: {e}"))
    }

    async fn logs(&self, job: &JobRef) -> Result<String, String> {
        let response = self
            .http
            .get(self.v2("job/logs"))
            .query(&[
                ("job_id", job.job_id.as_str()),
                ("secret", job.secret.as_str()),
            ])
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("Bakta API logs failed: {e}"))?;
        let logs: LogsResponse = check("logs", response)
            .await?
            .json()
            .await
            .map_err(|e| format!("Bakta API logs: unexpected response ({e})"))?;
        Ok(logs
            .stages
            .iter()
            .map(|s| format!("[{} – {}]\n{}", s.stage, s.status, s.content))
            .collect::<Vec<_>>()
            .join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> JobRef {
        JobRef {
            job_id: "b1".to_string(),
            secret: "s".to_string(),
        }
    }

    #[test]
    fn init_response_finds_the_protein_upload() {
        let init: InitResponse = serde_json::from_str(
            r#"{"job":{"job_id":"b1","secret":"s"},"workflow_kind":"bakta_proteins",
                "uploads":[{"upload_kind":"protein_fasta","required":true,
                            "url":"https://s3/x","headers":{"x-amz-acl":"private"}}]}"#,
        )
        .unwrap();
        assert_eq!(init.job, job());
        let link = init.upload(UPLOAD_PROTEIN_FASTA).unwrap();
        assert_eq!(link.headers["x-amz-acl"], "private");
        assert!(init.upload("genome_fasta").is_none());
        assert!(header_map(&link.headers).is_ok());
    }

    #[test]
    fn status_is_lowercase_and_missing_jobs_are_none() {
        let body = r#"{"jobs":[{"job_id":"b1","status":"RUNNING"}],"failed_jobs":[]}"#;
        assert_eq!(
            parse_status(body, &job()).unwrap().as_deref(),
            Some("running")
        );
        assert_eq!(parse_status(r#"{"jobs":[]}"#, &job()).unwrap(), None);
        let failed = r#"{"jobs":[],"failed_jobs":[{"job_id":"b1","status":"NOT_FOUND"}]}"#;
        assert!(parse_status(failed, &job()).is_err());
    }

    #[test]
    fn result_files_drop_missing_urls() {
        let body = r#"{"job_id":"b1","result":{"result_kind":"bakta_proteins",
            "files":{"json":"https://s3/a.json","tsv":"https://s3/a.tsv","faa":null}}}"#;
        let files = parse_result_files(body).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files["json"], "https://s3/a.json");
    }

    #[test]
    fn long_errors_are_shortened() {
        assert_eq!(shorten("abc", 5), "abc");
        assert_eq!(shorten("abcdef", 3), "abc…");
    }
}
