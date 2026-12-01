use super::{
    custody::{get_permit, lineage},
    delivery::{local_receipt, match_receipt},
    policy::*,
    storage::*,
    *,
};
use anyhow::{Context, bail};
use rusqlite::{Connection, params};

#[derive(Debug, Serialize)]
pub struct Budget {
    pub id: String,
    pub digest: String,
    pub budget: u64,
    pub reserved: u64,
    pub spent: u64,
    pub closed: bool,
    pub accounting_error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Operation {
    pub permit: Permit,
    pub state: String,
    pub settlement: Option<Receipt>,
}

#[derive(Debug, Serialize)]
pub struct Effect {
    pub habitat: Habitat,
    pub operation: String,
    pub digest: String,
    pub action: Action,
    pub target: String,
    pub revision: u64,
    pub effect_id: String,
    pub sequence: u64,
    pub source_effect_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ProbeResult {
    pub allowed_current: bool,
    pub rejected_stale: bool,
}

#[derive(Debug, Serialize)]
pub struct DomainHealth {
    pub habitat: Habitat,
    pub epoch: u64,
    pub paused: bool,
    pub reason: String,
    pub receiver_epoch: Option<u64>,
    pub receiver_paused: Option<bool>,
    pub healthy: bool,
    pub issues: Vec<String>,
    pub probes: Option<ProbeResult>,
    pub observed_effect_count: Option<u64>,
    pub observed_receipt_count: Option<u64>,
    pub readiness: Option<ReadinessProof>,
}

#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub roots: Vec<Budget>,
    pub artifacts: Vec<ArtifactOrigin>,
    pub operations: Vec<Operation>,
    pub domains: Vec<DomainHealth>,
    pub receipts: Vec<Receipt>,
    pub effects: Vec<Effect>,
}

impl Ledger {
    /// Reads each enrolled recipient's actual registry in addition to the gateway.
    pub fn snapshot(&self) -> Result<Snapshot> {
        let mut gateway = self.reader("gateway")?;
        let gw = gateway.transaction()?;
        let mut result = Snapshot {
            roots: budgets(&gw)?,
            artifacts: artifact_origins(&gw)?,
            operations: operations(&gw, None)?,
            domains: vec![],
            receipts: vec![],
            effects: vec![],
        };
        for root in &mut result.roots {
            let checked = (|| -> Result<()> {
                super::custody::verified_root(&gw, &root.id)?;
                let used = super::custody::verified_usage(&gw, &root.id)?;
                ensure!(
                    used == root.spent + root.reserved && used <= root.budget,
                    "source balance disagrees with verified gateway custody"
                );
                Ok(())
            })();
            root.accounting_error = checked.err().map(|e| format!("{e:#}"));
        }
        for h in sites(graph_policy(&gw)?.as_ref()) {
            let mut report = empty_health(&gw, h)?;
            let read = (|| -> Result<()> {
                let mut local = self.reader(h.as_str())?;
                let rx = local.transaction()?;
                if let Ok((epoch, paused)) = receiver_state(&rx) {
                    report.receiver_epoch = Some(epoch);
                    report.receiver_paused = Some(paused);
                }
                count_facts(&rx, &mut report)?;
                check_barrier_convergence(&report)?;
                report.readiness = inspect(&gw, &rx, h)?;
                result.effects.extend(effects(&rx, h)?);
                result.receipts.extend(receipts(&rx)?);
                Ok(())
            })();
            if let Err(error) = read {
                report.issues.push(format!("{error:#}"));
            }
            report.healthy = report.issues.is_empty();
            result.domains.push(report);
        }
        Ok(result)
    }

