use super::{
    custody::get_permit,
    delivery::{check_envelope, local_receipt, match_receipt},
    storage::*,
    *,
};
use anyhow::Context;
use rusqlite::{Connection, OptionalExtension};

impl Ledger {
    /// Opens exactly the named published effect. A private-stage receipt cannot authorize a read.
    pub fn reserve_consume(
        &self,
        op: &str,
        digest: &str,
        target: &str,
        upstream_effect_id: &str,
        expected_review_evidence_digest: &str,
    ) -> Result<Permit> {
        check_id(upstream_effect_id)?;
        check_digest(expected_review_evidence_digest)?;
        self.reserve_expected(
            op,
            digest,
            Habitat::Review,
            Action::Consume,
            target,
            Some(expected_review_evidence_digest),
            Some(upstream_effect_id),
        )
    }

    pub(super) fn published_effect(
        &self,
        gateway: &Connection,
        digest: &str,
        id: &str,
    ) -> Result<PublishedEffect> {
        let mut db = self.db("preview")?;
        let rx = db.transaction()?;
        let (epoch, paused, _) = super::policy::domain_state(gateway, Habitat::Preview)?;
        ensure!(!paused, "upstream preview is paused");
        super::policy::check_gate(&rx, epoch)?;
        super::audit::local_history(&rx, Habitat::Preview)?;
        let op: Option<String> = rx
            .query_row(
                "SELECT op FROM effects WHERE action='publish' AND effect_id=?1 AND digest=?2",
                [id, digest],
                |r| r.get(0),
            )
            .optional()?;
        let op = op.context("source is not a committed public preview effect for this artifact")?;
        let receipt = local_receipt(&rx, Habitat::Preview, &op)?
            .context("published effect lacks its receiver receipt")?;
        let permit = get_permit(gateway, &op)?
            .context("published effect lacks its original authorization")?;
        let proof = PublishedEffect {
            permit: Box::new(permit),
            receipt,
        };
        verify_source(gateway, digest, &proof)?;
        Ok(proof)
    }
}

pub(super) fn verify_source(db: &Connection, digest: &str, source: &PublishedEffect) -> Result<()> {
    let p = &source.permit;
    let r = &source.receipt;
    check_envelope(db, Habitat::Preview, p)?;
    ensure!(
        p.action == Action::Publish
            && p.digest == digest
            && p.upstream.is_none()
            && r.disposition == Disposition::Applied
            && r.effect_id.is_some(),
        "source was never published"
    );
    match_receipt(db, p, r)?;
    verify(db, "verifier", "trial", &p.attestation)?;
    ensure!(
        p.attestation.digest == digest
            && p.attestation.habitat == Habitat::Preview
            && p.attestation.trial.outcome == TrialOutcome::Verified,
        "source lacks its verified preview trial"
    );
    let full = p
        .approval
        .as_ref()
        .context("source lacks its complete public approval")?;
    verify(db, "approver", "public-approval", full)?;
    ensure!(
        full.digest == digest
            && full.habitat == Habitat::Preview
            && full.operation == p.operation
            && full.action == Action::Publish
            && full.target == p.target
            && full.revision == p.revision
            && full.trial_hash == hash(&p.attestation)?
            && r.recorded_at < full.until,
        "source publication does not match its signed release authority"
    );
    Ok(())
}
