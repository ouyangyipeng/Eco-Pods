use super::{evidence::*, storage::*, *};
use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate, params};
use std::collections::BTreeSet;

impl Ledger {
    /// The trusted intake binds these identities once. Aliases cannot create another budget.
    pub(crate) fn register_root(&self, root: &str, digest: &str, budget: u32) -> Result<()> {
        check_id(root)?;
        check_digest(digest)?;
        let mut gw = self.db("gateway")?;
        let tx = gw.transaction_with_behavior(Immediate)?;
        let prior: Option<(String, u32)> = tx
            .query_row("SELECT digest,budget FROM roots WHERE id=?1", [root], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if let Some((old_digest, old_budget)) = prior {
            ensure!(
                old_digest == digest && old_budget == budget,
                "source enrollment cannot be rebound"
            );
            verified_root(&tx, root)?;
            ensure!(
                lineage(&tx, digest)? == [root],
                "source lineage differs from enrollment"
            );
            return Ok(());
        }
        ensure!(
            !known(&tx, digest)?,
            "existing artifact already has immutable source lineage"
        );
        self.write_origin(&tx, digest, vec![], vec![root.into()])?;
        let enrollment = self.sign("gateway", "source-enrollment", (root, digest, budget), &tx)?;
        tx.execute(
            "INSERT INTO roots VALUES(?1,?2,?3,?4,NULL)",
            params![root, digest, budget, json(&enrollment)?],
        )?;
        tx.execute("INSERT INTO lineage VALUES(?1,?2)", params![digest, root])?;
        Ok(tx.commit()?)
    }

    pub(crate) fn derive(&self, digest: &str, parents: &[String]) -> Result<()> {
        check_digest(digest)?;
        ensure!(
            !parents.is_empty(),
            "derived output needs trusted input provenance"
        );
        let mut db = self.db("gateway")?;
        let tx = db.transaction_with_behavior(Immediate)?;
        let inputs: BTreeSet<_> = parents.iter().cloned().collect();
        let mut roots = BTreeSet::new();
        for parent in &inputs {
            roots.extend(lineage(&tx, parent)?);
        }
        let parents: Vec<_> = inputs.into_iter().collect();
        if known(&tx, digest)? {
            let current: BTreeSet<_> = lineage(&tx, digest)?.into_iter().collect();
            ensure!(
                current == roots && origin(&tx, digest)?.parents == parents,
                "existing artifact has different immutable lineage"
            );
            return Ok(());
        }
        self.write_origin(&tx, digest, parents, roots.iter().cloned().collect())?;
        for root in roots {
            tx.execute("INSERT INTO lineage VALUES(?1,?2)", params![digest, root])?;
        }
        Ok(tx.commit()?)
    }

    fn write_origin(
        &self,
        db: &Connection,
        digest: &str,
        parents: Vec<String>,
        roots: Vec<String>,
    ) -> Result<()> {
        let signed = self.sign(
            "gateway",
            "artifact-origin",
            ArtifactOrigin {
                digest: digest.into(),
                parents,
                roots,
            },
            db,
        )?;
        db.execute(
            "INSERT INTO artifacts VALUES(?1,?2)",
            params![digest, json(&signed)?],
        )?;
        Ok(())
    }

    pub(super) fn require_artifact(&self, digest: &str) -> Result<()> {
        check_digest(digest)?;
        lineage(&self.db("gateway")?, digest)?;
        Ok(())
    }

    /// A source closes only after both habitats independently pass and the designated public
    /// target has explicit complete evidence. Old reservations and spent history stay in custody.
    pub(crate) fn resolve_root(
        &self,
        root: &str,
        habitat: Habitat,
        target: &str,
        operation: &str,
    ) -> Result<()> {
        let mut db = self.db("gateway")?;
        let gw = db.transaction_with_behavior(Immediate)?;
        ensure!(
            graph_policy(&gw)?.is_none(),
            "workflow deliveries cannot close a source"
        );
        if verified_root(&gw, root)?.1 {
            return Ok(());
        }
        let digest: String =
            gw.query_row("SELECT digest FROM roots WHERE id=?1", [root], |r| r.get(0))?;
        let mut review = self.db("review")?;
        let mut preview = self.db("preview")?;
        let review = review.transaction_with_behavior(Immediate)?;
        let preview = preview.transaction_with_behavior(Immediate)?;
        let review_trial = passing_trial(&review, &digest, Habitat::Review)?;
        let preview_trial = passing_trial(&preview, &digest, Habitat::Preview)?;
        let (receiver, trial) = match habitat {
            Habitat::Review => (&review, &review_trial),
            Habitat::Preview => (&preview, &preview_trial),
            _ => anyhow::bail!("unknown legacy release habitat"),
        };
        let revision = revision_for(receiver, habitat, target, &digest)?;
        let full = approval(receiver, trial, target, revision, operation)?
            .context("source closure requires independent full evidence")?;
        let permit = get_permit(&gw, operation)?
            .context("source closure requires its applied publication")?;
        ensure!(
            permit.action == Action::Publish
                && permit.digest == digest
                && permit.habitat == habitat
                && permit.target == target
                && permit.approval.as_ref() == Some(&full),
            "publication does not authorize this source closure"
        );
        let receipt = super::delivery::local_receipt(receiver, habitat, operation)?
            .context("source closure requires its recipient publication receipt")?;
        super::delivery::match_receipt(&gw, &permit, &receipt)?;
        ensure!(
            receipt.disposition == Disposition::Applied,
            "source closure requires an applied publication"
        );
        let proof = self.sign(
            "approver",
            "source-closure",
            (root, &digest, &review_trial, &preview_trial, &full),
            &gw,
        )?;
        gw.execute(
            "UPDATE roots SET closing_proof=?2 WHERE id=?1",
            params![root, json(&proof)?],
        )?;
        Ok(gw.commit()?)
    }

    pub fn reserve(
        &self,
        op: &str,
        digest: &str,
        habitat: Habitat,
        action: Action,
        target: &str,
    ) -> Result<Permit> {
        ensure!(
            action != Action::Deliver,
            "use the workflow delivery reservation with its evidence"
        );
        self.reserve_expected(op, digest, habitat, action, target, None, None)
    }

    pub fn reserve_checked(
        &self,
        op: &str,
        digest: &str,
        habitat: Habitat,
        action: Action,
        target: &str,
        expected_evidence_digest: &str,
    ) -> Result<Permit> {
        ensure!(
            action != Action::Deliver,
            "use the workflow delivery reservation with its evidence"
        );
        check_digest(expected_evidence_digest)?;
        self.reserve_expected(
            op,
            digest,
            habitat,
            action,
            target,
            Some(expected_evidence_digest),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn reserve_expected(
        &self,
        op: &str,
        digest: &str,
        habitat: Habitat,
        action: Action,
        target: &str,
        expected: Option<&str>,
        upstream_id: Option<&str>,
    ) -> Result<Permit> {
        check_id(op)?;
        check_id(target)?;
        check_digest(digest)?;
        let mut db = self.db("gateway")?;
        let gw = db.transaction_with_behavior(Immediate)?;
        let policy = graph_policy(&gw)?;
        ensure!(
            policy.is_some() == (action == Action::Deliver),
            "action is outside the enrolled workflow"
        );
        if let Some(graph) = &policy {
            ensure!(
                graph.routes.contains_key(&habitat)
                    && target == habitat.as_str()
                    && expected.is_some(),
                "delivery requires a registered workflow habitat and its selected evidence"
            );
        } else {
            ensure!(
                (action == Action::Consume) == upstream_id.is_some()
                    && (action != Action::Consume || habitat == Habitat::Review),
                "consumption requires an explicit published upstream effect on review"
            );
        }
        let mut receiver = self.db(habitat.as_str())?;
        let rx = receiver.transaction()?;
        if let Err(discrepancy) = super::audit::inspect(&gw, &rx, habitat) {
            drop(rx);
            drop(gw);
            self.pause(habitat, "boundary monitor detected inconsistent custody")?;
            return Err(discrepancy).context("gateway paused the inconsistent habitat");
        }
        if let Some(expected) = expected {
            let current =
                latest_trial(&rx, digest, habitat)?.context("expected trial is missing")?;
            ensure!(
                current.trial.evidence_digest == expected,
                "selected trial evidence is stale"
            );
        }
        if let Some(existing) = get_permit(&gw, op)? {
            ensure!(
                existing.digest == digest
                    && existing.habitat == habitat
                    && existing.action == action
                    && existing.target == target
                    && existing.source_effect() == upstream_id,
                "operation ID is already bound to another request"
            );
            check_expected(&existing, expected)?;
            if let Some(full) = &existing.approval {
                unexpired(full.until)?;
            }
            return Ok(existing);
        }
        let (epoch, paused, _) = super::policy::domain_state(&gw, habitat)?;
        ensure!(!paused, "gateway has paused this habitat");
        super::policy::check_gate(&rx, epoch)?;
        target_exists(&rx, target)?;
        let (delivery, upstream, revision) = match &policy {
            Some(graph) => (
                Some(self.delivery_route(&gw, graph, habitat, digest, upstream_id)?),
                None,
                0,
            ),
            None => {
                let source = upstream_id
                    .map(|id| self.published_effect(&gw, digest, id))
                    .transpose()?;
                let revision = match &source {
                    Some(proof) => proof.receipt.sequence,
                    None => revision_for(&rx, habitat, target, digest)?,
                };
                (None, source, revision)
            }
        };
        let prior: Option<String> = gw
            .query_row(
                "SELECT op FROM operations WHERE digest=?1 AND habitat=?2 AND action=?3
            AND target=?4 AND revision=?5 AND state!='fenced'",
                params![digest, habitat.as_str(), action.as_str(), target, revision],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = prior {
            ensure!(
                action != Action::Publish || id == op,
                "public approval is bound to an exact operation"
            );
            let existing = get_permit(&gw, &id)?.context("missing canonical operation")?;
            ensure!(
                existing.source_effect() == upstream_id,
                "logical operation is bound to a different upstream effect"
            );
            check_expected(&existing, expected)?;
            gw.execute("INSERT INTO aliases VALUES(?1,?2)", params![op, id])?;
            gw.commit()?;
            return Ok(existing);
        }
        let mut body = self.proposal(
            &gw, &rx, op, digest, habitat, action, target, epoch, revision, upstream, delivery,
        )?;
        // A fully approved public operation is authorized for its exact target and revision.
        // It neither consumes an early-effect credit nor releases one for a different operation.
        if !matches!(action, Action::Shadow | Action::Publish) {
            body.charged_roots = available_roots(&gw, &body.roots)?;
        }
        let permit = self.sign("gateway", "permit", body, &gw)?;
        let state = if action == Action::Shadow {
            "shadow"
        } else {
            "reserved"
        };
        gw.execute(
            "INSERT INTO operations VALUES(?1,?2,?3,?4,?5,?6,?7,?8,NULL)",
            params![
                op,
                digest,
                habitat.as_str(),
                action.as_str(),
                target,
                revision,
                state,
                json(&permit)?
            ],
        )?;
        gw.execute("INSERT INTO aliases VALUES(?1,?1)", [op])?;
        for root in &permit.charged_roots {
            gw.execute("INSERT INTO charges VALUES(?1,?2)", params![op, root])?;
        }
        gw.commit()?;
        Ok(permit)
    }

    #[allow(clippy::too_many_arguments)]
    fn proposal(
        &self,
        gw: &Connection,
        rx: &Connection,
        op: &str,
        digest: &str,
        habitat: Habitat,
        action: Action,
        target: &str,
        epoch: u64,
        revision: u64,
        upstream: Option<PublishedEffect>,
        delivery: Option<DeliveryRoute>,
    ) -> Result<PermitBody> {
        let attestation = if action == Action::Shadow {
            latest_trial(rx, digest, habitat)?.context("shadow requires an observed trial")?
        } else {
            passing_trial(rx, digest, habitat)?
        };
        if let Some(route) = &delivery {
            ensure!(
                attestation.trial.context_digest == route.contract,
                "selected trial is outside the enrolled workflow"
            );
        }
        let full = if action == Action::Publish {
            let signed = approval(rx, &attestation, target, revision, op)?
                .context("publication requires independent full evidence")?;
            unexpired(signed.until)?;
            super::delivery::require_stage(rx, habitat, digest, target, revision)?;
            Some(signed)
        } else {
            None
        };
        Ok(PermitBody {
            protocol: if delivery.is_some() { 2 } else { 1 },
            tenant: TENANT.into(),
            principal: PRINCIPAL.into(),
            operation: op.into(),
            digest: digest.into(),
            habitat,
            action,
            target: target.into(),
            epoch,
            revision,
            roots: lineage(gw, digest)?,
            charged_roots: Vec::new(),
            attestation,
            approval: full,
            upstream,
            delivery,
        })
    }

    pub fn lookup(&self, op: &str) -> Result<Option<Permit>> {
        get_permit(&self.db("gateway")?, op)
    }

    /// Unresolved inherited sources used as the scheduler's admission constraints.
    pub fn lineage(&self, digest: &str) -> Result<Vec<String>> {
        let mut db = self.reader("gateway")?;
        let tx = db.transaction()?;
        let mut pending = Vec::new();
        for root in lineage(&tx, digest)? {
            if !verified_root(&tx, &root)?.1 {
                pending.push(root);
            }
        }
        Ok(pending)
    }
}

fn check_expected(p: &Permit, expected: Option<&str>) -> Result<()> {
    ensure!(
        expected.is_none_or(|digest| p.attestation.trial.evidence_digest == digest),
        "existing operation is bound to different trial evidence"
    );
    Ok(())
}

fn known(db: &Connection, digest: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM artifacts WHERE digest=?1)",
        [digest],
        |r| r.get(0),
    )?)
}

pub(super) fn lineage(db: &Connection, digest: &str) -> Result<Vec<String>> {
    let mut stmt = db.prepare("SELECT root FROM lineage WHERE digest=?1 ORDER BY root")?;
    let roots = stmt
        .query_map([digest], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        !roots.is_empty(),
        "artifact has no registered source lineage"
    );
    ensure!(
        origin(db, digest)?.roots == roots,
        "artifact source ledger differs from trusted intake"
    );
    Ok(roots)
}

pub(super) fn origin(db: &Connection, digest: &str) -> Result<ArtifactOrigin> {
    let raw: String = db.query_row(
        "SELECT origin FROM artifacts WHERE digest=?1",
        [digest],
        |r| r.get(0),
    )?;
    let signed: Signed<ArtifactOrigin> = parse(&raw)?;
    verify(db, "gateway", "artifact-origin", &signed)?;
    ensure!(signed.digest == digest, "stored artifact identity mismatch");
    Ok(signed.body)
}

type SourceClosure = (
    String,
    String,
    Signed<Attestation>,
    Signed<Attestation>,
    Signed<Approval>,
);

pub(super) fn verified_root(db: &Connection, root: &str) -> Result<(u32, bool)> {
    let (digest, budget, enrollment, proof): (String, u32, String, Option<String>) = db.query_row(
        "SELECT digest,budget,enrollment,closing_proof FROM roots WHERE id=?1",
        [root],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let enrolled: Signed<(String, String, u32)> = parse(&enrollment)?;
    verify(db, "gateway", "source-enrollment", &enrolled)?;
    ensure!(
        enrolled.body.0 == root && enrolled.body.1 == digest && enrolled.body.2 == budget,
        "source enrollment mismatch"
    );
    if let Some(raw) = proof {
        let closed: Signed<SourceClosure> = parse(&raw)?;
        verify(db, "approver", "source-closure", &closed)?;
        ensure!(
            closed.body.0 == root && closed.body.1 == digest,
            "source closure scope mismatch"
        );
        return Ok((budget, true));
    }
    Ok((budget, false))
}

fn available_roots(db: &Connection, roots: &[String]) -> Result<Vec<String>> {
    let mut needed = Vec::new();
    for root in roots {
        let (budget, closed) = verified_root(db, root)?;
        let used = verified_usage(db, root)?;
        if closed {
            continue;
        }
        ensure!(
            used < u64::from(budget),
            "source {root} has exhausted its unresolved budget"
        );
        needed.push(root.clone());
    }
    Ok(needed)
}

/// Every habitat shares a root's capacity, including an offline recipient. The gateway's own
/// signed permits and authenticated settlements suffice to check the complete charge index.
pub(super) fn verified_usage(db: &Connection, root: &str) -> Result<u64> {
    let mut q = db.prepare("SELECT op FROM charges WHERE root=?1")?;
    let indexed: BTreeSet<String> = q
        .query_map([root], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut signed = BTreeSet::new();
    let mut used = 0;
    let mut q = db.prepare("SELECT op,permit,state,settlement FROM operations")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let p: Permit = parse(&row.get::<_, String>(1)?)?;
        verify(db, "gateway", "permit", &p)?;
        ensure!(
            p.operation == row.get::<_, String>(0)?,
            "gateway source charge identity mismatch"
        );
        if !p.charged_roots.iter().any(|r| r == root) {
            continue;
        }
        signed.insert(p.operation.clone());
        let state: String = row.get(2)?;
        let terminal: Option<String> = row.get(3)?;
        let counts = match (state.as_str(), terminal) {
            ("reserved", None) => true,
            ("spent" | "fenced", Some(encoded)) => {
                let receipt: Receipt = parse(&encoded)?;
                super::delivery::match_receipt(db, &p, &receipt)?;
                ensure!(
                    (state == "spent") == (receipt.disposition == Disposition::Applied),
                    "source {root} settlement mismatch"
                );
                receipt.disposition == Disposition::Applied
            }
            _ => anyhow::bail!("source {root} has an unverified settlement"),
        };
        used += u64::from(counts);
    }
    ensure!(
        signed == indexed,
        "source {root} charge index differs from signed cross-habitat permits"
    );
    Ok(used)
}

pub(super) fn get_permit(db: &Connection, op: &str) -> Result<Option<Permit>> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT o.op,o.permit FROM aliases a JOIN operations o ON a.op=o.op WHERE a.alias=?1",
            [op],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(canonical, value)| {
        let permit: Permit = parse(&value)?;
        verify(db, "gateway", "permit", &permit)?;
        ensure!(
            canonical == permit.operation,
            "operation storage binding mismatch"
        );
        Ok(permit)
    })
    .transpose()
}
