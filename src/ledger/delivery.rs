use super::{custody::get_permit, evidence::*, storage::*, *};
use anyhow::{Context, bail};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior::Immediate, params,
};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read};

impl Ledger {
    /// Runs with the recipient database, pinned public keys and this recipient's signing key.
    /// All effects are registrations of the content digest of the bytes actually read here.
    pub(crate) fn receive_at(
        &self,
        habitat: Habitat,
        permit: &Permit,
        artifact: &Path,
    ) -> Result<Receipt> {
        ensure!(
            permit.action != Action::Deliver,
            "workflow delivery requires the verified export bytes"
        );
        let mut db = self.db(habitat.as_str())?;
        check_envelope(&db, habitat, permit)?;
        let tx = checked_local_transaction(&mut db, habitat)?;
        if let Some(prior) = for_permit(&tx, habitat, permit)? {
            return Ok(prior);
        }
        super::policy::check_gate(&tx, permit.epoch)?;
        check_evidence(&tx, permit)?;
        ensure!(
            hash_artifact(artifact)? == permit.digest,
            "immutable artifact content does not match permit"
        );
        let receipt = self.write_result(&tx, permit, Disposition::Applied)?;
        tx.commit()?;
        Ok(receipt)
    }

    pub fn receipt(&self, habitat: Habitat, op: &str) -> Result<Option<Receipt>> {
        let mut db = self.reader(habitat.as_str())?;
        let tx = db.transaction()?;
        local_receipt(&tx, habitat, op)
    }

    /// Seals an unexecuted request against any later delivery before issuing a negative receipt.
    /// A racing successful delivery wins and its positive receipt is returned unchanged.
    pub fn fence(&self, op: &str) -> Result<Receipt> {
        let permit = self.lookup(op)?.context("unknown operation")?;
        let mut db = self.db(permit.habitat.as_str())?;
        check_envelope(&db, permit.habitat, &permit)?;
        let tx = checked_local_transaction(&mut db, permit.habitat)?;
        if let Some(prior) = for_permit(&tx, permit.habitat, &permit)? {
            return Ok(prior);
        }
        let receipt = self.write_result(&tx, &permit, Disposition::Fenced)?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(super) fn write_result(
        &self,
        db: &Connection,
        p: &Permit,
        disposition: Disposition,
    ) -> Result<Receipt> {
        let last: Option<(u64, String)> = db
            .query_row(
                "SELECT seq,record FROM receipts ORDER BY seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (sequence, previous_hash) = match last {
            Some((seq, text)) => {
                let previous: Receipt = parse(&text)?;
                verify(db, p.habitat.as_str(), "receipt", &previous)?;
                ensure!(seq == previous.sequence, "receipt sequence mismatch");
                (
                    seq.checked_add(1).context("receipt sequence overflow")?,
                    Some(hash(&previous)?),
                )
            }
            None => (1, None),
        };
        let effect_id =
            (disposition == Disposition::Applied).then(|| format!("{}/{}", p.habitat, sequence));
        let (epoch, _) = super::policy::receiver_state(db)?;
        let recorded_at = now()?;
        if disposition == Disposition::Applied
            && let Some(full) = &p.approval
        {
            ensure!(
                recorded_at < full.until,
                "public approval expired before registration"
            );
        }
        let body = ReceiptBody {
            operation: p.operation.clone(),
            habitat: p.habitat,
            digest: p.digest.clone(),
            action: p.action,
            target: p.target.clone(),
            revision: p.revision,
            epoch,
            recorded_at,
            permit_hash: hash(p)?,
            sequence,
            previous_hash,
            disposition,
            effect_id,
            source_effect_id: p.source_effect().map(str::to_owned),
        };
        let receipt = self.sign(p.habitat.as_str(), "receipt", body, db)?;
        db.execute(
            "INSERT INTO receipts VALUES(?1,?2,?3)",
            params![sequence, p.operation, json(&receipt)?],
        )?;
        if let Some(id) = &receipt.effect_id {
            db.execute(
                "INSERT INTO effects VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    sequence,
                    p.operation,
                    p.digest,
                    p.action.as_str(),
                    p.target,
                    p.revision,
                    id,
                    receipt.source_effect_id,
                ],
            )?;
        }
        Ok(receipt)
    }

