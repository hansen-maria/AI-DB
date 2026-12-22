//! `aidb annotate <FASTA>…` – `aidb identify`, then forward the proteins
//! without a match to Bakta and save Bakta's results as well.
//!
//! The AI-DB server runs the forwarding (`POST /api/job/{id}/bakta/run`): it
//! talks to Bakta, keeps the Bakta secret and – unless `--no-contribute` is
//! given – adds the annotations to the AI-DB annotations DB, so the next
//! lookup finds them. Interrupting only stops waiting; the runs continue on
//! the server (`aidb job bakta status|download`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aidb_client::types::{
    forwarding_file_name, BaktaRunRequest, IngestCustomAnnotationsResponse, StoredBaktaJob,
    BAKTA_STATUS_SUCCESSFUL, BAKTA_WORKFLOW_BAKTA, BAKTA_WORKFLOW_BAKTFOLD,
};
use aidb_client::{Client, WaitOptions};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use serde::Serialize;

use crate::cli::OutputFormat;
use crate::commands::download::{check_targets, human_bytes, save_url, SavedFile};
use crate::commands::identify::{self, IdentifyArgs, Item, Outcome};
use crate::commands::job::{short_id, Display};
use crate::error::{CliError, Result};
use crate::output::print_json;

/// Result files Bakta's protein workflow usually returns; checked before the
/// first upload so existing files are noticed early (others are checked when
/// they arrive).
const EXPECTED_KINDS: [&str; 4] = ["json", "tsv", "faa", "hypotheticals_tsv"];

pub struct AnnotateArgs<'a> {
    pub identify: IdentifyArgs<'a>,
    /// Bakta + Baktfold instead of plain Bakta
    pub baktfold: bool,
    /// Also forward matches from the AI-DB annotations DB
    pub recheck: bool,
    /// Add the annotations to the AI-DB annotations DB
    pub contribute: bool,
}

/// What happened to the forwarding of one file.
enum Forwarded {
    /// Every protein was found; nothing to forward
    Skipped,
    /// Bakta finished, its results are saved
    Done {
        run: Box<StoredBaktaJob>,
        saved: Vec<SavedFile>,
    },
    /// Bakta reported an error
    Failed(String),
    /// Starting, waiting or downloading failed
    Error(CliError),
}

