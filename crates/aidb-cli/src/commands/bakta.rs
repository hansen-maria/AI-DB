//! `aidb job bakta run|status|download <JOB>` – the forwarding of a single
//! job to Bakta, step by step (what `aidb annotate` does in one go).
//!
//! Useful to continue after Ctrl+C, to forward a job that was identified
//! earlier, or in pipelines that want each step separately.

use std::path::Path;
use std::time::Duration;

use aidb_client::types::{
    BaktaRunRequest, StoredBaktaJob, BAKTA_ORIGIN_SERVER, BAKTA_STATUS_SUCCESSFUL,
    BAKTA_WORKFLOW_BAKTA, BAKTA_WORKFLOW_BAKTFOLD,
};
use aidb_client::{Client, WaitOptions};

use crate::cli::OutputFormat;
use crate::commands::annotate::{check_server, save_results, wait_runs};
use crate::commands::download::{base_name, report_saved};
use crate::commands::job::Display;
use crate::error::{CliError, Result};
use crate::output::{print_json, print_rows, thousands};

pub struct RunArgs<'a> {
    pub job_id: &'a str,
    pub baktfold: bool,
    pub recheck: bool,
    pub contribute: bool,
    pub output: OutputFormat,
    pub quiet: bool,
}

/// `aidb job bakta run` – starts the forwarding and returns.
pub async fn run(client: &Client, args: RunArgs<'_>) -> Result<()> {
    check_server(client, args.baktfold).await?;
    let request = BaktaRunRequest {
        workflow: if args.baktfold {
            BAKTA_WORKFLOW_BAKTFOLD
        } else {
            BAKTA_WORKFLOW_BAKTA
        }
        .to_string(),
        recheck: args.recheck,
        contribute: args.contribute,
    };
    let run = client.start_bakta_run(args.job_id, &request).await?;

    match args.output {
        OutputFormat::Json => print_json(&without_secret(run)),
        OutputFormat::Human if args.quiet => {}
        OutputFormat::Human => {
            println!(
                "Bakta run started for job {} ({} proteins).",
                args.job_id,
                run.submitted_count
                    .map(thousands)
                    .unwrap_or_else(|| "?".to_string())
            );
            eprintln!();
            eprintln!(
                "Follow it with:     aidb job bakta status {} --wait",
                args.job_id
            );
            eprintln!(
                "Then download with: aidb job bakta download {}",
                args.job_id
            );
        }
    }
    Ok(())
}

pub struct StatusArgs<'a> {
    pub job_id: &'a str,
    pub wait: bool,
    pub max_wait: Option<Duration>,
    pub output: OutputFormat,
    pub quiet: bool,
}

/// `aidb job bakta status` – state of the run, optionally waiting for it.
/// With `--wait`, a failed run exits with 5.
pub async fn status(client: &Client, args: StatusArgs<'_>) -> Result<()> {
    let run = if args.wait {
        let options = WaitOptions {
            max_wait: args.max_wait,
            ..WaitOptions::default()
        };
        let display = Display::choose(args.output, args.quiet);
        let job_ids = [args.job_id.to_string()];
        let mut results = wait_runs(client, &job_ids, &options, display).await;
        results.remove(0).1?
    } else {
        load(client, args.job_id).await?
    };

    match args.output {
        OutputFormat::Json => print_json(&without_secret(run.clone())),
        OutputFormat::Human if args.quiet => println!("{}", run.status.to_lowercase()),
        OutputFormat::Human => print_rows(&rows(&run)),
    }

    if args.wait && run.status != BAKTA_STATUS_SUCCESSFUL {
        return Err(failed(args.job_id, &run));
    }
    Ok(())
}

pub struct DownloadArgs<'a> {
    pub job_id: &'a str,
    pub dir: &'a Path,
    pub force: bool,
    pub output: OutputFormat,
    pub quiet: bool,
}

/// `aidb job bakta download` – saves the result files of a finished run as
/// `<job name>_bakta.<ext>`.
pub async fn download(client: &Client, args: DownloadArgs<'_>) -> Result<()> {
    let run = load(client, args.job_id).await?;
    if run.is_active() {
        return Err(CliError::BaktaNotReady {
            job_id: args.job_id.to_string(),
            progress: run.progress_label.clone(),
        });
    }
    if run.status != BAKTA_STATUS_SUCCESSFUL {
        return Err(failed(args.job_id, &run));
    }

    let view = client.job_status(args.job_id).await?;
    if !view.is_owner {
        return Err(CliError::NotOwner(args.job_id.to_string()));
    }
    let base = base_name(view.job.filename.as_deref().unwrap_or(args.job_id));
    let saved = save_results(
        client,
        args.job_id,
        &run,
        args.dir,
        &base,
        tool(&run),
        args.force,
    )
    .await?;
    report_saved(&saved, args.output, args.quiet);
    Ok(())
}

