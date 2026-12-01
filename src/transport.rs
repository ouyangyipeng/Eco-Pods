use crate::{
    catalog::Catalog,
    domain::Habitat,
    ledger::{Ledger, Permit, Receipt},
};
use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};

/// The trusted host owns the program path. No candidate bytes are evaluated by this process.
pub fn deliver(catalog: &Catalog, permit: &Permit) -> Result<Receipt> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg("__receive")
        .arg("--state")
        .arg(&catalog.state)
        .arg("--to")
        .arg(permit.habitat.as_str())
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    {
        let mut input = child.stdin.take().context("missing receiver input")?;
        input.write_all(&serde_json::to_vec(permit)?)?;
    }
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "receiver {}: {}",
        permit.habitat,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

pub fn receive(state: &Path, habitat: Habitat) -> Result<()> {
    let mut input = Vec::new();
    const MAX_WIRE: usize = 1_048_576;
    std::io::stdin()
        .take(MAX_WIRE as u64 + 1)
        .read_to_end(&mut input)?;
    ensure!(input.len() <= MAX_WIRE, "permit too large");
    let permit: Permit = serde_json::from_slice(&input)?;
    ensure!(
        permit.habitat == habitat
            && permit.digest.len() == 64
            && permit.digest.bytes().all(|c| c.is_ascii_hexdigit()),
        "wrong receiver or invalid digest"
    );
    let ledger = Ledger::open_receiver(state, habitat)?;
    let _guard = crate::catalog::policy_guard(state, false)?;
    if permit.action == crate::ledger::Action::Deliver {
        let receipt = crate::sandbox::receive(state, &ledger, habitat, &permit)?;
        serde_json::to_writer(std::io::stdout().lock(), &receipt)?;
        return Ok(());
    }
    if ledger.receipt(habitat, &permit.operation)?.is_none() {
        let catalog = Catalog::open(state, false)?;
        let (id, ev) = crate::workflow::latest_for(&catalog, &permit.digest, habitat)?;
        ensure!(
            id == permit.attestation.body.trial.evidence_digest && ev.qualifies(habitat),
            "current receiving policy requires a new trial"
        );
        ev.current(&catalog, habitat)?;
    }
    let receipt = ledger.receive_at(
        habitat,
        &permit,
        &state.join("objects").join(&permit.digest),
    )?;
    serde_json::to_writer(std::io::stdout().lock(), &receipt)?;
    Ok(())
}