pub async fn run(client: &Client, args: AnnotateArgs<'_>) -> Result<()> {
    let started = Instant::now();
    let workflow = if args.baktfold {
        BAKTA_WORKFLOW_BAKTFOLD
    } else {
        BAKTA_WORKFLOW_BAKTA
    };
    let tool = workflow; // file names: <base>_bakta.tsv / <base>_baktfold.tsv
    check_server(client, args.baktfold).await?;

    // 1. Hash lookup (checks the Bakta result names, too)
    let expected = |base: &str| -> Vec<String> {
        EXPECTED_KINDS
            .iter()
            .map(|kind| forwarding_file_name(base, tool, kind))
            .collect()
    };
    let items = identify::process(client, &args.identify, &expected).await?;

    let output = args.identify.output;
    let quiet = args.identify.quiet;
    let dir = args.identify.out.dir.as_path();
    let force = args.identify.out.force;
    let options = WaitOptions {
        max_wait: args
            .identify
            .max_wait
            .map(|max| max.saturating_sub(started.elapsed())),
        ..WaitOptions::default()
    };
    let request = BaktaRunRequest {
        workflow: workflow.to_string(),
        recheck: args.recheck,
        contribute: args.contribute,
    };
    let notes = output == OutputFormat::Human && !quiet;

    // 2. What needs forwarding
    let mut forwarded: Vec<Option<Forwarded>> = items.iter().map(|_| None).collect();
    let mut candidates = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let (Some(job_id), Some(Outcome::Saved(_))) = (item.job_id.as_deref(), &item.outcome)
        else {
            continue;
        };
        match forwardable(client, job_id, args.recheck).await {
            Ok(0) => forwarded[index] = Some(Forwarded::Skipped),
            Ok(_) => candidates.push(index),
            Err(error) => forwarded[index] = Some(Forwarded::Error(error.into())),
        }
    }

    // 3. Start the runs. The server limits unfinished runs per owner: when
    //    it refuses (429), wait for an earlier run before trying again.
    let mut runs: Vec<usize> = Vec::new();
    let mut finished: HashMap<usize, aidb_client::Result<StoredBaktaJob>> = HashMap::new();
    for index in candidates {
        let job_id = items[index].job_id.clone().unwrap_or_default();
        loop {
            match client.start_bakta_run(&job_id, &request).await {
                Ok(run) => {
                    if notes {
                        let count = run.submitted_count.unwrap_or_default();
                        eprintln!(
                            "{}  forwarding {count} proteins to {tool}",
                            short_id(&job_id)
                        );
                    }
                    runs.push(index);
                    break;
                }
                Err(error) if error.status() == Some(429) => {
                    let Some(earlier) = runs.iter().copied().find(|i| !finished.contains_key(i))
                    else {
                        forwarded[index] = Some(Forwarded::Error(error.into()));
                        break;
                    };
                    if notes {
                        eprintln!("waiting for an earlier Bakta run to finish…");
                    }
                    let earlier_job = items[earlier].job_id.clone().unwrap_or_default();
                    let result = client
                        .wait_for_bakta_run(&earlier_job, &options, |_| {})
                        .await;
                    finished.insert(earlier, result);
                }
                Err(error) => {
                    forwarded[index] = Some(Forwarded::Error(error.into()));
                    break;
                }
            }
        }
    }

    // 4. Wait for the remaining runs; Ctrl+C only stops waiting
    let waiting: Vec<(usize, String)> = runs
        .iter()
        .copied()
        .filter(|i| !finished.contains_key(i))
        .map(|i| (i, items[i].job_id.clone().unwrap_or_default()))
        .collect();
    if !waiting.is_empty() {
        let display = Display::choose(output, quiet);
        let job_ids: Vec<String> = waiting.iter().map(|(_, id)| id.clone()).collect();
        tokio::select! {
            results = wait_runs(client, &job_ids, &options, display) => {
                for ((index, _), (_, result)) in waiting.iter().zip(results) {
                    finished.insert(*index, result);
                }
            }
            _ = tokio::signal::ctrl_c() => {
                return Err(CliError::Interrupted(continue_hint(&job_ids)));
            }
        }
    }

    // 5. Save Bakta's results next to the AI-DB results
    for index in runs {
        let item = &items[index];
        let job_id = item.job_id.as_deref().unwrap_or_default();
        let outcome = match finished.remove(&index) {
            Some(Ok(run)) if run.status == BAKTA_STATUS_SUCCESSFUL => {
                let result = save_results(client, job_id, &run, dir, &item.base, tool, force).await;
                match result {
                    Ok(saved) => Forwarded::Done {
                        run: Box::new(run),
                        saved,
                    },
                    Err(error) => Forwarded::Error(error),
                }
            }
            Some(Ok(run)) => Forwarded::Failed(
                run.error_message
                    .unwrap_or_else(|| "Bakta reported an error".to_string()),
            ),
            Some(Err(error)) => Forwarded::Error(error.into()),
            None => Forwarded::Error(CliError::Usage("Bakta result missing".to_string())),
        };
        forwarded[index] = Some(outcome);
    }

    report(&items, &forwarded, args.contribute, output, quiet);
    exit_status(items, forwarded)
}

/// Fails early if the server cannot run the requested forwarding.
pub async fn check_server(client: &Client, baktfold: bool) -> Result<()> {
    let health = client.health().await?;
    let Some(forwarding) = health.forwarding.filter(|f| f.bakta) else {
        return Err(CliError::Usage(format!(
            "the server {} cannot forward to Bakta (it needs AI-DB with server-side \
             forwarding); use `aidb identify` and forward the unmatched proteins yourself",
            client.server()
        )));
    };
    if baktfold && !forwarding.baktfold {
        return Err(CliError::Usage(
            "Bakta + Baktfold is not available for protein sequences yet (the Bakta Web API \
             does not support it); leave out --baktfold to run plain Bakta"
                .to_string(),
        ));
    }
    Ok(())
}

/// Number of sequences the server would forward.
async fn forwardable(client: &Client, job_id: &str, recheck: bool) -> aidb_client::Result<usize> {
    let unmatched = client.count_sequences(job_id, "none").await?;
    let rechecked = if recheck {
        client.count_sequences(job_id, "aidb_db").await?
    } else {
        0
    };
    Ok(unmatched + rechecked)
}

/// How to continue after Ctrl+C.
pub fn continue_hint(job_ids: &[String]) -> String {
    let mut hint =
        String::from("stopped waiting; Bakta keeps running on the server. Continue with:");
    for job_id in job_ids {
        hint.push_str(&format!(
            "\n  aidb job bakta status {job_id}   (then: aidb job bakta download {job_id})"
        ));
    }
    hint
}

