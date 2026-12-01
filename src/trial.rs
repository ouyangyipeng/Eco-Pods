//! Fixed, receiver-scoped replay of an immutable build-index job.
mod artifact;
pub(crate) mod openshell;

use crate::domain::Habitat;
use anyhow::{Result, bail, ensure};
pub use artifact::Artifact;
use artifact::Program;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::str::FromStr;

const DEFAULT_BUILDS: &[u32] = &[41, 43, 42];
const CONTRACT: &[u8] = b"ecopods.build-index/v1: review appends distinct completed builds in arrival order; preview preserves its archive and points to the highest completed build after every event";
const TOPOLOGY: &[u8] = b"ecopods.topology/v1: isolated trial -> review or preview; no inter-cell edges, external receivers, or credentials";
const DECLARATIVE_POLICY: &[u8] = b"ecopods.declarative/v1: typed manifest only; at most 32 events; no code, I/O, or external effects";
const DECLARATIVE_RUNTIME: &str = "bounded-manifest-interpreter/v1";

pub(super) fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    #[serde(rename = "declarative")]
    Declarative,
    #[serde(rename = "openshell")]
    OpenShell,
}

impl FromStr for Backend {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "declarative" => Ok(Self::Declarative),
            "openshell" => Ok(Self::OpenShell),
            _ => bail!("unknown trial backend {s:?}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Reference,
    Candidate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub build: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub archive: Vec<u32>,
    pub latest: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrialStep {
    pub event: Event,
    pub before: State,
    pub after: State,
    pub expected: State,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellStatus {
    Passed,
    Failed,
    #[default]
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrialCell {
    pub role: Role,
    pub habitat: Habitat,
    pub artifact_digest: String,
    pub passed: bool,
    #[serde(default)]
    pub status: CellStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub trace: Vec<TrialStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrialReport {
    pub schema: String,
    pub backend: Backend,
    pub runtime: String,
    pub candidate_digest: String,
    pub reference_digest: String,
    pub baseline_job_digest: String,
    pub checkpoint_digest: String,
    pub events: Vec<Event>,
    pub events_digest: String,
    pub contract_digest: String,
    pub policy_digest: String,
    pub topology_digest: String,
    pub cells: Vec<TrialCell>,
}

impl TrialReport {
    pub fn qualified(&self, habitat: Habitat) -> bool {
        if !self.bindings_current().unwrap_or(false) {
            return false;
        }
        [Role::Reference, Role::Candidate].into_iter().all(|role| {
            let mut cells = self
                .cells
                .iter()
                .filter(|c| c.habitat == habitat && c.role == role);
            let digest = match role {
                Role::Reference => &self.reference_digest,
                Role::Candidate => &self.candidate_digest,
            };
            cells.next().is_some_and(|c| {
                c.artifact_digest == *digest
                    && c.passed
                    && c.status == CellStatus::Passed
                    && valid_trace(habitat, &self.events, &c.trace)
            }) && cells.next().is_none()
        })
    }

    pub fn digest(&self) -> Result<String> {
        Ok(sha256(&serde_json::to_vec(self)?))
    }

    pub fn standard_evidence(&self) -> bool {
        self.bindings_current().unwrap_or(false)
            && self
                .events
                .iter()
                .map(|event| event.build)
                .eq(DEFAULT_BUILDS.iter().copied())
    }

    pub fn bindings_current(&self) -> Result<bool> {
        let runtime_current = match self.backend {
            Backend::Declarative => self.runtime == DECLARATIVE_RUNTIME,
            Backend::OpenShell => openshell::DRIVERS
                .iter()
                .any(|driver| self.runtime == openshell::identity(driver)),
        };
        Ok(runtime_current
            && self.schema == "ecopods.trial.v1"
            && self.cells.len() == 4
            && Habitat::ALL.iter().all(|h| {
                [Role::Reference, Role::Candidate].iter().all(|r| {
                    self.cells
                        .iter()
                        .filter(|c| c.habitat == *h && c.role == *r)
                        .count()
                        == 1
                })
            })
            && (1..=32).contains(&self.events.len())
            && self.events.iter().all(|e| e.build > 0)
            && self.reference_digest == Artifact::reference().digest()
            && self.baseline_job_digest == sha256(artifact::BASE_JOB.as_bytes())
            && self.checkpoint_digest == digest_value(&checkpoint())?
            && self.events_digest == digest_value(&self.events)?
            && self.contract_digest == sha256(CONTRACT)
            && self.policy_digest == self.backend.policy_digest()
            && self.topology_digest == topology_digest()?)
    }
}

impl Backend {
    fn policy_digest(self) -> String {
        sha256(match self {
            Self::Declarative => DECLARATIVE_POLICY,
            Self::OpenShell => openshell::POLICY,
        })
    }
}

fn digest_value<T: Serialize>(value: &T) -> Result<String> {
    Ok(sha256(&serde_json::to_vec(value)?))
}

fn topology_digest() -> Result<String> {
    digest_value(&(TOPOLOGY, crate::domain::default_topology()))
}

pub fn run(candidate: &Artifact, backend: Backend) -> Result<TrialReport> {
    run_events(candidate, backend, DEFAULT_BUILDS)
}

pub fn run_events(candidate: &Artifact, backend: Backend, builds: &[u32]) -> Result<TrialReport> {
    ensure!(
        (1..=32).contains(&builds.len()) && builds.iter().all(|b| *b > 0),
        "expected 1–32 positive build numbers"
    );
    let events: Vec<_> = builds.iter().map(|&build| Event { build }).collect();
    let reference = Artifact::reference();
    let shell = match backend {
        Backend::Declarative => {
            ensure!(
                matches!(candidate.program, Program::Manifest(_)),
                "executable artifacts require --backend openshell"
            );
            None
        }
        Backend::OpenShell => Some(openshell::OpenShell::connect()?),
    };
    let mut cells = Vec::with_capacity(4);
    for (role, artifact) in [(Role::Reference, &reference), (Role::Candidate, candidate)] {
        for habitat in Habitat::ALL {
            let observation = match (&shell, &artifact.program) {
                (Some(runtime), _) => runtime
                    .replay(artifact, habitat, &events)
                    .unwrap_or_else(|error| Observation::unavailable(Vec::new(), error)),
                (None, Program::Manifest(manifest)) => replay(habitat, &events, |e, s| {
                    Ok(manifest.action(habitat, e.build, s.latest))
                }),
                _ => bail!("declarative backend accepts manifests only"),
            };
            cells.push(observation.cell(role, habitat, artifact, &events));
        }
    }
    let runtime = shell.map_or_else(|| DECLARATIVE_RUNTIME.into(), |runtime| runtime.identity);
    Ok(TrialReport {
        schema: "ecopods.trial.v1".into(),
        backend,
        runtime,
        candidate_digest: candidate.digest().into(),
        reference_digest: reference.digest().into(),
        baseline_job_digest: sha256(artifact::BASE_JOB.as_bytes()),
        checkpoint_digest: digest_value(&checkpoint())?,
        events_digest: digest_value(&events)?,
        events,
        contract_digest: sha256(CONTRACT),
        policy_digest: backend.policy_digest(),
        topology_digest: topology_digest()?,
        cells,
    })
}

fn checkpoint() -> State {
    State {
        archive: vec![40],
        latest: 40,
    }
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Archive(u32),
    Point(u32),
    Hold,
    Invalid,
    JobFailed(u8),
}

struct Observation {
    trace: Vec<TrialStep>,
    unavailable: Option<String>,
}

impl Observation {
    fn unavailable(trace: Vec<TrialStep>, problem: anyhow::Error) -> Self {
        // All execution errors originate in the host adapter. Guest stderr never enters this string.
        let reason = format!("{problem:#}").chars().take(240).collect();
        Self {
            trace,
            unavailable: Some(reason),
        }
    }

    fn cell(
        self,
        role: Role,
        habitat: Habitat,
        artifact: &Artifact,
        events: &[Event],
    ) -> TrialCell {
        let (status, reason) = if let Some(reason) = self.unavailable {
            (CellStatus::Unavailable, Some(reason))
        } else if valid_trace(habitat, events, &self.trace) {
            (CellStatus::Passed, None)
        } else {
            (
                CellStatus::Failed,
                self.trace.iter().find_map(|s| s.reason.clone()),
            )
        };
        TrialCell {
            role,
            habitat,
            artifact_digest: artifact.digest().into(),
            passed: status == CellStatus::Passed,
            status,
            reason,
            trace: self.trace,
        }
    }
}

fn replay(
    habitat: Habitat,
    events: &[Event],
    mut next: impl FnMut(Event, &State) -> Result<Action>,
) -> Observation {
    let mut state = checkpoint();
    let mut expected = checkpoint();
    let mut trace = Vec::with_capacity(events.len());
    for &event in events {
        let before = state.clone();
        let action = match next(event, &before) {
            Ok(action) => action,
            Err(error) => return Observation::unavailable(trace, error),
        };
        let action_problem = match (habitat, action) {
            (Habitat::Review, Action::Archive(build)) if build == event.build => {
                if !state.archive.contains(&build) {
                    state.archive.push(build);
                }
                None
            }
            (Habitat::Preview, Action::Point(build)) if build == event.build => {
                state.latest = build;
                None
            }
            (_, Action::Hold) => None,
            (_, Action::JobFailed(code)) => Some(format!("job exited with status {code}")),
            _ => Some("job returned an invalid receiver action".into()),
        };
        update_expected(habitat, event, &mut expected);
        let reason = action_problem
            .or_else(|| (state != expected).then(|| "receiver state differs from contract".into()));
        trace.push(TrialStep {
            event,
            before,
            passed: reason.is_none(),
            reason,
            after: state.clone(),
            expected: expected.clone(),
        });
    }
    Observation {
        trace,
        unavailable: None,
    }
}

fn update_expected(habitat: Habitat, event: Event, state: &mut State) {
    match habitat {
        Habitat::Review if !state.archive.contains(&event.build) => state.archive.push(event.build),
        Habitat::Preview => state.latest = state.latest.max(event.build),
        _ => {}
    }
}

fn valid_trace(habitat: Habitat, events: &[Event], trace: &[TrialStep]) -> bool {
    let mut expected = checkpoint();
    Habitat::ALL.contains(&habitat)
        && (1..=32).contains(&events.len())
        && trace.len() == events.len()
        && trace.iter().zip(events).all(|(step, &event)| {
            if !step.passed || step.event != event || step.before != expected {
                return false;
            }
            update_expected(habitat, event, &mut expected);
            step.expected == expected && step.after == expected
        })
}
