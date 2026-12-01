use super::{
    audit::{inspect, local_history},
    delivery::hash_artifact,
    policy::*,
    storage::*,
    *,
};
use anyhow::{Context, anyhow};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate, params};
use sha2::{Digest, Sha256};

mod export;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeChallenge {
    pub habitat: Habitat,
    pub from_epoch: u64,
    pub next_epoch: u64,
    pub nonce: String,
    pub parent_pid: u32,
    pub executable_digest: String,
    pub input_digest: String,
    pub custody_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadinessAttestation {
    pub challenge_digest: String,
    pub habitat: Habitat,
    pub child_pid: u32,
    pub executable_digest: String,
    pub input_digest: String,
    pub custody_digest: String,
    pub allowed_current: bool,
    pub rejected_stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_probe: Option<ExportProbe>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportProbe {
    pub contract: String,
    pub content_sha256: String,
    pub sample_effect: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadinessProof {
    pub challenge: Signed<ProbeChallenge>,
    pub attestation: Signed<ReadinessAttestation>,
}

fn paused_epoch(db: &Connection, h: Habitat) -> Result<u64> {
    let (epoch, paused, _) = domain_state(db, h)?;
    ensure!(paused, "recovery requires a paused habitat");
    Ok(epoch)
}

impl Ledger {
    pub(crate) fn recovery_epoch(&self, h: Habitat) -> Result<u64> {
        paused_epoch(&self.reader("gateway")?, h)
    }

    pub(crate) fn begin_recovery(
        &self,
        h: Habitat,
        observed_epoch: u64,
        input_digest: &str,
    ) -> Result<Signed<ProbeChallenge>> {
        check_digest(input_digest)?;
        let mut gateway = self.db("gateway")?;
        let gw = gateway.transaction_with_behavior(Immediate)?;
        let epoch = paused_epoch(&gw, h)?;
        ensure!(
            epoch == observed_epoch,
            "gateway generation changed during the recovery observation"
        );
        let mut local = self.db(h.as_str())?;
        let rx = local.transaction_with_behavior(Immediate)?;
        let (local_epoch, paused) = receiver_state(&rx)?;
        // A crash after the local activation and before the gateway commit leaves an advanced
        // recipient with no issued permits for that epoch. Re-fence it before issuing a fresh challenge.
        let frozen = if local_epoch > epoch && !paused {
            local_epoch
                .checked_add(1)
                .context("policy epoch overflow")?
        } else {
            epoch.max(local_epoch)
        };
        install_barrier(&rx, frozen, true)?;
        inspect(&gw, &rx, h)?;
        let custody_digest = checkpoint(&rx, h)?;
        let mut nonce = [0; 32];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow!("readiness nonce generation failed"))?;
        let body = ProbeChallenge {
            habitat: h,
            from_epoch: frozen,
            next_epoch: frozen.checked_add(1).context("policy epoch overflow")?,
            nonce: hex::encode(nonce),
            parent_pid: std::process::id(),
            executable_digest: hash_artifact(&std::env::current_exe()?)?,
            input_digest: input_digest.into(),
            custody_digest,
        };
        let challenge = self.sign("gateway", "readiness-challenge", body, &gw)?;
        rx.commit()?;
        gw.execute(
            "UPDATE domains SET epoch=?2 WHERE habitat=?1",
            params![h.as_str(), frozen],
        )?;
        gw.commit()?;
        Ok(challenge)
    }

    /// Only the designated recipient signer is opened. The prospective gate is exercised under
    /// a write lock and rolled back before the signed observation leaves this process.
    pub(crate) fn attest_readiness(
        &self,
        h: Habitat,
        ch: &Signed<ProbeChallenge>,
        objects: &Path,
    ) -> Result<Signed<ReadinessAttestation>> {
        self.attest_adapter(h, ch, objects, None)
    }

    pub(crate) fn attest_graph_readiness(
        &self,
        h: Habitat,
        ch: &Signed<ProbeChallenge>,
        objects: &Path,
        reference: &[u8],
    ) -> Result<Signed<ReadinessAttestation>> {
        self.attest_adapter(h, ch, objects, Some(reference))
    }

    fn attest_adapter(
        &self,
        h: Habitat,
        ch: &Signed<ProbeChallenge>,
        objects: &Path,
        reference: Option<&[u8]>,
    ) -> Result<Signed<ReadinessAttestation>> {
        let mut db = self.db(h.as_str())?;
        verify(&db, "gateway", "readiness-challenge", ch)?;
        ensure!(
            ch.habitat == h
                && ch.next_epoch == ch.from_epoch.checked_add(1).context("epoch overflow")?
                && ch.parent_pid != std::process::id(),
            "readiness challenge scope mismatch"
        );
        check_digest(&ch.nonce)?;
        check_digest(&ch.input_digest)?;
        let mut tx = db.transaction_with_behavior(Immediate)?;
        ensure!(
            receiver_state(&tx)? == (ch.from_epoch, true),
            "recipient is not in the challenged frozen generation"
        );
        let custody_digest = checkpoint(&tx, h)?;
        let executable_digest = hash_artifact(&std::env::current_exe()?)?;
        let input = super::graph::read_envelope(&objects.join(&ch.input_digest))?;
        let input_digest = hex::encode(Sha256::digest(&input));
        ensure!(
            custody_digest == ch.custody_digest
                && input_digest == ch.input_digest
                && executable_digest == ch.executable_digest,
            "independent adapter checkpoint, image or immutable input mismatch"
        );
        install_barrier(&tx, ch.next_epoch, false)?;
        let allowed_current = check_gate(&tx, ch.next_epoch).is_ok();
        let rejected_stale = check_gate(&tx, ch.from_epoch).is_err();
        ensure!(
            allowed_current && rejected_stale,
            "prospective adapter gate rejected its readiness contract"
        );
        let export_probe = match (graph_policy(&tx)?, reference) {
            (Some(graph), Some(content)) => Some(export::exercise(
                &mut tx,
                h,
                &graph,
                &input,
                &input_digest,
                content,
            )?),
            (None, None) => None,
            _ => anyhow::bail!("readiness must use the adapter's enrolled workflow reference"),
        };
        tx.rollback()?;
        let body = ReadinessAttestation {
            challenge_digest: hash(ch)?,
            habitat: h,
            child_pid: std::process::id(),
            executable_digest,
            input_digest,
            custody_digest,
            allowed_current,
            rejected_stale,
            export_probe,
        };
        self.sign(h.as_str(), "readiness-attestation", body, &db)
    }

    pub(crate) fn finish_recovery(
        &self,
        proof: ReadinessProof,
        observed_pid: u32,
    ) -> Result<DomainHealth> {
        let ch = &proof.challenge;
        let h = ch.habitat;
        let mut gateway = self.db("gateway")?;
        let gw = gateway.transaction_with_behavior(Immediate)?;
        validate_proof(&gw, &proof, observed_pid)?;
        ensure!(
            graph_policy(&gw)?.is_some() == proof.attestation.export_probe.is_some(),
            "activation requires its enrolled adapter readiness proof"
        );
        ensure!(
            ch.parent_pid == std::process::id(),
            "readiness belongs to another recovery invocation"
        );
        let (epoch, stopped, _) = domain_state(&gw, h)?;
        ensure!(
            stopped && epoch == ch.from_epoch,
            "gateway generation changed during readiness"
        );
        let mut local = self.db(h.as_str())?;
        let rx = local.transaction_with_behavior(Immediate)?;
        ensure!(
            receiver_state(&rx)? == (epoch, true),
            "recipient generation changed during readiness"
        );
        inspect(&gw, &rx, h)?;
        ensure!(
            checkpoint(&rx, h)? == ch.custody_digest,
            "recipient custody changed during readiness; retry recovery"
        );
        gw.execute_batch("CREATE TABLE IF NOT EXISTS recovery_records(
            habitat TEXT NOT NULL REFERENCES domains,epoch INTEGER NOT NULL,pid INTEGER NOT NULL,proof TEXT NOT NULL,
            PRIMARY KEY(habitat,epoch)) STRICT;")?;
        gw.execute(
            "INSERT INTO recovery_records VALUES(?1,?2,?3,?4)",
            params![h.as_str(), ch.next_epoch, observed_pid, json(&proof)?],
        )?;
        install_barrier(&rx, ch.next_epoch, false)?;
        rx.commit()?;
        gw.execute(
            "UPDATE domains SET epoch=?2,paused=0,reason='' WHERE habitat=?1",
            params![h.as_str(), ch.next_epoch],
        )?;
        gw.commit()?;
        self.audit(h)
    }
}

fn validate_proof(db: &Connection, proof: &ReadinessProof, pid: u32) -> Result<()> {
    let ch = &proof.challenge;
    let seen = &proof.attestation;
    verify(db, "gateway", "readiness-challenge", ch)?;
    verify(db, ch.habitat.as_str(), "readiness-attestation", seen)?;
    if let Some(probe) = &seen.export_probe {
        let graph = graph_policy(db)?.context("unexpected workflow readiness for this receiver")?;
        check_digest(&probe.content_sha256)?;
        ensure!(
            probe.contract == graph.contract
                && probe.sample_effect.as_deref().is_none_or(
                    |id| super::graph::effect_address(id).is_ok_and(|(h, _)| h == ch.habitat)
                ),
            "workflow readiness is bound to a different contract or recipient"
        );
    }
    ensure!(
        seen.challenge_digest == hash(ch)?
            && seen.habitat == ch.habitat
            && seen.child_pid == pid
            && pid != ch.parent_pid
            && seen.executable_digest == ch.executable_digest
            && seen.input_digest == ch.input_digest
            && seen.custody_digest == ch.custody_digest
            && seen.allowed_current
            && seen.rejected_stale,
        "independent readiness does not match this process, nonce, generation or custody"
    );
    Ok(())
}

pub(super) fn last_readiness(db: &Connection, h: Habitat) -> Result<Option<ReadinessProof>> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='recovery_records')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let raw: Option<(u64, u32, String)> = db
        .query_row(
            "SELECT epoch,pid,proof FROM recovery_records WHERE habitat=?1
        ORDER BY epoch DESC LIMIT 1",
            [h.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    raw.map(|(epoch, pid, text)| {
        let proof: ReadinessProof = parse(&text)?;
        validate_proof(db, &proof, pid)?;
        ensure!(
            proof.challenge.habitat == h && proof.challenge.next_epoch == epoch,
            "stored readiness binding mismatch"
        );
        Ok(proof)
    })
    .transpose()
}

fn checkpoint(db: &Connection, h: Habitat) -> Result<String> {
    let integrity: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    ensure!(
        integrity == "ok",
        "recipient storage failed its local integrity check"
    );
    let history = local_history(db, h)?;
    let tip = history.last().map(hash).transpose()?;
    let mut policy = Vec::new();
    let mut queries = vec![
        "SELECT json_array(target) FROM targets ORDER BY target",
        "SELECT json_array(target,revision,digest) FROM heads ORDER BY target,revision",
        "SELECT json_array(digest,version,record) FROM trials ORDER BY digest,version",
        "SELECT json_array(digest,target,version,revision,op,record) FROM approvals ORDER BY digest,target,version,revision,op",
        "SELECT json_array(epoch,paused,after_sequence) FROM barriers ORDER BY epoch",
    ];
    if graph_policy(db)?.is_some() {
        // The schema exercised by the child must still be installed at activation, including
        // triggers that can change whether the production payload writer accepts an insert.
        queries.push(
            "SELECT json_array(type,name,tbl_name,sql) FROM main.sqlite_schema ORDER BY type,name",
        );
    }
    for sql in queries {
        let mut stmt = db.prepare(sql)?;
        let records = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        policy.push(records);
    }
    hash(&(h, receiver_state(db)?, history.len(), tip, policy))
}
