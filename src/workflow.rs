use crate::{
    catalog::{Catalog, hash},
    domain::Habitat,
    ledger::{Action, Ledger, TrialOutcome, TrialRecord},
    memory,
    tide::{Checkpoint, Request},
    trial::{self, Artifact, Backend, TrialReport},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub fn target(site: &Habitat) -> &str {
    match *site {
        Habitat::Review => "review-archive",
        Habitat::Preview => "preview-current",
        _ => site.as_str(),
    }
}

#[derive(Serialize, Deserialize)]
pub struct RegressionCheck {
    pub habitat: Habitat,
    pub case_id: String,
    pub report_id: String,
    pub passed: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Evaluation {
    pub trial: TrialReport,
    pub regressions: Vec<RegressionCheck>,
}

impl Evaluation {
    pub fn qualifies(&self, site: Habitat) -> bool {
        self.trial.standard_evidence()
            && self.trial.qualified(site)
            && self
                .regressions
                .iter()
                .filter(|r| r.habitat == site)
                .all(|r| r.passed)
    }
    pub fn context(&self) -> String {
        memory::context(
            &self.trial.contract_digest,
            &self.trial.policy_digest,
            &self.trial.topology_digest,
        )
    }
    pub fn current(&self, catalog: &Catalog, site: Habitat) -> Result<()> {
        let active: Vec<_> = memory::active(catalog, &self.context())?
            .into_iter()
            .filter(|(_, c)| c.habitat == site)
            .map(|(id, _)| id)
            .collect();
        let observed: Vec<_> = self
            .regressions
            .iter()
            .filter(|r| r.habitat == site)
            .map(|r| r.case_id.clone())
            .collect();
        ensure!(
            active == observed,
            "regression policy changed; run trial again"
        );
        for check in self.regressions.iter().filter(|r| r.habitat == site) {
            let trial: TrialReport = catalog.get(&check.report_id, "regression-trial")?;
            ensure!(
                trial.candidate_digest == self.trial.candidate_digest
                    && trial.qualified(site) == check.passed,
                "stored regression trial is inconsistent"
            );
        }
        Ok(())
    }
}

pub fn prepare(state: &Path) -> Result<(Catalog, Ledger)> {
    let catalog = Catalog::open(state, true)?;
    let ledger = Ledger::open(state)?;
    for habitat in Habitat::ALL {
        ledger.register_target(habitat, target(&habitat))?;
    }
    Ok((catalog, ledger))
}

pub fn evaluate(catalog: &Catalog, asset: &Artifact, backend: Backend) -> Result<Evaluation> {
    let trial = trial::run(asset, backend)?;
    let mut result = Evaluation {
        trial,
        regressions: vec![],
    };
    for (case_id, case) in memory::active(catalog, &result.context())? {
        let report = trial::run_events(asset, backend, &case.events)?;
        let id = catalog.record("regression-trial", asset.digest(), &report)?;
        result.regressions.push(RegressionCheck {
            habitat: case.habitat,
            case_id,
            report_id: id,
            passed: report.qualified(case.habitat),
        });
    }
    Ok(result)
}

/// Only host ingress creates a root. Derivations inherit every declared source.
pub fn ingest(
    catalog: &Catalog,
    ledger: &Ledger,
    asset: &Artifact,
    backend: Backend,
    root: Option<&str>,
    parents: &[String],
) -> Result<(String, Evaluation)> {
    let evaluation = evaluate(catalog, asset, backend)?;
    let _policy = crate::catalog::policy_guard(&catalog.state, false)?;
    for site in Habitat::ALL {
        evaluation.current(catalog, site)?;
    }
    let digest = asset.digest();
    catalog.store_bytes(digest, asset.bytes())?;
    if parents.is_empty() {
        let default = format!("intake-{digest}");
        ledger.register_root(root.unwrap_or(&default), digest, 1)?;
    } else {
        ensure!(
            root.is_none(),
            "derived artifacts cannot request a fresh root"
        );
        ledger.derive(digest, parents)?;
    }
    let id = catalog.record("evaluation", digest, &evaluation)?;
    for site in Habitat::ALL {
        let qualified = evaluation.qualifies(site);
        let version = catalog.issue_version(digest, site, &id)?;
        ledger.record_trial(
            digest,
            site,
            &TrialRecord {
                version,
                context_digest: evaluation.context(),
                evidence_digest: id.clone(),
                outcome: if qualified {
                    TrialOutcome::Verified
                } else {
                    TrialOutcome::Failed
                },
            },
        )?;
        // A recorded report is reusable only after the trusted ledger accepts its context.
        let key = format!("trial-{id}-{site}-{version}");
        catalog.log(
            &key,
            digest,
            Some(site),
            None,
            "trial",
            if qualified {
                "candidate and reference passed"
            } else {
                "habitat contract did not pass"
            },
        )?;
    }
    Ok((id, evaluation))
}

pub fn latest_for(catalog: &Catalog, digest: &str, site: Habitat) -> Result<(String, Evaluation)> {
    let (id, _) = catalog.current_evidence(digest, site)?;
    let evaluation: Evaluation = catalog.get(&id, "evaluation")?;
    ensure!(
        evaluation.trial.candidate_digest == digest,
        "trial does not match artifact"
    );
    Ok((id, evaluation))
}

pub fn stage(
    catalog: &Catalog,
    ledger: &Ledger,
    op: &str,
    digest: &str,
    site: Habitat,
) -> Result<String> {
    let (report_id, evidence) = latest_for(catalog, digest, site)?;
    evidence.current(catalog, site)?;
    ensure!(evidence.qualifies(site), "target trial was refused");
    let permit =
        ledger.reserve_checked(op, digest, site, Action::Stage, target(&site), &report_id)?;
    catalog.log(
        &format!("approved-{op}"),
        digest,
        Some(site),
        Some(op),
        "authorized",
        "gateway reserved source credit",
    )?;
    let receipt = crate::transport::deliver(catalog, &permit)?;
    ledger.settle(&receipt)?;
    ensure!(
        receipt.disposition == crate::ledger::Disposition::Applied,
        "receiver fenced this operation without effect"
    );
    let receipt_id = hash(&serde_json::to_vec(&receipt)?);
    catalog.log(
        &format!("receipt-{op}"),
        digest,
        Some(site),
        Some(op),
        "receipt",
        &receipt_id,
    )?;
    Ok(receipt_id)
}

fn demo_input(stale: &Evaluation, healthy: &Evaluation, source: &str) -> Checkpoint {
    let mut requests = Vec::new();
    let mut add = |id: &str, ev: &Evaluation, root: &str, habitat: Habitat, deadline| {
        requests.push(Request {
            id: id.into(),
            artifact: ev.trial.candidate_digest.clone(),
            roots: vec![root.into()],
            habitat,
            target: target(&habitat).into(),
            ready: 0,
            deadline,
            acknowledged_after: 1,
            qualified: ev.qualifies(habitat),
            reason: if ev.qualifies(habitat) {
                "trial qualified".into()
            } else {
                "candidate failed target comparison".into()
            },
        });
    };
    add(
        &format!("{source}-review"),
        stale,
        source,
        Habitat::Review,
        3,
    );
    add(
        &format!("{source}-preview"),
        stale,
        source,
        Habitat::Preview,
        2,
    );
    add(
        "independent-preview",
        healthy,
        "independent-build",
        Habitat::Preview,
        3,
    );
    Checkpoint {
        requests,
        budgets: BTreeMap::from([(source.into(), 1), ("independent-build".into(), 1)]),
        outgoing: crate::domain::default_topology(),
    }
}

pub fn demo(catalog: &Catalog, ledger: &Ledger, backend: Backend) -> Result<()> {
    let artifact = match backend {
        Backend::Declarative => Artifact::stale_candidate(),
        Backend::OpenShell => Artifact::from_bytes(include_bytes!("../examples/stale.patch"))?,
    };
    let source = match backend {
        Backend::Declarative => "candidate-build",
        Backend::OpenShell => "candidate-patch",
    };
    let (_, candidate) = ingest(catalog, ledger, &artifact, backend, Some(source), &[])?;
    let (_, independent) = ingest(
        catalog,
        ledger,
        &Artifact::healthy_candidate(),
        backend,
        Some("independent-build"),
        &[],
    )?;
    ledger.set_preview_head(
        target(&Habitat::Preview),
        &independent.trial.candidate_digest,
        44,
    )?;
    let input = demo_input(&candidate, &independent, source);
    crate::service::execute(catalog, ledger, &input)?;
    Ok(())
}

pub fn consume(
    catalog: &Catalog,
    ledger: &Ledger,
    digest: &str,
    op: &str,
    upstream: &str,
) -> Result<crate::ledger::Receipt> {
    let site = Habitat::Review;
    let (id, ev) = latest_for(catalog, digest, site)?;
    ev.current(catalog, site)?;
    ensure!(
        ev.qualifies(site),
        "receiving subscriber did not pass its trial"
    );
    let permit = ledger.reserve_consume(op, digest, target(&site), upstream, &id)?;
    let receipt = crate::transport::deliver(catalog, &permit)?;
    ledger.settle(&receipt)?;
    ensure!(
        receipt.disposition == crate::ledger::Disposition::Applied,
        "subscriber fenced this operation without effect"
    );
    catalog.log(
        &format!("receipt-{op}"),
        digest,
        Some(site),
        Some(op),
        "receipt",
        &hash(&serde_json::to_vec(&receipt)?),
    )?;
    Ok(receipt)
}
