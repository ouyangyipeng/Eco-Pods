//! Host-side observations of the same receiver program on reference and candidate bytes.
use crate::catalog::hash;
use crate::contract::{
    Transplant, TransplantCase, Workflow, observations_equal, parse_observation,
};
use crate::domain::Habitat;
use crate::producer::{self, Produced};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const FORMAT: &str = "ecopods.transplant.v1";
pub(super) const EXAMPLE_RUNTIME: &str = "ecopods.local-example.v1";

// A measured failure of the reference establishes that the habitat needs attention.
// Missing evidence elsewhere still rules out accepting the candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Verdict {
    Adapted,
    Incompatible,
    Unavailable,
    HabitatUnready,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Report {
    format: String,
    habitat: Habitat,
    workflow_digest: String,
    program_sha256: String,
    reference_sha256: String,
    candidate_sha256: String,
    runtime: String,
    pub(crate) priority: Vec<String>,
    cases: Vec<CaseResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseResult {
    id: String,
    input_sha256: String,
    expect: Value,
    reference: Arm,
    candidate: Arm,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Arm {
    Observed {
        sandbox: String,
        observation: Value,
        binding: String,
    },
    Unavailable {
        #[serde(skip_serializing_if = "Option::is_none")]
        sandbox: Option<String>,
        reason: String,
        binding: String,
    },
    NotRun {},
}

impl Arm {
    fn matches(&self, expected: &Value) -> Option<bool> {
        match self {
            Self::Observed { observation, .. } => Some(observations_equal(observation, expected)),
            _ => None,
        }
    }

    fn sandbox(&self) -> Option<&str> {
        match self {
            Self::Observed { sandbox, .. } => Some(sandbox),
            Self::Unavailable { sandbox, .. } => sandbox.as_deref(),
            Self::NotRun {} => None,
        }
    }
}

impl CaseResult {
    fn verdict(&self) -> Verdict {
        match (
            self.reference.matches(&self.expect),
            self.candidate.matches(&self.expect),
        ) {
            (Some(false), _) => Verdict::HabitatUnready,
            (None, _) | (_, None) => Verdict::Unavailable,
            (_, Some(false)) => Verdict::Incompatible,
            (Some(true), Some(true)) => Verdict::Adapted,
        }
    }

    fn not_run(&self) -> bool {
        matches!(
            (&self.reference, &self.candidate),
            (Arm::NotRun {}, Arm::NotRun {})
        )
    }
}

fn specification(workflow: &Workflow, site: Habitat) -> Result<&Transplant> {
    workflow
        .recipients
        .get(&site)
        .and_then(|r| r.transplant.as_ref())
        .with_context(|| format!("no transplant configured for {site}"))
}

pub(super) fn run(
    workflow: &Workflow,
    site: Habitat,
    program: &[u8],
    candidate: &[u8],
    priority: &[String],
) -> Result<Report> {
    run_cells(
        workflow,
        site,
        program,
        candidate,
        priority,
        &producer::runtime_identity(),
        |artifact, case| {
            let inputs = BTreeMap::from([
                ("artifact.json".into(), artifact.to_owned()),
                ("case.json".into(), case.to_owned()),
            ]);
            producer::run(program, &inputs, "observation.json")
        },
    )
}

pub(super) fn run_example(
    workflow: &Workflow,
    site: Habitat,
    program: &[u8],
    candidate: &[u8],
    priority: &[String],
    observe: impl FnMut(&[u8], &[u8]) -> Result<Produced>,
) -> Result<Report> {
    run_cells(
        workflow,
        site,
        program,
        candidate,
        priority,
        EXAMPLE_RUNTIME,
        observe,
    )
}

fn run_cells(
    workflow: &Workflow,
    site: Habitat,
    program: &[u8],
    candidate: &[u8],
    priority: &[String],
    runtime: &str,
    mut observe: impl FnMut(&[u8], &[u8]) -> Result<Produced>,
) -> Result<Report> {
    let config = specification(workflow, site)?;
    ensure!(
        hash(program) == config.sha256,
        "receiver program digest mismatch for {site}"
    );
    let reference = workflow.reference_bytes()?;
    let mut report = Report {
        format: FORMAT.into(),
        habitat: site,
        workflow_digest: workflow.digest().into(),
        program_sha256: config.sha256.clone(),
        reference_sha256: workflow.reference_digest().into(),
        candidate_sha256: hash(candidate),
        runtime: runtime.into(),
        priority: priority.to_vec(),
        cases: Vec::new(),
    };
    let mut outcome = Verdict::Adapted;
    for spec in config.ordered_cases(priority)? {
        let cell = Cell::new(&report, spec)?;
        let (reference_arm, candidate_arm) = if outcome == Verdict::Incompatible {
            (Arm::NotRun {}, Arm::NotRun {})
        } else {
            let baseline = cell.observe(Side::Reference, observe(&reference, &cell.input))?;
            let change = cell.observe(Side::Candidate, observe(candidate, &cell.input))?;
            (baseline, change)
        };
        let row = CaseResult {
            id: spec.id.clone(),
            input_sha256: cell.input_sha256,
            expect: spec.expect.clone(),
            reference: reference_arm,
            candidate: candidate_arm,
        };
        if !row.not_run() {
            outcome = outcome.max(row.verdict());
        }
        report.cases.push(row);
    }
    report.validate_for(workflow, site, candidate, runtime)?;
    Ok(report)
}

impl Report {
    pub(crate) fn validate(
        &self,
        workflow: &Workflow,
        site: Habitat,
        candidate: &[u8],
    ) -> Result<()> {
        self.validate_for(workflow, site, candidate, &producer::runtime_identity())
    }

    pub(super) fn validate_recorded(
        &self,
        workflow: &Workflow,
        site: Habitat,
        candidate: &[u8],
        recorded_runtime: &str,
    ) -> Result<()> {
        ensure!(
            recorded_runtime.starts_with("openshell/"),
            "a local example cannot authorize or attest a sandbox export"
        );
        self.validate_for(workflow, site, candidate, recorded_runtime)
    }

    fn validate_for(
        &self,
        workflow: &Workflow,
        site: Habitat,
        candidate: &[u8],
        runtime: &str,
    ) -> Result<()> {
        let config = specification(workflow, site)?;
        ensure!(
            self.format == FORMAT
                && self.habitat == site
                && self.workflow_digest == workflow.digest()
                && self.program_sha256 == config.sha256
                && self.reference_sha256 == workflow.reference_digest()
                && self.candidate_sha256 == hash(candidate)
                && self.runtime == runtime,
            "transplant does not bind this workflow, habitat, runtime and artifact pair"
        );
        let cases = config.ordered_cases(&self.priority)?;
        ensure!(
            self.cases.len() == cases.len(),
            "incomplete transplant case list for {site}"
        );
        let mut instances = BTreeSet::new();
        for name in self.sandboxes() {
            ensure!(
                valid_instance(runtime, name) && instances.insert(name),
                "invalid or reused transplant instance"
            );
        }
        let mut outcome = Verdict::Adapted;
        for (row, spec) in self.cases.iter().zip(cases) {
            let cell = Cell::new(self, spec)?;
            ensure!(
                row.id == spec.id
                    && row.input_sha256 == cell.input_sha256
                    && row.expect == spec.expect,
                "transplant case does not match the installed schedule on {site}"
            );
            if outcome == Verdict::Incompatible {
                ensure!(
                    row.not_run(),
                    "unexpected measurement after stopping at an incompatible case"
                );
                continue;
            }
            cell.verify(Side::Reference, &row.reference)?;
            cell.verify(Side::Candidate, &row.candidate)?;
            outcome = outcome.max(row.verdict());
        }
        Ok(())
    }

    pub(crate) fn verdict(&self) -> Verdict {
        if self.cases.is_empty() {
            return Verdict::Unavailable;
        }
        self.cases.iter().fold(Verdict::Adapted, |outcome, row| {
            if outcome == Verdict::Incompatible && row.not_run() {
                outcome
            } else {
                outcome.max(row.verdict())
            }
        })
    }

    pub(crate) fn failed_case(&self) -> Option<&str> {
        if self.verdict() != Verdict::Incompatible {
            return None;
        }
        self.cases
            .iter()
            .find(|c| c.verdict() == Verdict::Incompatible)
            .map(|c| c.id.as_str())
    }

    pub(crate) fn case_matches(&self) -> Value {
        Value::Object(
            self.cases
                .iter()
                .map(|c| {
                    (
                        c.id.clone(),
                        json!({
                            "reference": c.reference.matches(&c.expect),
                            "candidate": c.candidate.matches(&c.expect),
                        }),
                    )
                })
                .collect(),
        )
    }

    pub(crate) fn sandboxes(&self) -> impl Iterator<Item = &str> {
        self.cases
            .iter()
            .flat_map(|c| [&c.reference, &c.candidate])
            .filter_map(Arm::sandbox)
    }
}

fn valid_instance(runtime: &str, name: &str) -> bool {
    if runtime == EXAMPLE_RUNTIME {
        return name
            .strip_prefix("local-example-")
            .is_some_and(|s| s.parse::<u64>().is_ok_and(|n| n > 0 && n.to_string() == s));
    }
    name.strip_prefix("ep-").is_some_and(|s| {
        s.len() == 16
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Side {
    Reference,
    Candidate,
}

struct Cell<'a> {
    report: &'a Report,
    spec: &'a TransplantCase,
    input: Vec<u8>,
    input_sha256: String,
}

impl<'a> Cell<'a> {
    fn new(report: &'a Report, spec: &'a TransplantCase) -> Result<Self> {
        let input = serde_json::to_vec(&spec.input)?;
        let input_sha256 = hash(&input);
        Ok(Self {
            report,
            spec,
            input,
            input_sha256,
        })
    }

    fn binding<T: Serialize + ?Sized>(
        &self,
        side: Side,
        status: &str,
        sandbox: Option<&str>,
        data: &T,
    ) -> Result<String> {
        let pair = self.report;
        Ok(hash(&serde_json::to_vec(&(
            FORMAT,
            &pair.workflow_digest,
            pair.habitat,
            &pair.program_sha256,
            &pair.runtime,
            &pair.reference_sha256,
            &pair.candidate_sha256,
            &self.spec.id,
            &self.input_sha256,
            side,
            status,
            sandbox,
            data,
        ))?))
    }

    fn observe(&self, side: Side, execution: Result<Produced>) -> Result<Arm> {
        let (sandbox, problem) = match execution {
            Ok(output) => {
                ensure!(
                    output.runtime == self.report.runtime,
                    "unexpected observation runtime"
                );
                match parse_observation(&output.bytes) {
                    Ok(observation) => {
                        let binding =
                            self.binding(side, "observed", Some(&output.sandbox), &observation)?;
                        return Ok(Arm::Observed {
                            sandbox: output.sandbox,
                            observation,
                            binding,
                        });
                    }
                    Err(error) => (
                        Some(output.sandbox),
                        format!("invalid observation.json: {error}"),
                    ),
                }
            }
            Err(error) => (None, format!("execution unavailable: {error:#}")),
        };
        // Executor faults can precede VM allocation. Only successful collection
        // returns an independently known instance, even if its JSON is unusable.
        let reason: String = problem
            .chars()
            .take(256)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let binding = self.binding(side, "unavailable", sandbox.as_deref(), &reason)?;
        Ok(Arm::Unavailable {
            sandbox,
            reason,
            binding,
        })
    }

    fn verify(&self, side: Side, arm: &Arm) -> Result<()> {
        let (claimed, computed) = match arm {
            Arm::Observed {
                sandbox,
                observation,
                binding,
            } => {
                parse_observation(&serde_json::to_vec(observation)?)?;
                (
                    binding,
                    self.binding(side, "observed", Some(sandbox), observation)?,
                )
            }
            Arm::Unavailable {
                sandbox,
                reason,
                binding,
            } => {
                ensure!(
                    !reason.trim().is_empty()
                        && reason.chars().count() <= 256
                        && !reason.chars().any(char::is_control),
                    "invalid observation diagnostic"
                );
                (
                    binding,
                    self.binding(side, "unavailable", sandbox.as_deref(), reason)?,
                )
            }
            Arm::NotRun {} => bail!("missing transplant measurement for {:?}", self.spec.id),
        };
        ensure!(
            *claimed == computed,
            "incorrect transplant measurement binding for {:?}",
            self.spec.id
        );
        Ok(())
    }
}