/// Waits for the Bakta runs of several jobs concurrently, with progress.
pub async fn wait_runs(
    client: &Client,
    job_ids: &[String],
    options: &WaitOptions,
    display: Display,
) -> Vec<(String, aidb_client::Result<StoredBaktaJob>)> {
    let multi = MultiProgress::new();
    let waits = job_ids.iter().map(|job_id| {
        let bar = if display == Display::Bars {
            multi.add(run_bar(job_id))
        } else {
            ProgressBar::hidden()
        };
        async move {
            let mut last_label: Option<String> = None;
            let result = client
                .wait_for_bakta_run(job_id, options, |run| {
                    bar.set_position(run.progress_percent.clamp(0, 100) as u64);
                    bar.set_message(run.progress_label.clone());
                    if display == Display::Lines
                        && last_label.as_deref() != Some(run.progress_label.as_str())
                    {
                        eprintln!(
                            "{}  bakta  {} ({} %)",
                            short_id(job_id),
                            run.progress_label,
                            run.progress_percent
                        );
                        last_label = Some(run.progress_label.clone());
                    }
                })
                .await;
            match &result {
                Ok(run) if run.status == BAKTA_STATUS_SUCCESSFUL => {
                    bar.finish_with_message("Bakta finished")
                }
                Ok(run) => bar.abandon_with_message(format!(
                    "Bakta failed: {}",
                    run.error_message.as_deref().unwrap_or("no reason given")
                )),
                Err(error) => bar.abandon_with_message(format!("error: {error}")),
            }
            (job_id.clone(), result)
        }
    });
    futures_util::future::join_all(waits).await
}

fn run_bar(job_id: &str) -> ProgressBar {
    let bar = ProgressBar::new(100);
    if let Ok(style) =
        ProgressStyle::with_template("{spinner} {prefix}  [{bar:30}] {pos:>3} %  {msg}")
    {
        bar.set_style(style.progress_chars("=> "));
    }
    bar.set_prefix(short_id(job_id).to_string());
    bar.set_message("waiting for Bakta…");
    bar.enable_steady_tick(Duration::from_millis(120));
    bar
}

/// Saves all result files of a finished run as `<base>_<tool>[_<part>].<ext>`
/// in `dir`. The links expire after a while; then fresh ones are fetched.
pub async fn save_results(
    client: &Client,
    job_id: &str,
    run: &StoredBaktaJob,
    dir: &Path,
    base: &str,
    tool: &str,
    force: bool,
) -> Result<Vec<SavedFile>> {
    let files = run.result_files();
    if files.is_empty() {
        return Err(CliError::Usage(format!(
            "the Bakta run of job {job_id} has no result files"
        )));
    }
    let targets: Vec<(String, PathBuf)> = files
        .keys()
        .map(|kind| {
            (
                kind.clone(),
                dir.join(forwarding_file_name(base, tool, kind)),
            )
        })
        .collect();
    let paths: Vec<PathBuf> = targets.iter().map(|(_, path)| path.clone()).collect();
    check_targets(&paths, force)?;

    let mut fresh: Option<std::collections::BTreeMap<String, String>> = None;
    let mut saved = Vec::with_capacity(targets.len());
    for (kind, path) in targets {
        let bytes = match save_url(client, &files[&kind], &path).await {
            Ok(bytes) => bytes,
            Err(error) if link_expired(&error) => {
                // The server renews the links when the run is read
                if fresh.is_none() {
                    fresh = client.bakta_run(job_id).await?.map(|r| r.result_files());
                }
                let url = fresh.as_ref().and_then(|f| f.get(&kind)).ok_or(error)?;
                save_url(client, url, &path).await?
            }
            Err(error) => return Err(error),
        };
        saved.push(SavedFile {
            format: format!("{tool}:{kind}"),
            path: Some(path),
            bytes,
        });
    }
    Ok(saved)
}

/// Presigned links answer 403 (sometimes 400) once they expired.
fn link_expired(error: &CliError) -> bool {
    matches!(error, CliError::Client(e) if matches!(e.status(), Some(400 | 403)))
}

// ── Output ───────────────────────────────────────────────────────────────────

/// JSON shape of one entry of `aidb annotate -o json`.
#[derive(Serialize)]
struct Report<'a> {
    file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<&'a str>,
    /// Hash lookup: "completed" | "failed" | "error"
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    results: Option<&'a [SavedFile]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bakta: Option<BaktaReport<'a>>,
}

