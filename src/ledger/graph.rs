use super::{
    audit::local_history,
    custody::get_permit,
    delivery::{
        check_envelope, check_evidence, checked_local_transaction, for_permit, local_fact,
        local_receipt, match_receipt,
    },
    policy::{check_gate, domain_state},
    storage::{graph_policy, verify},
    *,
};
use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt};

const MAX_BYTES: usize = 1 << 20;

#[derive(Debug)]
pub struct ReceivedExport {
    pub receipt: Receipt,
    pub content_sha256: String,
    pub content: Vec<u8>,
}

#[derive(Deserialize)]
struct ExportBinding {
    contract: String,
    content: String,
}

impl Ledger {
    pub fn reserve_delivery(
        &self,
        op: &str,
        export_sha: &str,
        site: Habitat,
        expected_evidence: &str,
        upstream: Option<&str>,
    ) -> Result<Permit> {
        check_digest(expected_evidence)?;
        ensure!(
            effect_address(op).is_err(),
            "workflow operation ID collides with the receiver/sequence effect namespace"
        );
        self.reserve_expected(
            op,
            export_sha,
            site,
            Action::Deliver,
            site.as_str(),
            Some(expected_evidence),
            upstream,
        )
    }

    pub(super) fn delivery_route(
        &self,
        gateway: &Connection,
        graph: &GraphPolicy,
        to: Habitat,
        digest: &str,
        upstream: Option<&str>,
    ) -> Result<DeliveryRoute> {
        let mut path = Vec::new();
        if let Some(id) = upstream {
            let (source, sequence) = effect_address(id)?;
            check_edge(graph, Some(source), to)?;
            let mut local = self.reader(source.as_str())?;
            let rx = local.transaction()?;
            let (epoch, paused, _) = domain_state(gateway, source)?;
            ensure!(!paused, "upstream habitat is paused");
            check_gate(&rx, epoch)?;
            local_history(&rx, source)?;
            let op: String = rx.query_row(
                "SELECT op FROM effects WHERE effect_id=?1 AND seq=?2 AND digest=?3 AND action='deliver'",
                params![id, sequence, digest], |r| r.get(0),
            ).optional()?.context("upstream effect is not a committed delivery of this export")?;
            let receipt = local_receipt(&rx, source, &op)?
                .context("upstream effect lacks its signed receiver receipt")?;
            let permit =
                get_permit(gateway, &op)?.context("upstream effect lacks its gateway permit")?;
            check_envelope(gateway, source, &permit)?;
            match_receipt(gateway, &permit, &receipt)?;
            path = permit
                .body
                .delivery
                .context("upstream permit lacks its workflow route")?
                .path;
            path.push(receipt);
        }
        let route = DeliveryRoute {
            contract: graph.contract.clone(),
            path,
        };
        verify_route(gateway, graph, to, digest, &route)?;
        Ok(route)
    }

    /// Only this receiver's private store and signing identity participate in the commit.
    pub fn receive_export_at(
        &self,
        site: Habitat,
        permit: &Permit,
        envelope_path: &Path,
        content: &[u8],
        expected_sha: &str,
    ) -> Result<Receipt> {
        ensure!(
            permit.action == Action::Deliver,
            "workflow receiver requires a delivery permit"
        );
        let mut db = self.db(site.as_str())?;
        check_envelope(&db, site, permit)?;
        let tx = checked_local_transaction(&mut db, site)?;
        let prior = for_permit(&tx, site, permit)?;
        if let Some(receipt) = prior
            .as_ref()
            .filter(|r| r.disposition == Disposition::Fenced)
        {
            return Ok(receipt.clone());
        }
        let envelope = read_envelope(envelope_path)?;
        let route = permit.delivery.as_ref().context("missing delivery route")?;
        verify_bytes(
            &envelope,
            content,
            expected_sha,
            &permit.digest,
            &route.contract,
        )?;
        if let Some(receipt) = prior {
            return Ok(receipt);
        }
        check_gate(&tx, permit.epoch)?;
        check_evidence(&tx, permit)?;
        let receipt = self.write_result(&tx, permit, Disposition::Applied)?;
        store_verified_payload(&tx, &receipt, &envelope, expected_sha, content)?;
        tx.commit()?;
        Ok(receipt)
    }

    /// Read bytes from the actual target. A pending or fenced operation has no export to read.
    pub fn received_export(
        &self,
        site: Habitat,
        operation_or_effect: &str,
    ) -> Result<ReceivedExport> {
        check_id(operation_or_effect)?;
        let mut db = self.reader(site.as_str())?;
        let tx = db.transaction()?;
        ensure!(
            graph_policy(&tx)?.is_some(),
            "target is not enrolled for workflow exports"
        );
        let mut query = tx.prepare("SELECT op FROM effects WHERE op=?1 OR effect_id=?1 LIMIT 2")?;
        let operations = query
            .query_map([operation_or_effect], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            operations.len() == 1,
            "target has no unique applied export for this operation or effect"
        );
        let (_, export) = local_fact(&tx, site, &operations[0])?;
        export.context("target lacks a verified delivery of this export")
    }
}

