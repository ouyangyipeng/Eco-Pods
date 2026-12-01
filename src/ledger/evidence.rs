use super::{storage::*, *};
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate, params};

impl Ledger {
    pub(crate) fn register_target(&self, habitat: Habitat, target: &str) -> Result<()> {
        check_id(target)?;
        let db = self.db(habitat.as_str())?;
        ensure!(
            graph_policy(&db)?.is_none(),
            "workflow targets are fixed by enrollment"
        );
        db.execute("INSERT OR IGNORE INTO targets VALUES(?1)", [target])?;
        Ok(())
    }

    /// Called by the trusted build intake using its source revision, independently of dispatch order.
    pub(crate) fn set_preview_head(&self, target: &str, digest: &str, revision: u64) -> Result<()> {
        check_number(revision)?;
        self.require_artifact(digest)?;
        let mut db = self.db("preview")?;
        let tx = db.transaction_with_behavior(Immediate)?;
        ensure!(
            graph_policy(&tx)?.is_none(),
            "workflow habitats do not accept preview heads"
        );
        target_exists(&tx, target)?;
        if let Some((previous, previous_digest)) = head(&tx, target)? {
            ensure!(
                revision > previous || (revision == previous && previous_digest == digest),
                "preview build head is monotone and cannot be rebound"
            );
        }
        tx.execute(
            "INSERT OR IGNORE INTO heads VALUES(?1,?2,?3)",
            params![target, revision, digest],
        )?;
        Ok(tx.commit()?)
    }

    /// A control-plane entry point. The CLI invokes it only after running its own trusted trial.
    pub(crate) fn record_trial(
        &self,
        digest: &str,
        habitat: Habitat,
        trial: &TrialRecord,
    ) -> Result<()> {
        self.require_artifact(digest)?;
        check_number(trial.version)?;
        check_digest(&trial.context_digest)?;
        check_digest(&trial.evidence_digest)?;
        let mut db = self.db(habitat.as_str())?;
        let tx = db.transaction_with_behavior(Immediate)?;
        if let Some(graph) = graph_policy(&tx)? {
            ensure!(
                trial.context_digest == graph.contract,
                "trial references a different workflow contract"
            );
        }
        if let Some(last) = latest_trial(&tx, digest, habitat)? {
            if last.trial == *trial {
                return Ok(());
            }
            ensure!(
                trial.version > last.trial.version,
                "trial version cannot be rolled back or rebound"
            );
        }
        let body = Attestation {
            digest: digest.into(),
            habitat,
            trial: trial.clone(),
        };
        let signed = self.sign("verifier", "trial", body, &tx)?;
        tx.execute(
            "INSERT INTO trials VALUES(?1,?2,?3)",
            params![digest, trial.version, json(&signed)?],
        )?;
        Ok(tx.commit()?)
    }

    /// Owned by the independent approval controller. The caller supplies a digest of its own
    /// evidence, after validating it. No candidate request or receiver API invokes this method.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn approve_public_at(
        &self,
        digest: &str,
        habitat: Habitat,
        target: &str,
        trial_version: u64,
        independent_evidence_digest: &str,
        expected_revision: u64,
        operation: &str,
        until: u64,
    ) -> Result<()> {
        ensure!(
            habitat == Habitat::Preview,
            "public approval is only delegated to preview"
        );
        check_digest(independent_evidence_digest)?;
        check_id(operation)?;
        unexpired(until)?;
        let mut db = self.db(habitat.as_str())?;
        let tx = db.transaction_with_behavior(Immediate)?;
        ensure!(
            graph_policy(&tx)?.is_none(),
            "workflow deliveries cannot grant public approval"
        );
        let trial = passing_trial(&tx, digest, habitat)?;
        ensure!(
            trial.trial.evidence_digest != independent_evidence_digest,
            "publication needs independent evidence additional to the habitat trial"
        );
        ensure!(
            trial.trial.version == trial_version,
            "approval references stale trial"
        );
        target_exists(&tx, target)?;
        let revision = revision_for(&tx, habitat, target, digest)?;
        ensure!(
            revision == expected_revision,
            "independent approval references a stale build revision"
        );
        let body = Approval {
            operation: operation.into(),
            until,
            digest: digest.into(),
            habitat,
            target: target.into(),
            action: Action::Publish,
            trial_hash: hash(&trial)?,
            independent_evidence_digest: independent_evidence_digest.into(),
            revision,
        };
        if let Some(existing) = approval(&tx, &trial, target, revision, operation)? {
            ensure!(existing.body == body, "existing approval cannot be rebound");
            return Ok(());
        }
        let signed = self.sign("approver", "public-approval", body, &tx)?;
        tx.execute(
            "INSERT INTO approvals VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                digest,
                target,
                trial_version,
                revision,
                operation,
                json(&signed)?
            ],
        )?;
        Ok(tx.commit()?)
    }

    pub fn trial(&self, digest: &str, habitat: Habitat) -> Result<Option<Signed<Attestation>>> {
        latest_trial(&self.db(habitat.as_str())?, digest, habitat)
    }
}

