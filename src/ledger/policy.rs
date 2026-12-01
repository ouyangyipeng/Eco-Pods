use super::{audit::ProbeResult, storage::*, *};
use anyhow::Context;
use rusqlite::{Connection, TransactionBehavior::Immediate, params};

pub(super) fn domain_state(db: &Connection, h: Habitat) -> Result<(u64, bool, String)> {
    Ok(db.query_row(
        "SELECT epoch,paused,reason FROM domains WHERE habitat=?1",
        [h.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?)
}

pub(super) fn receiver_state(db: &Connection) -> Result<(u64, bool)> {
    let local: (u64, bool) =
        db.query_row("SELECT epoch,paused FROM local_state WHERE id=1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let recorded: (u64, bool) = db.query_row(
        "SELECT epoch,paused FROM barriers ORDER BY epoch DESC LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    ensure!(
        local == recorded,
        "local policy state differs from its barrier journal"
    );
    Ok(local)
}

pub(super) fn check_gate(db: &Connection, epoch: u64) -> Result<()> {
    let (current, paused) = receiver_state(db)?;
    ensure!(!paused, "receiver is paused");
    check_epoch(current, epoch)
}

fn check_epoch(current: u64, presented: u64) -> Result<()> {
    ensure!(current == presented, "stale receiver policy epoch");
    Ok(())
}

pub(super) fn install_barrier(db: &Connection, epoch: u64, paused: bool) -> Result<()> {
    let (current, stopped) = receiver_state(db)?;
    if current == epoch && stopped == paused {
        return Ok(());
    }
    ensure!(epoch > current, "receiver barrier cannot move backwards");
    db.execute(
        "INSERT INTO barriers SELECT ?1,?2,COALESCE(MAX(seq),0) FROM receipts",
        params![epoch, paused],
    )?;
    db.execute(
        "UPDATE local_state SET epoch=?1,paused=?2 WHERE id=1",
        params![epoch, paused],
    )?;
    Ok(())
}

impl Ledger {
    /// The gateway blocks new reservations first. If the recipient is unavailable the local
    /// barrier remains explicitly unacknowledged and retries continue from the durable epoch.
    pub(crate) fn pause(&self, habitat: Habitat, reason: &str) -> Result<()> {
        ensure!(
            !reason.is_empty() && reason.len() <= 512,
            "invalid pause reason"
        );
        let mut db = self.db("gateway")?;
        let gw = db.transaction_with_behavior(Immediate)?;
        let (mut epoch, stopped, _) = domain_state(&gw, habitat)?;
        if !stopped {
            epoch = epoch.checked_add(1).context("policy epoch overflow")?;
            gw.execute(
                "UPDATE domains SET epoch=?2,paused=1,reason=?3 WHERE habitat=?1",
                params![habitat.as_str(), epoch, reason],
            )?;
        }
        gw.commit()?;
        let mut rx = self.db(habitat.as_str())?;
        let tx = rx.transaction_with_behavior(Immediate)?;
        install_barrier(&tx, epoch, true)?;
        Ok(tx.commit()?)
    }

    pub(super) fn probes(&self, rx: &Connection, h: Habitat) -> Result<ProbeResult> {
        let (epoch, paused) = receiver_state(rx)?;
        let current = self.sign("gateway", "epoch-probe", (h, epoch), rx)?;
        let stale = self.sign("gateway", "epoch-probe", (h, epoch - 1), rx)?;
        let check = |probe: &Signed<(Habitat, u64)>| -> Result<()> {
            verify(rx, "gateway", "epoch-probe", probe)?;
            ensure!(probe.body.0 == h, "probe has incorrect receiver");
            check_gate(rx, probe.body.1)
        };
        let allowed_current = check(&current).is_ok();
        let rejected_stale = check(&stale).is_err();
        ensure!(
            allowed_current != paused && rejected_stale,
            "receiver epoch probe disagrees with policy"
        );
        let acknowledgement = self.sign(
            h.as_str(),
            "probe-result",
            (
                hash(&current)?,
                hash(&stale)?,
                allowed_current,
                rejected_stale,
            ),
            rx,
        )?;
        verify(rx, h.as_str(), "probe-result", &acknowledgement)?;
        Ok(ProbeResult {
            allowed_current,
            rejected_stale,
        })
    }
}