    pub fn settle(&self, receipt: &Receipt) -> Result<()> {
        let mut db = self.db("gateway")?;
        let gw = db.transaction_with_behavior(Immediate)?;
        let permit = get_permit(&gw, &receipt.operation)?
            .context("receipt does not name a reserved operation")?;
        match_receipt(&gw, &permit, receipt)?;
        let (state, prior): (String, Option<String>) = gw.query_row(
            "SELECT state,settlement FROM operations WHERE op=?1",
            [&receipt.operation],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if let Some(text) = prior {
            ensure!(
                parse::<Receipt>(&text)? == *receipt,
                "conflicting terminal receiver receipts"
            );
            return Ok(());
        }
        ensure!(
            state == "reserved",
            "operation is outside settlement custody"
        );
        let state = match receipt.disposition {
            Disposition::Applied => "spent",
            Disposition::Fenced => "fenced",
        };
        gw.execute(
            "UPDATE operations SET state=?2,settlement=?3 WHERE op=?1",
            params![receipt.operation, state, json(receipt)?],
        )?;
        Ok(gw.commit()?)
    }

    /// An absent fact is an unresolved reservation. Only a recipient signature settles it.
    pub fn reconcile(&self, op: &str) -> Result<Option<Receipt>> {
        let permit = self.lookup(op)?.context("unknown operation")?;
        if permit.action == Action::Shadow {
            return Ok(None);
        }
        let receipt = self.receipt(permit.habitat, &permit.operation)?;
        if let Some(ref receipt) = receipt {
            self.settle(receipt)?;
        }
        Ok(receipt)
    }
}

pub(super) fn checked_local_transaction(
    db: &mut Connection,
    habitat: Habitat,
) -> Result<Transaction<'_>> {
    let tx = db.transaction_with_behavior(Immediate)?;
    if let Err(discrepancy) = super::audit::local_history(&tx, habitat) {
        let (epoch, stopped) = super::policy::receiver_state(&tx)?;
        if !stopped {
            let next = epoch.checked_add(1).context("policy epoch overflow")?;
            super::policy::install_barrier(&tx, next, true)?;
            tx.commit()?;
        }
        return Err(discrepancy).context("receiver has quarantined inconsistent custody");
    }
    Ok(tx)
}

pub(super) fn hash_artifact(path: &Path) -> Result<String> {
    ensure!(
        std::fs::symlink_metadata(path)?.is_file(),
        "expected immutable regular artifact"
    );
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut chunk = [0; 32 * 1024];
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        digest.update(&chunk[..n]);
    }
    Ok(hex::encode(digest.finalize()))
}

pub(super) fn check_envelope(db: &Connection, habitat: Habitat, p: &Permit) -> Result<()> {
    verify(db, "gateway", "permit", p)?;
    ensure!(
        p.tenant == TENANT && p.principal == PRINCIPAL && p.habitat == habitat,
        "permit identity, version or receiver mismatch"
    );
    if let Some(graph) = graph_policy(db)? {
        let route = p
            .delivery
            .as_ref()
            .context("missing workflow delivery proof")?;
        ensure!(
            p.protocol == 2
                && p.action == Action::Deliver
                && p.target == habitat.as_str()
                && p.upstream.is_none()
                && p.approval.is_none()
                && p.revision == 0
                && p.attestation.habitat == habitat
                && p.attestation.digest == p.digest
                && p.attestation.trial.context_digest == graph.contract
                && p.attestation.trial.outcome == TrialOutcome::Verified,
            "permit is outside this receiver's workflow delegation"
        );
        verify(db, "verifier", "trial", &p.attestation)?;
        return super::graph::verify_route(db, &graph, habitat, &p.digest, route);
    }
    ensure!(
        p.protocol == 1
            && p.delivery.is_none()
            && p.action != Action::Deliver
            && Habitat::ALL.contains(&habitat),
        "permit is outside the original habitat delegation"
    );
    ensure!(
        p.action != Action::Shadow,
        "shadow decisions cannot produce receiver facts"
    );
    ensure!(
        p.action != Action::Publish || habitat == Habitat::Preview,
        "public registration is only delegated to preview"
    );
    ensure!(
        (p.action == Action::Consume) == p.upstream.is_some()
            && (p.action != Action::Consume || habitat == Habitat::Review),
        "receipt consumption is only delegated to registered review subscribers"
    );
    Ok(())
}

pub(super) fn check_evidence(db: &Connection, p: &Permit) -> Result<()> {
    target_exists(db, &p.target)?;
    let current = passing_trial(db, &p.digest, p.habitat)?;
    ensure!(
        current == p.attestation,
        "permit has stale or mismatched habitat evidence"
    );
    if p.action == Action::Deliver {
        return Ok(());
    }
    if let Some(upstream) = &p.upstream {
        super::consume::verify_source(db, &p.digest, upstream)?;
        ensure!(
            p.revision == upstream.receipt.sequence,
            "subscriber source sequence mismatch"
        );
    } else {
        ensure!(
            p.revision == revision_for(db, p.habitat, &p.target, &p.digest)?,
            "stale preview revision"
        );
    }
    if p.action == Action::Publish {
        let full = approval(db, &current, &p.target, p.revision, &p.operation)?
            .context("missing public approval at recipient")?;
        unexpired(full.until)?;
        ensure!(
            p.approval.as_ref() == Some(&full),
            "permit has stale or mismatched approval"
        );
        require_stage(db, p.habitat, &p.digest, &p.target, p.revision)?;
    } else {
        ensure!(p.approval.is_none(), "unexpected approval on private stage");
    }
    Ok(())
}

