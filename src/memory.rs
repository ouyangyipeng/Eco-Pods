use crate::{
    catalog::{Catalog, hash},
    domain::Habitat,
    trial::{self, Artifact, Backend},
};
use anyhow::{Context, Result, ensure};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Regression {
    pub tenant: String,
    pub habitat: Habitat,
    pub context: String,
    pub events: Vec<u32>,
    pub until: u64,
    pub incident: String,
    pub incident_trial: String,
    pub holdout_trial: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Trust {
    validator: String,
    approver: String,
}

#[derive(Serialize, Deserialize)]
struct Approved {
    case: Regression,
    validator_signature: String,
    approver_signature: String,
}

pub fn configure(state: &Path, validator: &str, approver: &str) -> Result<()> {
    let validator = hex::decode(validator)?;
    let approver = hex::decode(approver)?;
    ensure!(
        validator.len() == 32 && approver.len() == 32 && validator != approver,
        "two distinct Ed25519 public keys are required"
    );
    let trust = Trust {
        validator: hex::encode(validator),
        approver: hex::encode(approver),
    };
    crate::catalog::private_dir(state)?;
    let mut file = tempfile::NamedTempFile::new_in(state)?;
    file.write_all(&serde_json::to_vec(&trust)?)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(state.join("regression-trust.json"))
        .context("trust already provisioned or unwritable")?;
    Ok(())
}

pub fn context(contracts: &str, policy: &str, topology: &str) -> String {
    hash(format!("eco-pods/regression/v1/{contracts}/{policy}/{topology}").as_bytes())
}

pub fn propose(
    culprit: &Artifact,
    backend: Backend,
    site: Habitat,
    events: &[u32],
    until: u64,
) -> Result<Regression> {
    ensure!(until > now()?, "regression has expired");
    let incident = trial::run_events(culprit, backend, events)?;
    ensure!(
        !incident.qualified(site),
        "new order did not reproduce an incident for this habitat"
    );
    ensure!(
        incident.cells.iter().any(|c| c.habitat == site
            && c.role == trial::Role::Candidate
            && c.status == trial::CellStatus::Failed),
        "candidate execution did not establish a reproducible contract failure"
    );
    let mut holdout = events.to_vec();
    holdout.reverse();
    ensure!(holdout != events, "holdout ordering must be distinct");
    let good = trial::run_events(&Artifact::healthy_candidate(), backend, &holdout)?;
    ensure!(good.qualified(site), "known-good holdout failed");
    ensure!(
        incident.cells.iter().any(|c| c.habitat == site
            && c.passed
            && c.artifact_digest == incident.reference_digest),
        "reference also failed; diagnose habitat first"
    );
    Ok(Regression {
        tenant: "local".into(),
        habitat: site,
        context: context(
            &incident.contract_digest,
            &incident.policy_digest,
            &incident.topology_digest,
        ),
        events: events.into(),
        until,
        incident: culprit.digest().into(),
        incident_trial: incident.digest()?,
        holdout_trial: good.digest()?,
    })
}

fn check(approved: &Approved, trust: &Trust) -> Result<()> {
    let case = &approved.case;
    ensure!(
        case.tenant == "local"
            && !case.events.is_empty()
            && case.events.len() <= 32
            && case.events.iter().all(|n| *n > 0),
        "invalid rule scope or events"
    );
    for value in [
        &case.context,
        &case.incident,
        &case.incident_trial,
        &case.holdout_trial,
    ] {
        ensure!(
            value.len() == 64 && hex::decode(value)?.len() == 32,
            "invalid rule digest"
        );
    }
    let bytes = serde_json::to_vec(case)?;
    ensure!(
        trust.validator != trust.approver,
        "approval requires separation of duties"
    );
    for (key, sig) in [
        (&trust.validator, &approved.validator_signature),
        (&trust.approver, &approved.approver_signature),
    ] {
        UnparsedPublicKey::new(&ED25519, hex::decode(key)?)
            .verify(&bytes, &hex::decode(sig)?)
            .map_err(|_| anyhow::anyhow!("invalid independent regression signature"))?;
    }
    Ok(())
}

fn trust(state: &Path) -> Result<Trust> {
    Ok(serde_json::from_slice(
        &fs::read(state.join("regression-trust.json"))
            .context("provision independent public keys before importing rules")?,
    )?)
}

pub(crate) fn verify_release(
    state: &Path,
    bytes: &[u8],
    validator: &[u8],
    approver: &[u8],
) -> Result<[String; 2]> {
    let keys = trust(state)?;
    ensure!(
        keys.validator != keys.approver,
        "independent approval is required"
    );
    for (key, sig) in [(&keys.validator, validator), (&keys.approver, approver)] {
        UnparsedPublicKey::new(&ED25519, hex::decode(key)?)
            .verify(bytes, sig)
            .map_err(|_| anyhow::anyhow!("invalid signature for approved release"))?;
    }
    Ok([keys.validator, keys.approver])
}

pub fn import(
    catalog: &Catalog,
    bytes: &[u8],
    validator: &[u8],
    approver: &[u8],
) -> Result<String> {
    let _guard = crate::catalog::policy_guard(&catalog.state, true)?;
    ensure!(
        bytes.len() <= 8192 && validator.len() == 64 && approver.len() == 64,
        "invalid case or signature size"
    );
    let case: Regression = serde_json::from_slice(bytes)?;
    ensure!(
        serde_json::to_vec(&case)? == bytes,
        "case must be the canonical proposal bytes"
    );
    ensure!(case.until > now()?, "regression has expired");
    let approved = Approved {
        case,
        validator_signature: hex::encode(validator),
        approver_signature: hex::encode(approver),
    };
    check(&approved, &trust(&catalog.state)?)?;
    catalog.record("regression", &approved.case.incident, &approved)
}

pub fn active(catalog: &Catalog, expected_context: &str) -> Result<Vec<(String, Regression)>> {
    let cases: Vec<(String, Approved)> = catalog.records("regression")?;
    if cases.is_empty() {
        return Ok(Vec::new());
    }
    let keys = trust(&catalog.state)?;
    let time = now()?;
    let mut active = Vec::new();
    for (id, approved) in cases {
        check(&approved, &keys)?;
        if approved.case.until > time && approved.case.context == expected_context {
            active.push((id, approved.case));
        }
    }
    ensure!(
        active.len() <= 32,
        "too many active cases for a bounded trial"
    );
    Ok(active)
}
