use super::{MAX_CONTENT, load_workflow, object, transplant};
use crate::{
    catalog::hash,
    contract::{Workflow, parse_json},
    domain::Habitat,
    ledger::Ledger,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    content: String,
    contract: String,
    format: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    trial: Option<transplant::Report>,
}

pub(crate) struct RecoverySample {
    workflow: Workflow,
    site: Habitat,
    program: Option<Vec<u8>>,
    pub(crate) content: Vec<u8>,
}

pub(crate) fn recovery_sample(
    state: &Path,
    ledger: &Ledger,
    site: Habitat,
) -> Result<Option<RecoverySample>> {
    if ledger.graph_policy()?.is_none() {
        return Ok(None);
    }
    let workflow = load_workflow(state, ledger)?;
    let content = workflow.reference_bytes()?;
    ensure!(
        hash(&content) == workflow.reference_digest() && workflow.assess(&content).qualified(site),
        "installed reference does not pass the receiver checks for {site}"
    );
    let program = workflow.recipients[&site]
        .transplant
        .as_ref()
        .map(|spec| object(state, &spec.sha256))
        .transpose()?;
    Ok(Some(RecoverySample {
        workflow,
        site,
        program,
        content,
    }))
}

impl RecoverySample {
    pub(crate) fn observe(&self) -> Result<Vec<u8>> {
        let trial = self
            .program
            .as_ref()
            .map(|code| transplant::run(&self.workflow, self.site, code, &self.content, &[]))
            .transpose()?;
        self.envelope(trial)
    }

    pub(crate) fn verify(&self, state: &Path, digest: &str) -> Result<()> {
        let trial = if self.workflow.has_transplants() {
            let bytes = object(state, digest)?;
            let envelope: Envelope = serde_json::from_value(parse_json(&bytes, MAX_CONTENT)?)
                .context("read readiness envelope")?;
            envelope.trial
        } else {
            None
        };
        // The receiver supplies its own enrolled content, contract and runtime when rebuilding
        // the signed input. Only the case observations come from the host's evidence object.
        ensure!(
            hash(&self.envelope(trial)?) == digest,
            "readiness input differs from the receiver's trusted reference"
        );
        Ok(())
    }

    fn envelope(&self, trial: Option<transplant::Report>) -> Result<Vec<u8>> {
        let format = match (self.workflow.has_transplants(), &trial) {
            (false, None) => "ecopods.readiness.v1",
            (true, Some(report)) => {
                report.validate(&self.workflow, self.site, &self.content)?;
                let verdict = report.verdict();
                ensure!(
                    report.priority.is_empty() && verdict == transplant::Verdict::Adapted,
                    "recovery held for {}: trusted reference trial {verdict:?}, case matches {}",
                    self.site,
                    report.case_matches()
                );
                "ecopods.readiness.v2"
            }
            _ => bail!("recovery requires the enrolled receiver's readiness evidence"),
        };
        Ok(serde_json::to_vec(&Envelope {
            content: self.workflow.reference_digest().into(),
            contract: self.workflow.digest().into(),
            format: format.into(),
            trial,
        })?)
    }
}