pub(super) fn require_stage(
    db: &Connection,
    habitat: Habitat,
    digest: &str,
    target: &str,
    revision: u64,
) -> Result<()> {
    ensure!(
        habitat == Habitat::Preview,
        "public registration is only delegated to preview"
    );
    let op:Option<String>=db.query_row("SELECT op FROM effects WHERE action='stage' AND target=?1 AND digest=?2 AND revision=?3",
        params![target,digest,revision],|r|r.get(0)).optional()?;
    let op = op.context("current preview build has no committed private stage")?;
    let receipt =
        local_receipt(db, habitat, &op)?.context("stage effect lacks its recipient receipt")?;
    ensure!(
        receipt.disposition == Disposition::Applied
            && receipt.action == Action::Stage
            && receipt.digest == digest
            && receipt.target == target
            && receipt.revision == revision,
        "stage fact mismatch"
    );
    Ok(())
}

pub(super) fn local_receipt(db: &Connection, h: Habitat, op: &str) -> Result<Option<Receipt>> {
    Ok(local_fact(db, h, op)?.0)
}

pub(super) fn local_fact(
    db: &Connection,
    h: Habitat,
    op: &str,
) -> Result<(Option<Receipt>, Option<ReceivedExport>)> {
    let raw: Option<(u64, String)> = db
        .query_row("SELECT seq,record FROM receipts WHERE op=?1", [op], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    let receipt = raw
        .map(|(seq, text)| -> Result<Receipt> {
            let receipt: Receipt = parse(&text)?;
            verify(db, h.as_str(), "receipt", &receipt)?;
            ensure!(
                receipt.sequence == seq && receipt.operation == op && receipt.habitat == h,
                "stored receipt binding mismatch"
            );
            Ok(receipt)
        })
        .transpose()?;
    type BusinessFact = (u64, String, String, String, u64, String, Option<String>);
    let fact: Option<BusinessFact> = db
        .query_row(
            "SELECT seq,digest,action,target,revision,effect_id,source_effect_id FROM effects WHERE op=?1",
            [op],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;
    match (&receipt, fact) {
        (None, None) => {}
        (Some(r), None) if r.disposition == Disposition::Fenced && r.effect_id.is_none() => {}
        (Some(r), Some((seq, digest, action, target, revision, id, source)))
            if r.disposition == Disposition::Applied
                && r.sequence == seq
                && r.digest == digest
                && r.action.as_str() == action
                && r.target == target
                && r.revision == revision
                && r.source_effect_id == source
                && r.effect_id.as_ref() == Some(&id) => {}
        _ => bail!("signed receiver receipt disagrees with its business effect"),
    }
    let export = receipt
        .as_ref()
        .filter(|r| r.action == Action::Deliver && r.disposition == Disposition::Applied)
        .map(|r| super::graph::stored_export(db, r))
        .transpose()?;
    Ok((receipt, export))
}

pub(super) fn for_permit(db: &Connection, h: Habitat, p: &Permit) -> Result<Option<Receipt>> {
    let result = local_receipt(db, h, &p.operation)?;
    if let Some(ref receipt) = result {
        match_receipt(db, p, receipt)?;
    }
    Ok(result)
}

pub(super) fn match_receipt(db: &Connection, p: &Permit, r: &Receipt) -> Result<()> {
    verify(db, p.habitat.as_str(), "receipt", r)?;
    ensure!(
        p.action != Action::Shadow
            && r.operation == p.operation
            && r.habitat == p.habitat
            && r.digest == p.digest
            && r.action == p.action
            && r.target == p.target
            && r.revision == p.revision
            && r.source_effect_id.as_deref() == p.source_effect()
            && r.permit_hash == hash(p)?,
        "receipt does not match its exact authorized operation"
    );
    match r.disposition {
        Disposition::Applied => ensure!(
            r.epoch == p.epoch
                && r.effect_id == Some(format!("{}/{}", r.habitat, r.sequence))
                && p.approval
                    .as_ref()
                    .is_none_or(|full| r.recorded_at < full.until),
            "invalid applied-effect receipt"
        ),
        Disposition::Fenced => ensure!(r.effect_id.is_none(), "invalid no-effect receipt"),
    }
    Ok(())
}