#[derive(Serialize)]
struct BaktaReport<'a> {
    /// "successful" | "skipped" (nothing to forward) | "failed" | "error"
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    submitted: Option<i64>,
    /// Added to the AI-DB annotations DB (absent with --no-contribute)
    #[serde(skip_serializing_if = "Option::is_none")]
    ingest: Option<&'a IngestCustomAnnotationsResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    results: Option<&'a [SavedFile]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn bakta_report(forwarded: &Forwarded) -> BaktaReport<'_> {
    let empty = BaktaReport {
        status: "",
        submitted: None,
        ingest: None,
        results: None,
        error: None,
    };
    match forwarded {
        Forwarded::Skipped => BaktaReport {
            status: "skipped",
            ..empty
        },
        Forwarded::Done { run, saved } => BaktaReport {
            status: "successful",
            submitted: run.submitted_count,
            ingest: run.ingest.as_ref(),
            results: Some(saved.as_slice()),
            ..empty
        },
        Forwarded::Failed(reason) => BaktaReport {
            status: "failed",
            error: Some(reason.clone()),
            ..empty
        },
        Forwarded::Error(error) => BaktaReport {
            status: "error",
            error: Some(error.to_string()),
            ..empty
        },
    }
}

fn report(
    items: &[Item],
    forwarded: &[Option<Forwarded>],
    contribute: bool,
    output: OutputFormat,
    quiet: bool,
) {
    if output == OutputFormat::Json {
        let reports: Vec<Report> = items
            .iter()
            .zip(forwarded)
            .map(|(item, forwarded)| {
                let (status, results, error) = match &item.outcome {
                    Some(Outcome::Saved(saved)) => ("completed", Some(saved.as_slice()), None),
                    Some(Outcome::JobFailed(reason)) => ("failed", None, Some(reason.clone())),
                    Some(Outcome::Error(error)) => ("error", None, Some(error.to_string())),
                    None => ("error", None, Some("not processed".to_string())),
                };
                Report {
                    file: item.path.display().to_string(),
                    job_id: item.job_id.as_deref(),
                    status,
                    results,
                    error,
                    bakta: forwarded.as_ref().map(bakta_report),
                }
            })
            .collect();
        print_json(&reports);
        return;
    }

    for (item, forwarded) in items.iter().zip(forwarded) {
        let file = item.path.display();
        let saved_paths = |saved: &[SavedFile]| {
            for saved in saved {
                if let Some(path) = &saved.path {
                    if quiet {
                        println!("{}", path.display());
                    } else {
                        println!("  → {} ({})", path.display(), human_bytes(saved.bytes));
                    }
                }
            }
        };
        match &item.outcome {
            Some(Outcome::Saved(saved)) => {
                if !quiet {
                    println!("{file}");
                }
                saved_paths(saved);
            }
            Some(Outcome::JobFailed(reason)) => {
                eprintln!("{file}: job failed: {reason}");
                continue;
            }
            Some(Outcome::Error(error)) => {
                eprintln!("{file}: {error}");
                continue;
            }
            None => {
                eprintln!("{file}: not processed");
                continue;
            }
        }
        match forwarded {
            Some(Forwarded::Skipped) if !quiet => {
                println!("  Bakta: nothing to forward, every protein was found")
            }
            Some(Forwarded::Done { run, saved }) => {
                if !quiet {
                    println!("  Bakta: {}", bakta_summary(run, contribute));
                }
                saved_paths(saved);
            }
            Some(Forwarded::Failed(reason)) => eprintln!("{file}: Bakta failed: {reason}"),
            Some(Forwarded::Error(error)) => eprintln!("{file}: Bakta: {error}"),
            _ => {}
        }
    }
}

/// e.g. `312 proteins annotated; AI-DB annotations DB: 290 new, 12 completed`
fn bakta_summary(run: &StoredBaktaJob, contribute: bool) -> String {
    let submitted = run
        .submitted_count
        .map(|n| format!("{n} proteins annotated"))
        .unwrap_or_else(|| "finished".to_string());
    match (&run.ingest, contribute) {
        (Some(ingest), _) => format!(
            "{submitted}; AI-DB annotations DB: {} new, {} completed",
            ingest.ingested, ingest.updated
        ),
        (None, false) => format!("{submitted}; not added to the AI-DB annotations DB"),
        (None, true) => {
            format!("{submitted}; the annotations could not be added to the AI-DB annotations DB")
        }
    }
}

