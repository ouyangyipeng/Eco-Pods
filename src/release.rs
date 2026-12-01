use crate::{
    catalog::{Catalog, hash},
    domain::Habitat,
    ledger::{Action, Ledger, Receipt},
    memory, transport,
    workflow::{latest_for, target},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    purpose: String,
    tenant: String,
    artifact: String,
    operation: String,
    habitat: Habitat,
    target: String,
    revision: u64,
    trial_id: String,
    trial_version: u64,
    context: String,
    verified_intake_root: Option<String>,
    until: u64,
}

#[derive(Serialize, Deserialize)]
pub struct ApprovalEvidence {
    request: Release,
    canonical_request: String,
    public_keys: [String; 2],
    signatures: [String; 2],
}

pub fn verify_history(
    catalog: &Catalog,
    permit: &crate::ledger::Permit,
    receipt: Option<&Receipt>,
) -> Result<()> {
    let approval = permit
        .approval
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("publish lacks signed approval"))?;
    let proof: ApprovalEvidence =
        catalog.get(&approval.independent_evidence_digest, "release-approval")?;
    let bytes = serde_json::to_vec(&proof.request)?;
    ensure!(
        bytes == proof.canonical_request.as_bytes(),
        "external approval payload is inconsistent"
    );
    let keys = memory::verify_release(
        &catalog.state,
        &bytes,
        &hex::decode(&proof.signatures[0])?,
        &hex::decode(&proof.signatures[1])?,
    )?;
    let r = &proof.request;
    ensure!(
        keys == proof.public_keys
            && r.purpose == "ecopods.preview.publish.v1"
            && r.habitat == permit.habitat
            && r.tenant == permit.tenant
            && r.operation == permit.operation
            && r.target == permit.target
            && r.artifact == permit.digest
            && r.revision == permit.revision
            && r.trial_id == permit.attestation.trial.evidence_digest
            && r.trial_version == permit.attestation.trial.version
            && r.context == permit.attestation.trial.context_digest
            && r.until == approval.until,
        "external approval does not bind this permit"
    );
    if let Some(rp) = receipt
        && rp.disposition == crate::ledger::Disposition::Applied
    {
        ensure!(
            rp.recorded_at < r.until,
            "publication occurred after expiry"
        );
    }
    Ok(())
}

pub fn request(
    catalog: &Catalog,
    ledger: &Ledger,
    digest: &str,
    op: &str,
    revision: u64,
    until: u64,
) -> Result<Release> {
    ensure!(
        until > memory::now()? && revision > 0,
        "invalid release expiry or source revision"
    );
    let site = Habitat::Preview;
    let (id, evaluation) = latest_for(catalog, digest, site)?;
    evaluation.current(catalog, site)?;
    ensure!(
        evaluation.qualifies(site),
        "candidate is not eligible in preview"
    );
    let (_, version) = catalog.current_evidence(digest, site)?;
    // A valid release in one habitat does not require the other habitat to adopt it.
    // A source may be closed additionally only when both current contracts passed.
    let all_checked = Habitat::ALL.iter().all(|&h| {
        latest_for(catalog, digest, h)
            .is_ok_and(|(_, e)| e.qualifies(h) && e.current(catalog, h).is_ok())
    });
    let verified_intake_root = if all_checked {
        ledger
            .snapshot()?
            .roots
            .into_iter()
            .find(|r| r.digest == digest)
            .map(|r| r.id)
    } else {
        None
    };
    Ok(Release {
        purpose: "ecopods.preview.publish.v1".into(),
        tenant: "local".into(),
        artifact: digest.into(),
        operation: op.into(),
        habitat: site,
        target: target(&site).into(),
        revision,
        trial_id: id,
        trial_version: version,
        context: evaluation.context(),
        verified_intake_root,
        until,
    })
}

pub fn publish(
    catalog: &Catalog,
    ledger: &Ledger,
    bytes: &[u8],
    qa: &[u8],
    approver: &[u8],
) -> Result<Receipt> {
    let req: Release = serde_json::from_slice(bytes)?;
    let expected = request(
        catalog,
        ledger,
        &req.artifact,
        &req.operation,
        req.revision,
        req.until,
    )?;
    ensure!(
        serde_json::to_vec(&expected)? == bytes,
        "release does not match the current exact operation"
    );
    let keys = memory::verify_release(&catalog.state, bytes, qa, approver)?;
    let evidence_id = catalog.record(
        "release-approval",
        &req.artifact,
        &ApprovalEvidence {
            request: expected,
            canonical_request: std::str::from_utf8(bytes)?.into(),
            public_keys: keys,
            signatures: [hex::encode(qa), hex::encode(approver)],
        },
    )?;
    ledger.approve_public_at(
        &req.artifact,
        req.habitat,
        &req.target,
        req.trial_version,
        &evidence_id,
        req.revision,
        &req.operation,
        req.until,
    )?;
    let permit = ledger.reserve_checked(
        &req.operation,
        &req.artifact,
        req.habitat,
        Action::Publish,
        &req.target,
        &req.trial_id,
    )?;
    ensure!(
        permit.revision == req.revision,
        "receiver head differs from approved source generation"
    );
    let receipt = transport::deliver(catalog, &permit)?;
    ledger.settle(&receipt)?;
    ensure!(
        receipt.disposition == crate::ledger::Disposition::Applied,
        "receiver fenced this release without effect"
    );
    if let Some(id) = &req.verified_intake_root {
        ledger.resolve_root(id, req.habitat, &req.target, &req.operation)?;
    }
    catalog.log(
        &format!("receipt-{}", req.operation),
        &req.artifact,
        Some(req.habitat),
        Some(&req.operation),
        "receipt",
        &hash(&serde_json::to_vec(&receipt)?),
    )?;
    Ok(receipt)
}
