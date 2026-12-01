//! A receiver's signed trial record binds its observed business results to one export.
use super::{Export, Sandbox, object, sha, transplant};
use crate::catalog::{RememberedCase, hash};
use crate::contract::{Assessment, Workflow};
use crate::domain::Habitat;
use crate::ledger::{Attestation, Signed, TrialOutcome, TrialRecord};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Evidence {
    format: String,
    export: String,
    precheck: String,
    pub memory: Vec<RememberedCase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_warning: Option<String>,
    pub trial: transplant::Report,
}

pub(super) struct Decision {
    pub key: String,
    pub outcome: TrialOutcome,
    pub experiment: Option<Evidence>,
    pub attestation: Signed<Attestation>,
}

pub(super) fn checked_record(
    state: &Path,
    workflow: &Workflow,
    site: Habitat,
    export: &str,
    content: &[u8],
    precheck: &str,
    digest: &str,
) -> Result<Evidence> {
    let bytes = object(state, digest)?;
    let record: Evidence =
        serde_json::from_value(crate::contract::parse_json(&bytes, super::MAX_CONTENT)?)?;
    ensure!(
        record.format == "ecopods.receiver-evidence.v1"
            && record.export == export
            && record.precheck == precheck,
        "experiment evidence belongs to a different export or static precheck"
    );
    ensure!(
        record
            .memory
            .iter()
            .map(|m| &m.case_id)
            .eq(record.trial.priority.iter()),
        "remembered cases differ from the actual trial order"
    );
    for m in &record.memory {
        sha(&m.source_export)?;
        sha(&m.evidence)?;
        ensure!(
            m.source_export != export,
            "a trial cannot inherit a memory from itself"
        );
    }
    let envelope: Export = serde_json::from_slice(&object(state, export)?)?;
    ensure!(
        envelope.contract == workflow.digest()
            && envelope.content == hash(content)
            && !record
                .trial
                .sandboxes()
                .any(|name| name == envelope.sandbox),
        "producer identity or content does not match the independent trial"
    );
    record
        .trial
        .validate_recorded(workflow, site, content, &envelope.runtime)?;
    Ok(record)
}

fn outcome(static_passed: bool, verdict: Option<transplant::Verdict>) -> TrialOutcome {
    match verdict {
        Some(transplant::Verdict::Unavailable | transplant::Verdict::HabitatUnready) => {
            TrialOutcome::Shadow
        }
        Some(transplant::Verdict::Incompatible) => TrialOutcome::Failed,
        _ if static_passed => TrialOutcome::Verified,
        _ => TrialOutcome::Failed,
    }
}

pub(super) fn decision(
    s: &Sandbox,
    id: &str,
    site: Habitat,
    export: &Export,
    checks: &Assessment,
    precheck: &str,
) -> Result<Decision> {
    let attestation = s
        .ledger
        .trial(id, site)?
        .context("receiver has no signed evidence for this export")?;
    ensure!(
        attestation.trial.context_digest == s.workflow.digest(),
        "receiver evidence is from a different workflow"
    );
    let key = attestation.trial.evidence_digest.clone();
    let experiment = if s.workflow.has_transplants() {
        Some(checked_record(
            &s.catalog.state,
            &s.workflow,
            site,
            id,
            &export.read_content(&s.catalog.state)?,
            precheck,
            &key,
        )?)
    } else {
        ensure!(key == precheck, "receiver and host evidence disagree");
        None
    };
    let outcome = outcome(
        checks.qualified(site),
        experiment.as_ref().map(|r| r.trial.verdict()),
    );
    ensure!(
        outcome == attestation.trial.outcome,
        "signed receiver outcome differs from the observed evidence"
    );
    Ok(Decision {
        key,
        outcome,
        experiment,
        attestation,
    })
}

fn prior_findings(
    s: &Sandbox,
    site: Habitat,
    export: &str,
    runtime: &str,
) -> Result<Vec<RememberedCase>> {
    let memories = s
        .catalog
        .remembered(s.workflow.digest(), runtime, site, export)?;
    for m in &memories {
        let signed = s
            .ledger
            .trial(&m.source_export, site)?
            .context("missing signed source for remembered trial")?;
        ensure!(
            signed.trial.evidence_digest == m.evidence
                && signed.trial.outcome == TrialOutcome::Failed
                && signed.trial.context_digest == s.workflow.digest(),
            "remembered case lacks verified evidence"
        );
        let (old, _, precheck) = s.evidence(&m.source_export)?;
        ensure!(
            old.runtime == runtime,
            "memory refers to a different runtime"
        );
        let source = checked_record(
            &s.catalog.state,
            &s.workflow,
            site,
            &m.source_export,
            &old.read_content(&s.catalog.state)?,
            &precheck,
            &m.evidence,
        )?;
        ensure!(
            source.export == m.source_export
                && source.trial.failed_case() == Some(m.case_id.as_str()),
            "recorded memory is not a failed business case"
        );
    }
    Ok(memories)
}

