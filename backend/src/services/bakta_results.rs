//! ============================================================================
//! Reading Bakta protein results on the server
//!
//! * `ingest_entries` – port of `buildIngestEntries` in
//!   `frontend/src/api/bakta.ts`: one `CustomAnnotationEntry` per CDS of the
//!   Bakta JSON, keyed by `aa_hexdigest` (the MD5 AI-DB uses as well).
//! * `summary_json` – the summary the web interface shows for a finished run
//!   (same shape as `BaktaAnnotationSummary` in bakta.ts: stats, the first
//!   features, result file URLs).
//!
//! ============================================================================

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::models::CustomAnnotationEntry;

/// Features kept in the summary for display (like the web interface)
const SUMMARY_FEATURES: usize = 200;

/// The parts of a Bakta JSON result the server needs.
#[derive(Debug, Default, Deserialize)]
pub struct BaktaJson {
    #[serde(default)]
    pub stats: Option<Value>,
    #[serde(default)]
    pub features: Vec<Value>,
}

impl BaktaJson {
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes).map_err(|e| format!("Bakta result JSON is invalid: {e}"))
    }
}

#[derive(Debug, Default, Deserialize)]
struct Feature {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    aa_hexdigest: Option<String>,
    #[serde(default)]
    length: Option<usize>,
    #[serde(default)]
    aa: Option<String>,
    #[serde(default)]
    hypothetical: Option<bool>,
    #[serde(default)]
    gene: Option<String>,
    #[serde(default)]
    product: Option<String>,
    #[serde(default)]
    db_xrefs: Option<Vec<String>>,
    #[serde(default)]
    psc: Option<Psc>,
}

#[derive(Debug, Default, Deserialize)]
struct Psc {
    #[serde(default)]
    uniref90_id: Option<String>,
    #[serde(default)]
    ec_ids: Option<Vec<String>>,
    #[serde(default)]
    go_ids: Option<Vec<String>>,
    #[serde(default)]
    cog_category: Option<String>,
    #[serde(default)]
    identity: Option<f64>,
    #[serde(default)]
    evalue: Option<f64>,
}

/// One entry per CDS with an `aa_hexdigest`. Annotated CDS carry the
/// UniRef90 cluster (stored as lookup key in `uniref100_id` and
/// `uniref90_id`), hypothetical proteins only hash, length and the product
/// "hypothetical protein", so they count as known on the next lookup.
///
/// The server verifies every entry again before storing it
/// (`services::ingest`).
pub fn ingest_entries(json: &BaktaJson, workflow_mode: &str) -> Vec<CustomAnnotationEntry> {
    json.features
        .iter()
        .filter_map(|value| serde_json::from_value::<Feature>(value.clone()).ok())
        .filter_map(|feature| entry(feature, workflow_mode))
        .collect()
}

fn entry(feature: Feature, workflow_mode: &str) -> Option<CustomAnnotationEntry> {
    if feature.kind != "cds" {
        return None;
    }
    let md5_hash = feature.aa_hexdigest.filter(|h| !h.is_empty())?;
    let length = feature
        .length
        .or_else(|| feature.aa.as_ref().map(|aa| aa.chars().count()))?;
    let psc = feature.psc.unwrap_or_default();
    let xrefs = feature.db_xrefs.unwrap_or_default();
    let hypothetical = feature.hypothetical.unwrap_or(false);

    // EC numbers: structured psc.ec_ids first, otherwise "EC:" cross references
    let ec_ids = non_empty_join(psc.ec_ids.unwrap_or_default()).or_else(|| {
        non_empty_join(
            xrefs
                .iter()
                .filter_map(|x| x.strip_prefix("EC:").map(str::to_string))
                .collect(),
        )
    });
    // GO terms: psc.go_ids first, otherwise "GO:" cross references (with prefix)
    let go_ids = non_empty_join(psc.go_ids.unwrap_or_default()).or_else(|| {
        non_empty_join(
            xrefs
                .iter()
                .filter(|x| x.starts_with("GO:"))
                .cloned()
                .collect(),
        )
    });
    // COG category: a single letter, psc first, otherwise "COG:X"
    let cog_category = psc.cog_category.filter(|c| !c.is_empty()).or_else(|| {
        xrefs
            .iter()
            .find(|x| x.starts_with("COG:") && x.len() == 5)
            .map(|x| x[4..].to_string())
    });

    let uniref90_id = psc.uniref90_id.filter(|id| !id.is_empty());
    Some(CustomAnnotationEntry {
        md5_hash,
        length,
        uniparc_id: None,
        ncbi_nrp_id: None,
        uniref100_id: uniref90_id.clone(),
        uniref90_id,
        gene: if hypothetical { None } else { feature.gene },
        product: if hypothetical {
            Some("hypothetical protein".to_string())
        } else {
            feature.product
        },
        ec_ids,
        go_ids,
        cog_category,
        source: Some("bakta-web".to_string()),
        tool_version: None,
        workflow_mode: Some(workflow_mode.to_string()),
        psc_identity: psc.identity,
        psc_evalue: psc.evalue,
    })
}

fn non_empty_join(items: Vec<String>) -> Option<String> {
    let items: Vec<String> = items.into_iter().filter(|s| !s.is_empty()).collect();
    (!items.is_empty()).then(|| items.join(","))
}

