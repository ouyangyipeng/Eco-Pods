use crate::domain::Habitat;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    pub artifact: String,
    pub roots: Vec<String>,
    pub habitat: Habitat,
    pub target: String,
    pub ready: u32,
    pub deadline: u32,
    pub acknowledged_after: u32,
    pub qualified: bool,
    pub reason: String,
}

/// The checkpoint contains only information available to the coordinator before dispatch.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Checkpoint {
    pub requests: Vec<Request>,
    pub budgets: BTreeMap<String, u32>,
    pub outgoing: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    Habitat,
    Deadline,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Decision {
    pub tick: u32,
    pub op: String,
    pub habitat: Habitat,
    pub result: Outcome,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Accepted,
    Held,
    Rejected,
    InDoubt,
}

impl Checkpoint {
    fn validate(&self) -> Result<()> {
        ensure!(self.requests.len() <= 4096, "checkpoint is too large");
        let mut ids = BTreeSet::new();
        for req in &self.requests {
            ensure!(
                !req.id.is_empty() && ids.insert(&req.id),
                "duplicate or empty operation ID"
            );
            ensure!(
                req.ready <= req.deadline && req.deadline < 65536,
                "invalid scheduling interval"
            );
            ensure!(
                req.acknowledged_after > 0,
                "acknowledgement delay must be positive"
            );
            ensure!(
                self.outgoing.contains_key(req.habitat.as_str()),
                "unregistered habitat"
            );
            let unique: BTreeSet<_> = req.roots.iter().collect();
            ensure!(unique.len() == req.roots.len(), "invalid source set");
            ensure!(
                req.roots.iter().all(|root| self.budgets.contains_key(root)),
                "unregistered source"
            );
        }
        Ok(())
    }

    pub fn reach(&self, habitat: Habitat) -> usize {
        let mut seen = BTreeSet::from([habitat.as_str()]);
        let mut pending = vec![habitat.as_str()];
        while let Some(site) = pending.pop() {
            for next in self.outgoing.get(site).into_iter().flatten() {
                if seen.insert(next) {
                    pending.push(next);
                }
            }
        }
        seen.len() - 1
    }
}

fn event(req: &Request, tick: u32, result: Outcome, reason: &str) -> Decision {
    Decision {
        tick,
        op: req.id.clone(),
        habitat: req.habitat,
        result,
        reason: reason.into(),
    }
}

/// A callback performs a real handoff or projects its result into an isolated replay.
/// Only acknowledgement of the previous wave opens the next window.
pub fn schedule(
    input: &Checkpoint,
    width: usize,
    order: Order,
    mut handoff: impl FnMut(&Request) -> Result<(Outcome, String)>,
) -> Result<Vec<Decision>> {
    input.validate()?;
    ensure!((1..=16).contains(&width), "window must be in 1..=16");
    let mut credits = input.budgets.clone();
    let mut unknown = BTreeSet::new();
    let mut pending: Vec<_> = input.requests.iter().collect();
    let mut decisions = Vec::new();
    let mut tick = 0;
    while !pending.is_empty() {
        let next = pending.iter().map(|r| r.ready).min().unwrap_or(tick);
        tick = tick.max(next);
        pending.sort_by_key(|r| {
            let reach = match order {
                Order::Habitat => input.reach(r.habitat),
                Order::Deadline => 0,
            };
            (reach, r.deadline, r.ready, &r.id)
        });
        let mut deferred = Vec::new();
        let mut occupied = 0;
        let mut next_window = tick.saturating_add(1);
        for req in pending {
            if req.ready > tick {
                deferred.push(req);
                continue;
            }
            if !req.qualified {
                decisions.push(event(req, tick, Outcome::Rejected, &req.reason));
                continue;
            }
            if req.roots.iter().any(|r| unknown.contains(r)) {
                decisions.push(event(
                    req,
                    tick,
                    Outcome::Held,
                    "previous receiver acknowledgement is unresolved",
                ));
                continue;
            }
            if req.deadline < tick || req.roots.iter().any(|root| credits[root] == 0) {
                let why = if req.deadline < tick {
                    "handoff deadline elapsed"
                } else {
                    "unresolved source budget exhausted"
                };
                decisions.push(event(req, tick, Outcome::Held, why));
                continue;
            }
            if occupied == width {
                deferred.push(req);
                continue;
            }
            let (result, reason) = handoff(req)?;
            if matches!(result, Outcome::Accepted | Outcome::InDoubt) {
                for root in &req.roots {
                    *credits.get_mut(root).expect("validated source") -= 1;
                }
                occupied += 1;
                next_window = next_window.max(tick.saturating_add(req.acknowledged_after));
                if result == Outcome::InDoubt {
                    unknown.extend(req.roots.iter().cloned());
                }
            }
            decisions.push(event(req, tick, result, &reason));
        }
        pending = deferred;
        tick = next_window;
    }
    Ok(decisions)
}

pub fn replay(input: &Checkpoint, width: usize, order: Order) -> Result<Vec<Decision>> {
    schedule(input, width, order, |_| {
        Ok((Outcome::Accepted, "projected private staging".into()))
    })
}