struct Experiment {
    key: String,
    record: Evidence,
}

fn observe(
    s: &Sandbox,
    id: &str,
    site: Habitat,
    export: &Export,
    precheck: &str,
    content: &[u8],
) -> Result<Experiment> {
    ensure!(
        export.runtime == crate::producer::runtime_identity(),
        "producer changed; use a new run ID"
    );
    // Only a verifier-signed terminal observation may survive a retry. If the host
    // stopped before the signature was recorded, repeat these cells in fresh VMs.
    let (memory, memory_warning) = if let Some(att) = s.ledger.trial(id, site)? {
        ensure!(
            att.trial.context_digest == s.workflow.digest(),
            "recorded trial has a different workflow"
        );
        let key = att.trial.evidence_digest.clone();
        let record = checked_record(
            &s.catalog.state,
            &s.workflow,
            site,
            id,
            content,
            precheck,
            &key,
        )?;
        if matches!(
            record.trial.verdict(),
            transplant::Verdict::Adapted | transplant::Verdict::Incompatible
        ) {
            return Ok(Experiment { key, record });
        }
        // A later generation's findings must not travel back in time into this rerun.
        (record.memory, record.memory_warning)
    } else {
        // Historical hints may accelerate a hold. Lost history must not prevent a
        // new generation from undergoing the full, originally authorized trial.
        match prior_findings(s, site, id, &export.runtime) {
            Ok(cases) => (cases, None),
            Err(error) => (
                Vec::new(),
                Some(format!("used the configured case order: {error:#}")),
            ),
        }
    };
    let priority = memory.iter().map(|m| m.case_id.clone()).collect::<Vec<_>>();
    let spec = s.workflow.recipients[&site]
        .transplant
        .as_ref()
        .context("receiver lacks a trial program")?;
    let program = object(&s.catalog.state, &spec.sha256)?;
    let trial = transplant::run(&s.workflow, site, &program, content, &priority)?;
    trial.validate(&s.workflow, site, content)?;
    let record = Evidence {
        format: "ecopods.receiver-evidence.v1".into(),
        export: id.into(),
        precheck: precheck.into(),
        memory,
        memory_warning,
        trial,
    };
    let bytes = serde_json::to_vec(&record)?;
    ensure!(
        bytes.len() <= super::MAX_CONTENT,
        "experiment evidence exceeds the storage limit"
    );
    let key = hash(&bytes);
    s.catalog.store_bytes(&key, &bytes)?;
    Ok(Experiment { key, record })
}

pub(super) fn register(
    s: &Sandbox,
    id: &str,
    site: Habitat,
    export: &Export,
    precheck: &str,
    checks: &Assessment,
    content: &[u8],
) -> Result<Option<Evidence>> {
    let experiment = if s.workflow.has_transplants() {
        Some(observe(s, id, site, export, precheck, content)?)
    } else {
        None
    };
    let key = experiment.as_ref().map_or(precheck, |x| x.key.as_str());
    let verdict = experiment.as_ref().map(|x| x.record.trial.verdict());
    if verdict == Some(transplant::Verdict::HabitatUnready) {
        // A failed trusted control implicates this habitat, including previously
        // qualified exports waiting to enter it. Only recovery may reopen it.
        s.ledger.pause(
            site,
            &format!("trusted reference failed in experiment {key}"),
        )?;
    }
    let result = outcome(checks.qualified(site), verdict);
    let version = s.catalog.issue_version(id, site, key)?;
    s.ledger.record_trial(
        id,
        site,
        &TrialRecord {
            version,
            context_digest: s.workflow.digest().into(),
            evidence_digest: key.into(),
            outcome: result,
        },
    )?;
    if let Some(case_id) = experiment
        .as_ref()
        .and_then(|x| x.record.trial.failed_case())
    {
        s.catalog.remember(
            s.workflow.digest(),
            &export.runtime,
            site,
            &RememberedCase {
                case_id: case_id.into(),
                source_export: id.into(),
                evidence: key.into(),
            },
        )?;
    }
    Ok(experiment.map(|x| x.record))
}