pub(super) fn latest_trial(
    db: &Connection,
    digest: &str,
    habitat: Habitat,
) -> Result<Option<Signed<Attestation>>> {
    let row: Option<(u64, String)> = db
        .query_row(
            "SELECT version,record FROM trials WHERE digest=?1 ORDER BY version DESC LIMIT 1",
            [digest],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(version, text)| {
        let record: Signed<Attestation> = parse(&text)?;
        verify(db, "verifier", "trial", &record)?;
        ensure!(
            record.digest == digest && record.habitat == habitat && record.trial.version == version,
            "trial storage binding mismatch"
        );
        Ok(record)
    })
    .transpose()
}

pub(super) fn passing_trial(
    db: &Connection,
    digest: &str,
    habitat: Habitat,
) -> Result<Signed<Attestation>> {
    let trial = latest_trial(db, digest, habitat)?
        .context("no trusted trial for this digest and habitat")?;
    ensure!(
        trial.trial.outcome == TrialOutcome::Verified,
        "habitat trial has no real passing evidence"
    );
    Ok(trial)
}

pub(super) fn approval(
    db: &Connection,
    trial: &Signed<Attestation>,
    target: &str,
    revision: u64,
    operation: &str,
) -> Result<Option<Signed<Approval>>> {
    let raw: Option<String> = db.query_row("SELECT record FROM approvals WHERE digest=?1 AND target=?2 AND version=?3 AND revision=?4 AND op=?5",
        params![trial.digest,target,trial.trial.version,revision,operation],|r|r.get(0)).optional()?;
    raw.map(|text| {
        let record: Signed<Approval> = parse(&text)?;
        verify(db, "approver", "public-approval", &record)?;
        ensure!(
            record.operation == operation
                && record.digest == trial.digest
                && record.habitat == trial.habitat
                && record.target == target
                && record.action == Action::Publish
                && record.trial_hash == hash(trial)?
                && record.revision == revision,
            "independent public approval binding mismatch"
        );
        Ok(record)
    })
    .transpose()
}

pub(super) fn unexpired(until: u64) -> Result<()> {
    ensure!(now()? < until, "public approval expired");
    Ok(())
}

pub(super) fn now() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs())
}

pub(super) fn target_exists(db: &Connection, target: &str) -> Result<()> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM targets WHERE target=?1)",
        [target],
        |r| r.get(0),
    )?;
    ensure!(exists, "target is outside the registered delegation");
    Ok(())
}

fn head(db: &Connection, target: &str) -> Result<Option<(u64, String)>> {
    Ok(db
        .query_row(
            "SELECT revision,digest FROM heads WHERE target=?1 ORDER BY revision DESC LIMIT 1",
            [target],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

pub(super) fn revision_for(
    db: &Connection,
    habitat: Habitat,
    target: &str,
    digest: &str,
) -> Result<u64> {
    if habitat == Habitat::Review {
        return Ok(0);
    }
    let (revision, current) =
        head(db, target)?.context("preview target has no trusted build head")?;
    if current != digest {
        bail!("artifact is not the current trusted preview build");
    }
    Ok(revision)
}