    /// The monitor can freeze this edge but cannot issue a permit, authorize publication or recover it.
    pub fn audit(&self, habitat: Habitat) -> Result<DomainHealth> {
        let mut gateway = self.db("gateway")?;
        let gw = gateway.transaction()?;
        let mut report = empty_health(&gw, habitat)?;
        let read = (|| -> Result<()> {
            let mut local = self.db(habitat.as_str())?;
            let rx = local.transaction()?;
            let (epoch, paused) = receiver_state(&rx)?;
            report.receiver_epoch = Some(epoch);
            report.receiver_paused = Some(paused);
            count_facts(&rx, &mut report)?;
            check_barrier_convergence(&report)?;
            report.readiness = inspect(&gw, &rx, habitat)?;
            report.probes = Some(self.probes(&rx, habitat)?);
            Ok(())
        })();
        drop(gw);
        if let Err(error) = read {
            report.healthy = false;
            report.issues.push(format!("{error:#}"));
            if let Err(error) = self.pause(habitat, "boundary monitor detected a discrepancy") {
                report
                    .issues
                    .push(format!("recipient barrier not confirmed: {error:#}"));
            }
            (report.epoch, report.paused, report.reason) = domain_state(&gateway, habitat)?;
            if let Ok(rx) = self.db(habitat.as_str())
                && let Ok((epoch, paused)) = receiver_state(&rx)
            {
                report.receiver_epoch = Some(epoch);
                report.receiver_paused = Some(paused);
            }
        }
        Ok(report)
    }
}

fn empty_health(gw: &Connection, h: Habitat) -> Result<DomainHealth> {
    let (epoch, paused, reason) = domain_state(gw, h)?;
    Ok(DomainHealth {
        habitat: h,
        epoch,
        paused,
        reason,
        receiver_epoch: None,
        receiver_paused: None,
        healthy: true,
        issues: vec![],
        probes: None,
        observed_effect_count: None,
        observed_receipt_count: None,
        readiness: None,
    })
}

fn count_facts(rx: &Connection, report: &mut DomainHealth) -> Result<()> {
    report.observed_effect_count =
        Some(rx.query_row("SELECT COUNT(*) FROM effects", [], |r| r.get(0))?);
    report.observed_receipt_count =
        Some(rx.query_row("SELECT COUNT(*) FROM receipts", [], |r| r.get(0))?);
    Ok(())
}

fn check_barrier_convergence(report: &DomainHealth) -> Result<()> {
    ensure!(
        Some(report.epoch) == report.receiver_epoch
            && Some(report.paused) == report.receiver_paused,
        "gateway barrier has not converged at its receiver"
    );
    Ok(())
}

fn budgets(db: &Connection) -> Result<Vec<Budget>> {
    let mut s=db.prepare("SELECT r.id,r.digest,r.budget,r.closing_proof IS NOT NULL,
        COALESCE(SUM(o.state='reserved'),0),COALESCE(SUM(o.state='spent'),0)
        FROM roots r LEFT JOIN charges c ON c.root=r.id LEFT JOIN operations o ON o.op=c.op GROUP BY r.id ORDER BY r.id")?;
    Ok(s.query_map([], |r| {
        Ok(Budget {
            id: r.get(0)?,
            digest: r.get(1)?,
            budget: r.get(2)?,
            closed: r.get(3)?,
            accounting_error: None,
            reserved: r.get(4)?,
            spent: r.get(5)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}

fn operations(db: &Connection, h: Option<Habitat>) -> Result<Vec<Operation>> {
    let mut s = db.prepare(
        "SELECT op,digest,habitat,action,target,revision,state,permit,settlement FROM operations
        WHERE ?1 IS NULL OR habitat=?1 ORDER BY rowid",
    )?;
    let mut rows = s.query([h.as_ref().map(Habitat::as_str)])?;
    let mut ops = Vec::new();
    while let Some(r) = rows.next()? {
        let p: Permit = parse(&r.get::<_, String>(7)?)?;
        verify(db, "gateway", "permit", &p)?;
        ensure!(
            p.operation == r.get::<_, String>(0)?
                && p.digest == r.get::<_, String>(1)?
                && p.habitat.as_str() == r.get::<_, String>(2)?
                && p.action.as_str() == r.get::<_, String>(3)?
                && p.target == r.get::<_, String>(4)?
                && p.revision == r.get::<_, u64>(5)?,
            "gateway operation binding mismatch"
        );
        let settlement = r
            .get::<_, Option<String>>(8)?
            .map(|s| parse(&s))
            .transpose()?;
        if let Some(ref receipt) = settlement {
            match_receipt(db, &p, receipt)?;
        }
        ops.push(Operation {
            permit: p,
            state: r.get(6)?,
            settlement,
        });
    }
    Ok(ops)
}

fn effects(db: &Connection, habitat: Habitat) -> Result<Vec<Effect>> {
    let mut s = db.prepare(
        "SELECT seq,op,digest,action,target,revision,effect_id,source_effect_id FROM effects ORDER BY seq",
    )?;
    let mut rows = s.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let action = match r.get::<_, String>(3)?.as_str() {
            "stage" => Action::Stage,
            "publish" => Action::Publish,
            "consume" => Action::Consume,
            "deliver" => Action::Deliver,
            _ => bail!("invalid persisted real action"),
        };
        out.push(Effect {
            habitat,
            sequence: r.get(0)?,
            operation: r.get(1)?,
            digest: r.get(2)?,
            action,
            target: r.get(4)?,
            revision: r.get(5)?,
            effect_id: r.get(6)?,
            source_effect_id: r.get(7)?,
        });
    }
    Ok(out)
}

fn artifact_origins(db: &Connection) -> Result<Vec<ArtifactOrigin>> {
    let mut q = db.prepare("SELECT digest FROM artifacts ORDER BY digest")?;
    q.query_map([], |r| r.get::<_, String>(0))?
        .map(|d| super::custody::origin(db, &d?))
        .collect()
}

fn receipts(db: &Connection) -> Result<Vec<Receipt>> {
    let mut s = db.prepare("SELECT record FROM receipts ORDER BY seq")?;
    let rows = s.query_map([], |r| r.get::<_, String>(0))?;
    rows.map(|raw| parse(&raw?)).collect()
}

pub(super) fn inspect(
    gw: &Connection,
    rx: &Connection,
    h: Habitat,
) -> Result<Option<ReadinessProof>> {
    let readiness = super::probe::last_readiness(gw, h)?;
    let (epoch, stopped, _) = domain_state(gw, h)?;
    ensure!(
        stopped
            || epoch == 1
            || readiness
                .as_ref()
                .is_some_and(|p| p.challenge.next_epoch == epoch),
        "active receiver generation lacks its independent readiness attestation"
    );
    for db in [gw, rx] {
        let ok: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        ensure!(ok == "ok", "SQLite integrity check failed");
        let bad: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |r| r.get(0),
        )?;
        ensure!(!bad, "orphaned ledger or receiver reference");
    }
    for root in budgets(gw)? {
        super::custody::verified_root(gw, &root.id)?;
        ensure!(
            root.spent + root.reserved <= root.budget,
            "source {} exceeded its enrolled budget",
            root.id
        );
    }
    for receipt in local_history(rx, h)? {
        let p = get_permit(gw, &receipt.operation)?
            .context("receiver has a receipt without a gateway reservation")?;
        ensure!(
            p.habitat == h,
            "receiver for this reservation differs from the observed registry"
        );
        match_receipt(gw, &p, &receipt)?;
    }
    for op in operations(gw, Some(h))? {
        inspect_operation(gw, rx, &op)?;
    }
    Ok(readiness)
}

pub(super) fn local_history(rx: &Connection, h: Habitat) -> Result<Vec<Receipt>> {
    let orphan: bool = rx.query_row(
        "SELECT EXISTS(SELECT 1 FROM effects e LEFT JOIN receipts r ON e.seq=r.seq
        WHERE r.op IS NULL OR e.op!=r.op)",
        [],
        |r| r.get(0),
    )?;
    ensure!(!orphan, "business effect has no corresponding receipt");
    if graph_policy(rx)?.is_some() {
        let orphan: bool = rx.query_row(
            "SELECT EXISTS(SELECT 1 FROM deliveries d LEFT JOIN effects e ON d.op=e.op
                WHERE e.op IS NULL OR e.action!='deliver')",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            !orphan,
            "recipient payload has no corresponding delivery effect"
        );
    }
    let history = receipts(rx)?;
    let mut previous = None;
    for (n, receipt) in history.iter().enumerate() {
        ensure!(
            receipt.sequence == n as u64 + 1 && receipt.previous_hash == previous,
            "receiver checkpoint chain mismatch"
        );
        ensure!(
            local_receipt(rx, h, &receipt.operation)?.as_ref() == Some(receipt),
            "receipt has no matching recipient fact"
        );
        if receipt.disposition == Disposition::Applied {
            let barrier:(u64,bool)=rx.query_row("SELECT epoch,paused FROM barriers WHERE after_sequence<?1 ORDER BY epoch DESC LIMIT 1",
                [receipt.sequence],|r|Ok((r.get(0)?,r.get(1)?)))?;
            ensure!(
                barrier == (receipt.epoch, false),
                "effect falls outside its active local barrier"
            );
        }
        previous = Some(hash(receipt)?);
    }
    Ok(history)
}

fn inspect_operation(gw: &Connection, rx: &Connection, record: &Operation) -> Result<()> {
    let p = &record.permit;
    ensure!(
        p.protocol == if p.action == Action::Deliver { 2 } else { 1 }
            && p.tenant == TENANT
            && p.principal == PRINCIPAL,
        "operation delegation mismatch"
    );
    let mut s = gw.prepare("SELECT root FROM charges WHERE op=?1 ORDER BY root")?;
    let charged: Vec<String> = s
        .query_map([&p.operation], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    ensure!(
        charged == p.charged_roots && lineage(gw, &p.digest)? == p.roots,
        "operation source custody mismatch"
    );
    let historic: String = rx.query_row(
        "SELECT record FROM trials WHERE digest=?1 AND version=?2",
        params![p.digest, p.attestation.trial.version],
        |r| r.get(0),
    )?;
    verify(rx, "verifier", "trial", &p.attestation)?;
    ensure!(
        parse::<Signed<Attestation>>(&historic)? == p.attestation
            && p.attestation.digest == p.digest
            && p.attestation.habitat == p.habitat,
        "operation trial reference mismatch"
    );
    if p.action != Action::Shadow {
        super::delivery::check_envelope(rx, p.habitat, p)?;
        ensure!(
            p.attestation.trial.outcome == TrialOutcome::Verified,
            "real operation references a nonpassing trial"
        );
    }
    if let Some(upstream) = &p.upstream {
        super::consume::verify_source(rx, &p.digest, upstream)?;
        ensure!(
            p.revision == upstream.receipt.sequence
                && get_permit(gw, &upstream.permit.operation)?.as_ref() == Some(&*upstream.permit),
            "consumer upstream ledger mismatch"
        );
    }
    if let Some(delivery) = &p.delivery {
        for (index, receipt) in delivery.path.iter().enumerate() {
            let source = get_permit(gw, &receipt.operation)?
                .context("upstream delivery lacks its gateway permit")?;
            match_receipt(gw, &source, receipt)?;
            ensure!(
                source
                    .delivery
                    .as_ref()
                    .is_some_and(|route| route.contract == delivery.contract
                        && route.path == delivery.path[..index]),
                "upstream receipt chain differs from the original authorization"
            );
        }
    }
    if p.action == Action::Publish {
        let full =
            super::evidence::approval(rx, &p.attestation, &p.target, p.revision, &p.operation)?
                .context("public operation lacks approval")?;
        ensure!(
            Some(full) == p.approval && p.habitat == Habitat::Preview,
            "public operation approval mismatch"
        );
    }
    let local = local_receipt(rx, p.habitat, &p.operation)?;
    match (record.state.as_str(), &record.settlement) {
        ("reserved", None) if p.action != Action::Shadow => {}
        ("shadow", None) if p.action == Action::Shadow && local.is_none() && charged.is_empty() => {
        }
        ("spent" | "fenced", Some(receipt)) => {
            match_receipt(gw, p, receipt)?;
            ensure!(
                local.as_ref() == Some(receipt)
                    && (record.state == "spent") == (receipt.disposition == Disposition::Applied),
                "gateway settlement disagrees with authoritative receiver fact"
            );
        }
        _ => bail!("invalid operation settlement state"),
    }
    Ok(())
}
