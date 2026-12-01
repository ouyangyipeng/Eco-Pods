use crate::{
    catalog::{Catalog, Event},
    domain::Habitat,
    ledger::Ledger,
    tide::{self, Checkpoint, Decision, Order},
    workflow::Evaluation,
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::{fs, io::Write, path::Path};

#[derive(Serialize)]
pub struct Report {
    schema: &'static str,
    pub artifacts: Vec<Value>,
    pub events: Vec<Event>,
    pub receipts: Vec<Value>,
    pub checkpoint: Option<Checkpoint>,
    pub live: Vec<Decision>,
    pub run_status: &'static str,
    pub replays: Vec<Value>,
    pub ledger: Value,
    pub selection: Option<String>,
}

pub fn report(catalog: &Catalog, ledger: &Ledger, selection: Option<&str>) -> Result<Report> {
    let artifacts = artifact_views(catalog, ledger)?;
    let events = catalog.events()?;
    let (mut observed, issues) = inspect_releases(catalog, ledger)?;
    if !issues.is_empty() {
        if let Some(site) = observed
            .domains
            .iter_mut()
            .find(|d| d.habitat == Habitat::Preview)
        {
            site.healthy = false;
            site.issues.extend(issues);
        }
        observed.receipts.retain(|r| r.habitat != Habitat::Preview);
        observed.effects.retain(|r| r.habitat != Habitat::Preview);
    }
    let mut snapshot = serde_json::to_value(observed)?;
    snapshot["external_approvals"] = serde_json::to_value(
        catalog.records::<crate::release::ApprovalEvidence>("release-approval")?,
    )?;
    let receipts = snapshot
        .get("receipts")
        .and_then(Value::as_array)
        .context("invalid receiver snapshot")?
        .clone();
    let (checkpoint, actual) = match catalog.recent_run()? {
        Some((cp, run)) => (Some(cp), run),
        None => (None, None),
    };
    let run_status = if actual.is_some() {
        "complete"
    } else if checkpoint.is_some() {
        "incomplete"
    } else {
        "absent"
    };
    let mut replays = Vec::new();
    if let Some(input) = &checkpoint {
        for order in [Order::Habitat, Order::Deadline] {
            for width in [1, 2, 3] {
                replays.push(json!({"width":width,"order":order,"decisions":tide::replay(input,width,order)?}));
            }
        }
    }
    if let Some(id) = selection {
        ensure!(
            artifacts
                .iter()
                .any(|a| a["evaluation"]["trial"]["candidate_digest"] == id)
                || events.iter().any(|e| e.op.as_deref() == Some(id))
                || snapshot["operations"].as_array().is_some_and(|ops| ops
                    .iter()
                    .any(|op| op["permit"]["body"]["operation"] == id)),
            "unknown artifact or operation {id}"
        );
    }
    Ok(Report {
        schema: "ecopods.inspection.v1",
        artifacts,
        events,
        receipts,
        checkpoint,
        run_status,
        live: actual.map(|r| r.decisions).unwrap_or_default(),
        replays,
        ledger: snapshot,
        selection: selection.map(str::to_owned),
    })
}

pub fn inspect_releases(
    cat: &Catalog,
    ledger: &Ledger,
) -> Result<(crate::ledger::Snapshot, Vec<String>)> {
    let snapshot = ledger.snapshot()?;
    let mut issues = Vec::new();
    for op in snapshot
        .operations
        .iter()
        .filter(|o| o.permit.action == crate::ledger::Action::Publish)
    {
        let receipt = snapshot
            .receipts
            .iter()
            .find(|r| r.operation == op.permit.operation);
        if let Err(e) = crate::release::verify_history(cat, &op.permit, receipt) {
            issues.push(format!("{}: {e:#}", op.permit.operation));
        }
    }
    Ok((snapshot, issues))
}

fn artifact_views(cat: &Catalog, ledger: &Ledger) -> Result<Vec<Value>> {
    let mut results = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (id, ev) in cat.records::<Evaluation>("evaluation")? {
        let digest = &ev.trial.candidate_digest;
        if !seen.insert(digest.clone()) {
            continue;
        }
        let mut a = json!({"id":id,"evaluation":ev,"sites":{},"trials":{}});
        for site in Habitat::ALL {
            let value = (|| -> Result<(String, String, Evaluation)> {
                let att = ledger
                    .trial(digest, site)?
                    .context("receiver has no signed trial for this artifact")?;
                let observed: Evaluation = cat.get(&att.trial.evidence_digest, "evaluation")?;
                ensure!(
                    observed.trial.candidate_digest == *digest,
                    "receiver and catalog disagree"
                );
                let state = if observed.current(cat, site).is_err() {
                    "stale"
                } else if observed.qualifies(site)
                    && att.trial.outcome == crate::ledger::TrialOutcome::Verified
                {
                    "qualified"
                } else {
                    "held"
                };
                Ok((att.trial.evidence_digest.clone(), state.into(), observed))
            })();
            match value {
                Ok((eid, status, record)) => {
                    a[site.as_str()] = json!(status == "qualified");
                    a["sites"][site.as_str()] = json!({"status":status,"evidence":eid});
                    a["trials"][site.as_str()] = json!(record.trial);
                }
                Err(e) => {
                    a[site.as_str()] = json!(false);
                    a["sites"][site.as_str()] =
                        json!({"status":"unavailable","reason":format!("{e:#}")});
                }
            }
        }
        results.push(a);
    }
    Ok(results)
}

pub fn write_html(report: &Report, path: &Path) -> Result<()> {
    render_html(report, path, include_str!("../ui/viewer.js"))
}

pub(crate) fn render_html(report: &impl Serialize, path: &Path, script: &str) -> Result<()> {
    ensure!(
        path.extension().is_some_and(|e| e == "html"),
        "inspection output requires an .html path"
    );
    if path.try_exists()? {
        use std::io::Read;
        let mut header = String::new();
        fs::File::open(path)?.take(64).read_to_string(&mut header)?;
        ensure!(
            header.starts_with("<!doctype html>\n<!-- Eco-Pods generated snapshot -->"),
            "destination is not an Eco-Pods report"
        );
    }
    let data = serde_json::to_string(report)?
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    let template = include_str!("../ui/index.html");
    use ring::rand::{SecureRandom, SystemRandom};
    let mut nonce = [0u8; 16];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow::anyhow!("could not generate report nonce"))?;
    let html = template
        .replace("ECO_NONCE", &hex::encode(nonce))
        .replace("/* ECO_CSS */", include_str!("../ui/style.css"))
        .replace("/* ECO_JS */", script)
        .replace("<!-- ECO_DATA -->", &data);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(html.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}
