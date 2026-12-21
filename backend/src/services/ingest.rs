//! ============================================================================
//! Adding annotations to the AI-DB annotations DB
//!
//! Shared by `POST /api/job/{job_id}/bakta/ingest` (runs driven by the web
//! interface) and the server-side Bakta runs (`services::bakta_runner`), so
//! both go through exactly the same verification:
//!
//!   * only hashes of the job's unmatched sequences and of its AI-DB
//!     annotations DB matches (re-check) are accepted – Bakta DB and BakRep
//!     matches never;
//!   * the length must match the job's sequence;
//!   * every field is validated (`CustomAnnotationEntry::normalized`);
//!   * each hash at most once per submission.
//!
//! Existing entries are never overwritten, only empty fields are filled in.
//! ============================================================================

use std::collections::{HashMap, HashSet};

use crate::models::{
    CustomAnnotationEntry, IngestCustomAnnotationsResponse, SequenceInfo, SOURCE_AIDB_DB,
};
use crate::state::AppState;

/// Hashes a job may contribute (lowercase MD5 → sequence length): its
/// unmatched sequences and its AI-DB annotations DB matches.
pub fn allowed_hashes(sequences: &[SequenceInfo]) -> HashMap<String, usize> {
    sequences
        .iter()
        .filter(|s| matches!(s.annotation_source.as_deref(), None | Some(SOURCE_AIDB_DB)))
        .filter_map(|s| s.md5_hash.as_ref().map(|h| (h.to_lowercase(), s.length)))
        .collect()
}

/// Normalizes and verifies `entries` against `allowed`. Returns the verified
/// entries and the number of rejected ones.
pub fn verify_entries(
    entries: &[CustomAnnotationEntry],
    allowed: &HashMap<String, usize>,
) -> (Vec<CustomAnnotationEntry>, usize) {
    let mut verified = Vec::with_capacity(entries.len().min(allowed.len()));
    let mut seen: HashSet<String> = HashSet::new();
    let mut rejected = 0usize;
    for raw in entries {
        let entry = match raw.normalized() {
            Ok(e) => e,
            Err(reason) => {
                tracing::debug!("Ingest: rejected entry ({reason})");
                rejected += 1;
                continue;
            }
        };
        match allowed.get(&entry.md5_hash) {
            Some(len) if *len == entry.length && seen.insert(entry.md5_hash.clone()) => {
                verified.push(entry)
            }
            _ => {
                tracing::debug!("Ingest: rejected entry (not part of this job)");
                rejected += 1;
            }
        }
    }
    (verified, rejected)
}

/// Verifies `entries` against job `job_id` and adds the accepted ones to the
/// AI-DB annotations DB. An unknown job accepts nothing.
pub fn verify_and_ingest(
    state: &AppState,
    job_id: &str,
    entries: &[CustomAnnotationEntry],
) -> Result<IngestCustomAnnotationsResponse, String> {
    let total = entries.len();
    let allowed = {
        let jobs = state.jobs();
        jobs.get(job_id)
            .and_then(|job| job.sequences.as_deref())
            .map(allowed_hashes)
            .unwrap_or_default()
    };

    let (verified, rejected) = verify_entries(entries, &allowed);
    tracing::info!(
        "Ingest job {job_id}: {} verified, {rejected} rejected of {total} entries",
        verified.len()
    );

    let stats = state.ingest_custom_annotations(&verified, job_id)?;
    Ok(IngestCustomAnnotationsResponse {
        ingested: stats.inserted,
        updated: stats.updated,
        unchanged: stats.unchanged,
        rejected,
        total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    fn sequence(hash: &str, length: usize, source: Option<&str>) -> SequenceInfo {
        SequenceInfo {
            id: hash.to_string(),
            md5_hash: Some(hash.to_string()),
            length,
            sequence: None,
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

    fn entry(hash: &str, length: usize, product: &str) -> CustomAnnotationEntry {
        CustomAnnotationEntry {
            md5_hash: hash.to_string(),
            length,
            uniparc_id: None,
            ncbi_nrp_id: None,
            uniref100_id: None,
            uniref90_id: None,
            gene: None,
            product: Some(product.to_string()),
            ec_ids: None,
            go_ids: None,
            cog_category: None,
            source: Some("bakta-web".to_string()),
            tool_version: None,
            workflow_mode: Some("bakta".to_string()),
            psc_identity: None,
            psc_evalue: None,
        }
    }

    #[test]
    fn only_unmatched_and_aidb_matches_may_be_contributed() {
        let allowed = allowed_hashes(&[
            sequence(HASH, 100, None),
            sequence(OTHER, 50, Some(SOURCE_AIDB_DB)),
            sequence("11111111111111111111111111111111", 10, Some("bakta_db")),
            sequence("22222222222222222222222222222222", 10, Some("bakrep_db")),
        ]);
        assert_eq!(allowed.len(), 2);
        assert_eq!(allowed[HASH], 100);
        assert_eq!(allowed[OTHER], 50);
    }

    #[test]
    fn entries_are_checked_against_the_job() {
        let allowed = allowed_hashes(&[sequence(HASH, 100, None), sequence(OTHER, 50, None)]);
        let (verified, rejected) = verify_entries(
            &[
                entry(&HASH.to_uppercase(), 100, "DNA polymerase"), // accepted (normalised)
                entry(HASH, 100, "duplicate"),                      // same hash again
                entry(OTHER, 51, "wrong length"),
                entry("33333333333333333333333333333333", 10, "foreign"),
                entry(OTHER, 50, "=HYPERLINK(\"x\")"), // invalid product
            ],
            &allowed,
        );
        assert_eq!(verified.len(), 1);
        assert_eq!(verified[0].md5_hash, HASH);
        assert_eq!(rejected, 4);
    }
}
