use crate::{
    catalog::Catalog,
    domain::{Habitat, default_topology},
    ledger::Ledger,
    tide::{self, Checkpoint, Decision, Order, Outcome, Request},
    workflow::{latest_for, stage, target},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::BTreeMap,
    io::{BufRead, Write},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub id: String,
    pub artifact: String,
    pub habitat: Habitat,
    #[serde(default)]
    pub ready: u32,
    pub deadline: u32,
}

#[derive(Serialize, Deserialize)]
pub struct DispatchRun {
    pub checkpoint_id: String,
    pub decisions: Vec<Decision>,
}

pub fn deliver_request(
    catalog: &Catalog,
    ledger: &Ledger,
    req: &Request,
) -> Result<(Outcome, String)> {
    match stage(catalog, ledger, &req.id, &req.artifact, req.habitat) {
        Ok(id) => Ok((Outcome::Accepted, id)),
        Err(error) => {
            let matching = ledger
                .lookup(&req.id)?
                .filter(|p| p.digest == req.artifact && p.habitat == req.habitat);
            let outcome = if let Some(p) = matching {
                match ledger.reconcile(&p.operation) {
                    Ok(Some(r)) if r.disposition == crate::ledger::Disposition::Fenced => {
                        Outcome::Rejected
                    }
                    Ok(Some(r)) => {
                        return Ok((
                            Outcome::Accepted,
                            format!(
                                "existing receiver effect {}",
                                r.effect_id.as_deref().unwrap_or_default()
                            ),
                        ));
                    }
                    _ => Outcome::InDoubt,
                }
            } else {
                Outcome::Held
            };
            let reason = format!("{error:#}");
            catalog.log(
                &format!(
                    "unavailable-{}-{}",
                    req.id,
                    crate::catalog::hash(reason.as_bytes())
                ),
                &req.artifact,
                Some(req.habitat),
                Some(&req.id),
                "decision",
                &reason,
            )?;
            Ok((outcome, reason))
        }
    }
}

pub fn dispatch(catalog: &Catalog, ledger: &Ledger, intents: Vec<Intent>) -> Result<Vec<Decision>> {
    ensure!(
        !intents.is_empty() && intents.len() <= 4096,
        "expected 1–4096 handoffs"
    );
    let mut budgets = BTreeMap::new();
    let initial = ledger.snapshot()?;
    for r in initial.roots.into_iter().filter(|r| !r.closed) {
        let remaining = if r.accounting_error.is_some() {
            0
        } else {
            r.budget.saturating_sub(r.reserved.saturating_add(r.spent))
        };
        budgets.insert(r.id, u32::try_from(remaining)?);
    }
    let mut input = Checkpoint {
        requests: vec![],
        budgets,
        outgoing: default_topology(),
    };
    for intent in intents {
        let eligibility = (|| -> Result<(Vec<String>, bool)> {
            let (_, e) = latest_for(catalog, &intent.artifact, intent.habitat)?;
            e.current(catalog, intent.habitat)?;
            let prior = ledger.lookup(&intent.id)?;
            let roots = if let Some(p) = prior {
                ensure!(
                    p.digest == intent.artifact
                        && p.habitat == intent.habitat
                        && p.target == target(&intent.habitat)
                        && p.action == crate::ledger::Action::Stage,
                    "operation ID is already bound"
                );
                Vec::new()
            } else if initial.operations.iter().any(|o| {
                o.state != "fenced"
                    && o.permit.habitat == intent.habitat
                    && o.permit.digest == intent.artifact
                    && o.permit.action == crate::ledger::Action::Stage
                    && o.permit.target == target(&intent.habitat)
            }) {
                // The receiver still checks the current generation and exact signed attestation.
                Vec::new()
            } else {
                ledger.lineage(&intent.artifact)?
            };
            Ok((roots, e.qualifies(intent.habitat)))
        })();
        let (roots, qualified, reason) = match eligibility {
            Ok((roots, ok)) => (roots, ok, "habitat trial did not pass".into()),
            Err(e) => (vec![], false, format!("handoff unavailable: {e:#}")),
        };
        input.requests.push(Request {
            id: intent.id,
            artifact: intent.artifact,
            roots,
            habitat: intent.habitat,
            target: target(&intent.habitat).into(),
            ready: intent.ready,
            deadline: intent.deadline,
            acknowledged_after: 1,
            qualified,
            reason,
        });
    }
    execute(catalog, ledger, &input)
}

pub fn execute(catalog: &Catalog, ledger: &Ledger, input: &Checkpoint) -> Result<Vec<Decision>> {
    let checkpoint_id = catalog.record("checkpoint", "dispatch", input)?;
    let seq = catalog.begin_run(&checkpoint_id)?;
    let decisions = tide::schedule(input, 1, Order::Habitat, |req| {
        deliver_request(catalog, ledger, req)
    })?;
    for d in decisions.iter().filter(|d| d.result != Outcome::Accepted) {
        let req = input
            .requests
            .iter()
            .find(|r| r.id == d.op)
            .expect("checkpoint selected this operation");
        let key = format!(
            "decision-{}-{}",
            req.id,
            crate::catalog::hash(d.reason.as_bytes())
        );
        catalog.log(
            &key,
            &req.artifact,
            Some(req.habitat),
            Some(&req.id),
            "decision",
            &d.reason,
        )?;
    }
    catalog.finish_run(
        seq,
        &DispatchRun {
            checkpoint_id,
            decisions: decisions.clone(),
        },
    )?;
    Ok(decisions)
}

#[derive(Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
enum Call {
    Dispatch { intents: Vec<Intent> },
    Status { operation: String },
}

pub fn serve(catalog: &Catalog, ledger: &Ledger) -> Result<()> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut output = std::io::stdout().lock();
    loop {
        use std::io::Read;
        let mut bytes = Vec::new();
        let n = (&mut input).take(1_048_577).read_until(b'\n', &mut bytes)?;
        if n == 0 {
            break;
        }
        ensure!(n <= 1_048_576, "service request exceeds limit");
        let response = (|| -> Result<serde_json::Value> {
            Ok(match serde_json::from_slice::<Call>(&bytes)? {
                Call::Dispatch { intents } => json!(dispatch(catalog, ledger, intents)?),
                Call::Status { operation } => match ledger.lookup(&operation)? {
                    Some(p) => {
                        json!({"permit":p,"receipt":ledger.receipt(p.habitat,&p.operation)?})
                    }
                    None => anyhow::bail!("unknown operation"),
                },
            })
        })();
        let wire = match response {
            Ok(body) => json!({"ok":true,"result":body}),
            Err(e) => json!({"ok":false,"error":format!("{e:#}")}),
        };
        serde_json::to_writer(&mut output, &wire)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}