/// Summary of a finished run for the web interface (`result_json` of the
/// Bakta state), in the shape of `BaktaAnnotationSummary`. Contains no secret.
pub fn summary_json(
    bakta_job_id: &str,
    workflow_mode: &str,
    files: &BTreeMap<String, String>,
    json: &BaktaJson,
) -> Value {
    let files_key = if workflow_mode == crate::models::BAKTA_WORKFLOW_BAKTFOLD {
        "resultFilesBaktfold"
    } else {
        "resultFilesProtein"
    };
    let mut summary = serde_json::json!({
        "jobID": bakta_job_id,
        "jobStatus": crate::models::BAKTA_STATUS_SUCCESSFUL,
        "sequenceType": "protein",
        "workflowMode": workflow_mode,
        "stats": json.stats,
        "featureCount": json.features.len(),
        "features": json.features.iter().take(SUMMARY_FEATURES).collect::<Vec<_>>(),
    });
    summary[files_key] = serde_json::to_value(files).unwrap_or(Value::Null);
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESULT: &str = r#"{
        "stats": {"no_cdss": 3, "no_hypotheticals": 1},
        "features": [
            {"type": "cds", "id": "p1", "length": 120,
             "aa_hexdigest": "0123456789abcdef0123456789abcdef",
             "gene": "dnaA", "product": "Chromosomal replication initiator protein DnaA",
             "db_xrefs": ["EC:3.6.4.12", "GO:0005524", "COG:L", "UniRef:UniRef90_P03004"],
             "psc": {"uniref90_id": "UniRef90_P03004", "identity": 99.1, "evalue": 1e-50}},
            {"type": "cds", "id": "p2", "length": 80,
             "aa_hexdigest": "fedcba9876543210fedcba9876543210",
             "hypothetical": true, "gene": null, "product": "hypothetical protein"},
            {"type": "cds", "id": "p3", "aa": "MKV",
             "aa_hexdigest": "11111111111111111111111111111111",
             "product": "Protein X",
             "psc": {"uniref90_id": "UniRef90_X", "ec_ids": ["1.1.1.1"],
                     "go_ids": ["GO:0000001", "GO:0000002"], "cog_category": "C"}},
            {"type": "cds", "id": "no-hash", "length": 10},
            {"type": "trna", "id": "t1"}
        ]
    }"#;

    #[test]
    fn entries_are_built_like_in_the_web_interface() {
        let json = BaktaJson::parse(RESULT.as_bytes()).unwrap();
        let entries = ingest_entries(&json, "bakta");
        assert_eq!(entries.len(), 3);

        let dna_a = &entries[0];
        assert_eq!(dna_a.length, 120);
        assert_eq!(dna_a.uniref90_id.as_deref(), Some("UniRef90_P03004"));
        assert_eq!(dna_a.uniref100_id.as_deref(), Some("UniRef90_P03004"));
        assert_eq!(dna_a.gene.as_deref(), Some("dnaA"));
        assert_eq!(dna_a.ec_ids.as_deref(), Some("3.6.4.12"));
        assert_eq!(dna_a.go_ids.as_deref(), Some("GO:0005524"));
        assert_eq!(dna_a.cog_category.as_deref(), Some("L"));
        assert_eq!(dna_a.psc_identity, Some(99.1));
        assert_eq!(dna_a.source.as_deref(), Some("bakta-web"));
        assert_eq!(dna_a.workflow_mode.as_deref(), Some("bakta"));

        let hypothetical = &entries[1];
        assert_eq!(hypothetical.gene, None);
        assert_eq!(
            hypothetical.product.as_deref(),
            Some("hypothetical protein")
        );
        assert_eq!(hypothetical.uniref90_id, None);

        let from_psc = &entries[2];
        assert_eq!(from_psc.length, 3); // from the sequence
        assert_eq!(from_psc.ec_ids.as_deref(), Some("1.1.1.1"));
        assert_eq!(from_psc.go_ids.as_deref(), Some("GO:0000001,GO:0000002"));
        assert_eq!(from_psc.cog_category.as_deref(), Some("C"));

        // Built entries pass the server-side validation
        for entry in &entries {
            assert!(entry.normalized().is_ok(), "{entry:?}");
        }
    }

    #[test]
    fn summary_has_the_web_interface_shape_and_no_secret() {
        let json = BaktaJson::parse(RESULT.as_bytes()).unwrap();
        let files = BTreeMap::from([("json".to_string(), "https://s3/a.json".to_string())]);
        let summary = summary_json("b1", "bakta", &files, &json);
        assert_eq!(summary["jobID"], "b1");
        assert_eq!(summary["featureCount"], 5);
        assert_eq!(summary["stats"]["no_cdss"], 3);
        assert_eq!(summary["resultFilesProtein"]["json"], "https://s3/a.json");
        assert!(summary.get("secret").is_none());
    }

    #[test]
    fn invalid_json_is_an_error() {
        assert!(BaktaJson::parse(b"not json").is_err());
        let empty = BaktaJson::parse(b"{}").unwrap();
        assert!(ingest_entries(&empty, "bakta").is_empty());
    }
}