/// 0 when every file was identified and forwarded (or had nothing to
/// forward). A single file reports its own error; with several files,
/// "x of y files failed" (exit 5 when all failed, 9 when some did), unless
/// nothing worked because of a problem with its own exit code.
fn exit_status(items: Vec<Item>, forwarded: Vec<Option<Forwarded>>) -> Result<()> {
    let total = items.len();
    let mut failures: Vec<CliError> = Vec::new();
    for (item, forwarded) in items.into_iter().zip(forwarded) {
        let job_id = item.job_id.unwrap_or_default();
        let failure = match (item.outcome, forwarded) {
            (Some(Outcome::Saved(_)), Some(Forwarded::Skipped | Forwarded::Done { .. })) => None,
            (Some(Outcome::Saved(_)), Some(Forwarded::Failed(reason))) => {
                Some(CliError::JobFailed {
                    job_id,
                    reason: format!("Bakta: {reason}"),
                })
            }
            (Some(Outcome::Saved(_)), Some(Forwarded::Error(error))) => Some(error),
            (Some(Outcome::Saved(_)), None) => {
                Some(CliError::Usage("Bakta forwarding missing".to_string()))
            }
            (Some(Outcome::JobFailed(reason)), _) => Some(CliError::JobFailed { job_id, reason }),
            (Some(Outcome::Error(error)), _) => Some(error),
            (None, _) => Some(CliError::Usage("not processed".to_string())),
        };
        failures.extend(failure);
    }

    if failures.is_empty() {
        return Ok(());
    }
    let failed = failures.len();
    if total == 1 || (failed == total && failures.iter().all(|e| matches!(e, CliError::Client(_))))
    {
        return Err(failures.remove(0));
    }
    Err(CliError::JobsFailed { failed, total })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(outcome: Outcome) -> Item {
        Item {
            path: PathBuf::from("x.faa"),
            base: "x".to_string(),
            job_id: Some("j".to_string()),
            outcome: Some(outcome),
        }
    }

    fn run(status: &str) -> StoredBaktaJob {
        serde_json::from_value(serde_json::json!({
            "job_id": "j", "bakta_job_id": "b", "sequence_type": "protein",
            "status": status, "progress_label": "", "progress_percent": 100,
            "result_files_json": null, "result_json": null, "origin": "server",
            "submitted_count": 12,
            "created_at": "t", "updated_at": "t"
        }))
        .unwrap()
    }

    #[test]
    fn skipped_and_done_forwardings_succeed() {
        let items = vec![
            item(Outcome::Saved(Vec::new())),
            item(Outcome::Saved(Vec::new())),
        ];
        let forwarded = vec![
            Some(Forwarded::Skipped),
            Some(Forwarded::Done {
                run: Box::new(run("SUCCESSFUL")),
                saved: Vec::new(),
            }),
        ];
        assert!(exit_status(items, forwarded).is_ok());
    }

    #[test]
    fn a_failed_bakta_run_fails_the_file() {
        let single = exit_status(
            vec![item(Outcome::Saved(Vec::new()))],
            vec![Some(Forwarded::Failed("out of memory".into()))],
        )
        .unwrap_err();
        assert_eq!(single.exit_code(), crate::exit::JOB_FAILED);
        assert!(single.to_string().contains("Bakta: out of memory"));

        let some = exit_status(
            vec![
                item(Outcome::Saved(Vec::new())),
                item(Outcome::Saved(Vec::new())),
            ],
            vec![
                Some(Forwarded::Skipped),
                Some(Forwarded::Failed("x".into())),
            ],
        )
        .unwrap_err();
        assert_eq!(some.exit_code(), crate::exit::PARTIAL);
    }

    #[test]
    fn summaries_mention_the_contribution() {
        let mut done = run("SUCCESSFUL");
        assert_eq!(
            bakta_summary(&done, false),
            "12 proteins annotated; not added to the AI-DB annotations DB"
        );
        done.ingest = Some(IngestCustomAnnotationsResponse {
            ingested: 10,
            updated: 2,
            unchanged: 0,
            rejected: 0,
            total: 12,
        });
        assert_eq!(
            bakta_summary(&done, true),
            "12 proteins annotated; AI-DB annotations DB: 10 new, 2 completed"
        );
    }

    #[test]
    fn interrupting_explains_how_to_continue() {
        let hint = continue_hint(&["3f2b8c1e-5d4a-4e7b-9a6c-1d2e3f4a5b6c".to_string()]);
        assert!(hint.contains("aidb job bakta status 3f2b8c1e-5d4a-4e7b-9a6c-1d2e3f4a5b6c"));
    }

    #[test]
    fn expired_links_are_recognised() {
        let expired = CliError::from(aidb_client::Error::Api {
            status: 403,
            detail: String::new(),
        });
        assert!(link_expired(&expired));
        assert!(!link_expired(&CliError::Usage(String::new())));
    }
}