async fn load(client: &Client, job_id: &str) -> Result<StoredBaktaJob> {
    client.bakta_run(job_id).await?.ok_or_else(|| {
        CliError::Usage(format!(
            "no Bakta run for job {job_id}; start one with `aidb job bakta run {job_id}`"
        ))
    })
}

/// `bakta` or `baktfold`, for file names.
fn tool(run: &StoredBaktaJob) -> &'static str {
    if run.workflow_mode == BAKTA_WORKFLOW_BAKTFOLD {
        BAKTA_WORKFLOW_BAKTFOLD
    } else {
        BAKTA_WORKFLOW_BAKTA
    }
}

fn failed(job_id: &str, run: &StoredBaktaJob) -> CliError {
    CliError::JobFailed {
        job_id: job_id.to_string(),
        reason: format!(
            "Bakta: {}",
            run.error_message
                .as_deref()
                .unwrap_or("the run ended with an error")
        ),
    }
}

/// The secret is only sent to the owner of runs started in the web
/// interface; never print it.
fn without_secret(mut run: StoredBaktaJob) -> StoredBaktaJob {
    run.bakta_secret.clear();
    run
}

fn rows(run: &StoredBaktaJob) -> Vec<(&'static str, String)> {
    let mut rows = vec![
        ("Job", run.job_id.clone()),
        (
            "Started by",
            if run.origin == BAKTA_ORIGIN_SERVER {
                "server (aidb or web interface)".to_string()
            } else {
                "web interface (browser)".to_string()
            },
        ),
        ("Workflow", tool(run).to_string()),
        ("Status", run.status.to_lowercase()),
        (
            "Progress",
            format!("{} ({} %)", run.progress_label, run.progress_percent),
        ),
    ];
    if let Some(count) = run.submitted_count {
        rows.push(("Proteins sent", thousands(count)));
    }
    match (&run.ingest, run.contribute) {
        (Some(ingest), _) => rows.push((
            "AI-DB annotations DB",
            format!("{} new, {} completed", ingest.ingested, ingest.updated),
        )),
        (None, Some(false)) => rows.push(("AI-DB annotations DB", "not added".to_string())),
        _ => {}
    }
    if let Some(error) = &run.error_message {
        rows.push(("Error", error.clone()));
    }
    let files = run.result_files();
    if !files.is_empty() {
        rows.push((
            "Result files",
            files.keys().cloned().collect::<Vec<_>>().join(", "),
        ));
    }
    rows.push(("Started", run.created_at.clone()));
    rows.push(("Updated", run.updated_at.clone()));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(status: &str) -> StoredBaktaJob {
        serde_json::from_value(serde_json::json!({
            "job_id": "j", "bakta_job_id": "b", "bakta_secret": "s",
            "sequence_type": "protein", "status": status,
            "progress_label": "Done", "progress_percent": 100,
            "result_files_json": "{\"json\":\"https://s3/a.json\",\"tsv\":\"https://s3/a.tsv\"}",
            "result_json": null, "origin": "server", "submitted_count": 1200,
            "contribute": false, "error_message": null,
            "created_at": "2026-12-21T10:00:00Z", "updated_at": "2026-12-21T10:30:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn status_rows_show_what_matters() {
        let rows = rows(&run("SUCCESSFUL"));
        let get = |label: &str| {
            rows.iter()
                .find(|(l, _)| *l == label)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("Status").as_deref(), Some("successful"));
        assert_eq!(get("Proteins sent").as_deref(), Some("1,200"));
        assert_eq!(get("AI-DB annotations DB").as_deref(), Some("not added"));
        assert_eq!(get("Result files").as_deref(), Some("json, tsv"));
    }

    #[test]
    fn the_secret_is_never_printed() {
        let json = serde_json::to_string(&without_secret(run("RUNNING"))).unwrap();
        assert!(!json.contains("bakta_secret"));
    }

    #[test]
    fn failed_runs_explain_why() {
        let mut failed_run = run("ERROR");
        failed_run.error_message = Some("Bakta reported an error".into());
        let error = failed("j", &failed_run);
        assert_eq!(error.exit_code(), crate::exit::JOB_FAILED);
        assert!(error.to_string().contains("Bakta: Bakta reported an error"));
    }
}
