use crate::{
    catalog::{Catalog, hash, policy_guard},
    domain::Habitat,
    ledger::{DomainHealth, Ledger, ProbeChallenge, ReadinessAttestation, ReadinessProof, Signed},
};
use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};

const REFERENCE: &[u8] = b"Eco-Pods protected adapter readiness input, version 1\n";

/// Spawn a pristine copy of the trusted host executable. Its PID and signed observation are
/// checked while the gateway still holds this habitat closed.
pub(crate) fn recover(state: &Path, habitat: Habitat) -> Result<DomainHealth> {
    let ledger = Ledger::open_existing(state)?;
    let _policy = policy_guard(state, false)?;
    let epoch = ledger.recovery_epoch(habitat)?;
    let bytes = match crate::sandbox::recovery_sample(state, &ledger, habitat)? {
        Some(sample) => sample.observe()?,
        None => REFERENCE.to_vec(),
    };
    let digest = hash(&bytes);
    Catalog::open(state, true)?.store_bytes(&digest, &bytes)?;
    let challenge = ledger.begin_recovery(habitat, epoch, &digest)?;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("__probe")
        .arg("--state")
        .arg(state)
        .arg("--to")
        .arg(habitat.as_str())
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let send = (|| -> Result<()> {
        let mut input = child.stdin.take().context("readiness pipe unavailable")?;
        input.write_all(&serde_json::to_vec(&challenge)?)?;
        Ok(())
    })();
    let output = child.wait_with_output()?;
    send?;
    ensure!(
        output.status.success(),
        "independent readiness failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    ensure!(
        output.stdout.len() <= 16384,
        "readiness attestation exceeds protocol limit"
    );
    let attestation: Signed<ReadinessAttestation> = serde_json::from_slice(&output.stdout)?;
    ledger.finish_recovery(
        ReadinessProof {
            challenge,
            attestation,
        },
        pid,
    )
}

pub(crate) fn respond(state: &Path, habitat: Habitat) -> Result<()> {
    let mut bytes = Vec::new();
    std::io::stdin().take(16385).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 16384,
        "readiness challenge exceeds protocol limit"
    );
    let challenge: Signed<ProbeChallenge> = serde_json::from_slice(&bytes)?;
    let _policy = policy_guard(state, false)?;
    let ledger = Ledger::open_receiver(state, habitat)?;
    let objects = state.join("objects");
    let proof = match crate::sandbox::recovery_sample(state, &ledger, habitat)? {
        Some(sample) => {
            sample.verify(state, &challenge.input_digest)?;
            ledger.attest_graph_readiness(habitat, &challenge, &objects, &sample.content)?
        }
        None => {
            ensure!(
                hash(REFERENCE) == challenge.input_digest,
                "readiness input differs from the receiver's trusted reference"
            );
            ledger.attest_readiness(habitat, &challenge, &objects)?
        }
    };
    serde_json::to_writer(std::io::stdout().lock(), &proof)?;
    Ok(())
}