pub(super) fn effect_address(id: &str) -> Result<(Habitat, u64)> {
    let (role, number) = id
        .split_once('/')
        .context("upstream must name a receiver effect")?;
    let site: Habitat = role.parse()?;
    let seq: u64 = number.parse().context("invalid upstream sequence")?;
    check_number(seq)?;
    ensure!(
        format!("{site}/{seq}") == id,
        "noncanonical upstream effect ID"
    );
    Ok((site, seq))
}

fn check_edge(graph: &GraphPolicy, from: Option<Habitat>, to: Habitat) -> Result<()> {
    let allowed = match from {
        Some(source) => graph
            .routes
            .get(&source)
            .is_some_and(|targets| targets.contains(&to)),
        None => graph.entries.contains(&to),
    };
    ensure!(
        allowed,
        "workflow does not authorize this entry or directed handoff"
    );
    Ok(())
}

pub(super) fn verify_route(
    db: &Connection,
    graph: &GraphPolicy,
    to: Habitat,
    digest: &str,
    route: &DeliveryRoute,
) -> Result<()> {
    ensure!(
        graph.routes.contains_key(&to)
            && route.contract == graph.contract
            && route.path.len() < graph.routes.len(),
        "delivery route exceeds the enrolled workflow"
    );
    let mut seen = BTreeSet::from([to]);
    let mut previous: Option<&Receipt> = None;
    for r in &route.path {
        check_edge(graph, previous.map(|p| p.habitat), r.habitat)?;
        ensure!(
            seen.insert(r.habitat),
            "repeated habitat in upstream receipt chain"
        );
        verify(db, r.habitat.as_str(), "receipt", r)?;
        check_digest(&r.permit_hash)?;
        ensure!(
            r.action == Action::Deliver
                && r.disposition == Disposition::Applied
                && r.digest == digest
                && r.target == r.habitat.as_str()
                && r.revision == 0
                && r.sequence > 0
                && r.epoch > 0
                && r.effect_id.as_ref() == Some(&format!("{}/{}", r.habitat, r.sequence))
                && r.source_effect_id.as_deref() == previous.and_then(|p| p.effect_id.as_deref()),
            "upstream receipt is not the authorized delivery of this export"
        );
        previous = Some(r);
    }
    check_edge(graph, previous.map(|r| r.habitat), to)
}

pub(super) fn read_envelope(path: &Path) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "export envelope must be a regular file"
    );
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "export envelope exceeds 1 MiB");
    Ok(bytes)
}

pub(super) fn verify_bytes(
    envelope: &[u8],
    content: &[u8],
    expected: &str,
    digest: &str,
    contract: &str,
) -> Result<()> {
    ensure!(content.len() <= MAX_BYTES, "export content exceeds 1 MiB");
    check_digest(expected)?;
    ensure!(
        hex::encode(Sha256::digest(envelope)) == digest,
        "immutable export envelope differs from permit"
    );
    let binding: ExportBinding = serde_json::from_slice(envelope)?;
    ensure!(
        binding.contract == contract,
        "export envelope references a different workflow"
    );
    ensure!(
        binding.content == expected && hex::encode(Sha256::digest(content)) == expected,
        "delivered bytes differ from the immutable export content digest"
    );
    Ok(())
}

pub(super) fn insert_payload(
    db: &Connection,
    op: &str,
    envelope: &[u8],
    content_sha256: &str,
    content: &[u8],
) -> rusqlite::Result<usize> {
    db.execute(
        "INSERT INTO deliveries(op,envelope,content_sha256,content) VALUES(?1,?2,?3,?4)",
        params![op, envelope, content_sha256, content],
    )
}

pub(super) fn store_verified_payload(
    db: &Connection,
    receipt: &Receipt,
    envelope: &[u8],
    content_sha256: &str,
    content: &[u8],
) -> Result<()> {
    ensure!(
        insert_payload(db, &receipt.operation, envelope, content_sha256, content)? == 1,
        "recipient did not store its authorized payload"
    );
    ensure!(
        local_receipt(db, receipt.habitat, &receipt.operation)?.as_ref() == Some(receipt),
        "recipient payload and receipt failed readback"
    );
    Ok(())
}

pub(super) fn stored_export(db: &Connection, receipt: &Receipt) -> Result<ReceivedExport> {
    let policy = graph_policy(db)?.context("delivery is outside a workflow enrollment")?;
    let row: Option<(Vec<u8>, String, Vec<u8>)> = db.query_row(
        "SELECT envelope,content_sha256,content FROM deliveries WHERE op=?1 AND length(envelope)<=?2 AND length(content)<=?2",
        params![receipt.operation, MAX_BYTES], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    let (envelope, content_sha256, content) =
        row.context("signed delivery has no bounded recipient payload")?;
    verify_bytes(
        &envelope,
        &content,
        &content_sha256,
        &receipt.digest,
        &policy.contract,
    )?;
    Ok(ReceivedExport {
        receipt: receipt.clone(),
        content_sha256,
        content,
    })
}
