use super::*;
use crate::cli::{Args, print_json};
use serde_json::{Value, json};

pub(crate) fn explain(args: &mut Args, state: &Path) -> Result<()> {
    let output = args.opt("--output")?;
    let json = args.flag("--json");
    let input = args.pos()?;
    args.end()?;
    let s = Sandbox::open(state, false)?;
    let id = s
        .catalog
        .resolve_export(&input)
        .or_else(|e| s.ledger.lookup(&input)?.map(|p| p.digest.clone()).ok_or(e))?;
    let report = snapshot(&s, &id)?;
    if let Some(path) = output {
        crate::view::render_html(
            &report,
            Path::new(&path),
            include_str!("../../ui/workflow.js"),
        )?;
        if !json {
            println!("Inspection: {}", Path::new(&path).canonicalize()?.display());
        }
    }
    if json {
        return print_json(&report);
    }
    println!(
        "Run {}\nExport {}\nContent {}",
        report["export"]["run"].as_str().unwrap_or_default(),
        id,
        report["export"]["content"].as_str().unwrap_or_default()
    );
    for (site, info) in report["receivers"]
        .as_object()
        .context("missing receivers")?
    {
        println!(
            "{}: {} · {} confirmed effect(s)",
            site,
            info["status"].as_str().unwrap_or("unavailable"),
            info["applied"]
                .as_u64()
                .context("missing applied effect count")?
        );
    }
    Ok(())
}

pub(super) fn snapshot(s: &Sandbox, id: &str) -> Result<Value> {
    let (export, assessment, key) = s.evidence(id)?;
    let state = s.ledger.snapshot()?;
    let policy = s.workflow.policy();
    let current_runtime = crate::producer::runtime_identity();
    let mut receivers = BTreeMap::new();
    for (site, cell) in &assessment.cells {
        let health = state.domains.iter().find(|h| h.habitat == *site);
        let checked = selection::decision(s, id, *site, &export, &assessment, &key);
        let decision = checked.as_ref().ok();
        let experiment = decision.and_then(|d| d.experiment.as_ref());
        let verdict = experiment.map(|r| r.trial.verdict());
        let inputs = s.workflow.recipients[site]
            .transplant
            .as_ref()
            .map(|spec| spec.case_inputs());
        let status = if decision.is_none() || !health.is_some_and(|h| h.healthy) {
            "unavailable"
        } else if export.runtime != current_runtime {
            "needs rerun"
        } else if health.is_some_and(|h| h.paused) {
            "paused"
        } else if decision.is_some_and(|d| d.outcome == crate::ledger::TrialOutcome::Verified) {
            "qualified"
        } else {
            "held"
        };
        let receipts: Vec<_> = state
            .receipts
            .iter()
            .filter(|r| r.habitat == *site && r.digest == id)
            .collect();
        let applied = receipts
            .iter()
            .filter(|r| r.disposition == Disposition::Applied)
            .count();
        receivers.insert(*site,json!({"status":status,"checks":cell,"entry":policy.entries.contains(site),
            "routes":policy.routes[site],"receipts":receipts,"applied":applied,"health":health,
            "attestation":decision.map(|d|&d.attestation),"transplant":experiment.map(|r|&r.trial),
            "ecological_status":verdict.or_else(||s.workflow.has_transplants().then_some(transplant::Verdict::Unavailable)),
            "memory":experiment.map(|r|r.memory.as_slice()).unwrap_or_default(),
            "memory_warning":experiment.and_then(|r|r.memory_warning.as_ref()),
            "case_matches":experiment.map(|r|r.trial.case_matches()),"case_inputs":inputs,
            "evidence_error":checked.as_ref().err().map(|e|format!("{e:#}"))}));
    }
    let history: Vec<_> = state
        .operations
        .iter()
        .filter(|o| o.permit.digest == id)
        .collect();
    let lineage = state
        .artifacts
        .iter()
        .find(|a| a.digest == id)
        .context("export has no recorded origin")?;
    let roots: Vec<_> = state
        .roots
        .iter()
        .filter(|root| lineage.roots.contains(&root.id))
        .collect();
    Ok(
        json!({"schema":if s.workflow.has_transplants() {"ecopods.workflow.inspection.v2"} else {"ecopods.workflow.inspection.v1"},"workflow":s.workflow.name,"contract":s.workflow.digest(),
        "export_id":id,"export":export,"reference":assessment.reference_digest,"evidence":key,"receivers":receivers,
        "operations":history,"lineage":lineage,"roots":roots}),
    )
}
