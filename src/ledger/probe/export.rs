use super::ExportProbe;
use crate::{
    domain::{GraphPolicy, Habitat},
    ledger::{
        delivery::local_fact,
        graph::{insert_payload, store_verified_payload, verify_bytes},
    },
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

pub(super) fn exercise(
    tx: &mut Transaction<'_>,
    habitat: Habitat,
    graph: &GraphPolicy,
    reference_envelope: &[u8],
    envelope_digest: &str,
    reference: &[u8],
) -> Result<ExportProbe> {
    let content_sha256 = hex::encode(Sha256::digest(reference));
    verify_bytes(
        reference_envelope,
        reference,
        &content_sha256,
        envelope_digest,
        &graph.contract,
    )?;
    let probe = tx.savepoint()?;
    // This uses pages of the receiver's main database and the columns of its installed schema.
    // No operation, effect, receipt, or signature is made for the reference.
    probe.execute_batch(
        "CREATE TABLE main.readiness_export_probe AS
        SELECT envelope,content_sha256,content FROM main.deliveries WHERE 0",
    )?;
    probe.execute(
        "INSERT INTO main.readiness_export_probe VALUES(?1,?2,?3)",
        params![reference_envelope, content_sha256, reference],
    )?;
    let (envelope, sha, bytes): (Vec<u8>, String, Vec<u8>) = probe.query_row(
        "SELECT envelope,content_sha256,content FROM main.readiness_export_probe",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    verify_bytes(&envelope, &bytes, &sha, envelope_digest, &graph.contract)?;
    let sample: Option<String> = probe
        .query_row(
            "SELECT op FROM effects WHERE action='deliver' ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let sample_effect = match sample {
        Some(op) => Some(replay_received(&probe, habitat, &op)?),
        None => {
            // A cold receiver has no genuine effect to satisfy the payload FK. Exercise the
            // production statement up to that boundary without fabricating its parent.
            match insert_payload(&probe, "#readiness", &envelope, &sha, &bytes) {
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY => {}
                Err(error) => {
                    return Err(error)
                        .context("recipient payload writer failed before its foreign-key gate");
                }
                Ok(_) => bail!("recipient accepted a payload without an authorized effect"),
            }
            None
        }
    };
    // Savepoint::finish rolls back and releases its default rollback-only savepoint.
    probe.finish()?;
    Ok(ExportProbe {
        contract: graph.contract.clone(),
        content_sha256,
        sample_effect,
    })
}

fn replay_received(db: &Connection, habitat: Habitat, op: &str) -> Result<String> {
    let (_, before) = local_fact(db, habitat, op)?;
    let before = before.context("missing genuine receiver sample")?;
    let envelope: Vec<u8> =
        db.query_row("SELECT envelope FROM deliveries WHERE op=?1", [op], |r| {
            r.get(0)
        })?;
    ensure!(
        db.execute("DELETE FROM deliveries WHERE op=?1", [op])? == 1,
        "receiver sample disappeared"
    );
    store_verified_payload(
        db,
        &before.receipt,
        &envelope,
        &before.content_sha256,
        &before.content,
    )?;
    before
        .receipt
        .body
        .effect_id
        .context("receiver sample lacks its authorized effect")
}
