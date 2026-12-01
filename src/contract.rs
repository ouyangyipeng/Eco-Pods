//! Installed workflow configuration and receiver-specific checks on one immutable export.
mod json;
mod schema;
mod transplant;

use crate::catalog::hash;
use crate::domain::{GraphPolicy, Habitat};
use crate::producer::{MAX_INPUTS, MAX_OUTPUT, validate_name};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Deref;

pub(crate) use json::parse as parse_json;
pub(crate) use schema::equal as observations_equal;
pub(crate) use transplant::parse_observation;
pub use transplant::{Transplant, TransplantCase};

pub const MAX_MANIFEST: usize = 64 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    format: String,
    pub name: String,
    pub export: String,
    pub inputs: Vec<String>,
    pub budget: u32,
    pub entries: Vec<Habitat>,
    reference: Value,
    pub recipients: BTreeMap<Habitat, Recipient>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipient {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<Habitat>,
    pub checks: Vec<Check>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "transplant::present"
    )]
    pub transplant: Option<Transplant>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Check {
    Schema {
        id: String,
        path: String,
        schema: Value,
    },
    Accepts {
        id: String,
        path: String,
        instance: Value,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub id: String,
    pub passed: bool,
    /// JSON Pointer into the exported document. The empty string denotes its root.
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_path: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub passed: bool,
    pub checks: Vec<CheckResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedResult {
    pub reference: Verdict,
    pub candidate: Verdict,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assessment {
    pub workflow_digest: String,
    pub reference_digest: String,
    pub candidate_digest: String,
    pub cells: BTreeMap<Habitat, PairedResult>,
}

impl Assessment {
    pub fn qualified(&self, habitat: Habitat) -> bool {
        self.cells.get(&habitat).is_some_and(|pair| {
            pair.reference.passed
                && pair.candidate.passed
                && !pair.reference.checks.is_empty()
                && pair.reference.checks.len() == pair.candidate.checks.len()
                && pair
                    .reference
                    .checks
                    .iter()
                    .zip(&pair.candidate.checks)
                    .all(|(r, c)| r.id == c.id && r.passed && c.passed)
        })
    }
}

pub struct Workflow {
    manifest: Manifest,
    canonical: Vec<u8>,
    digest: String,
    reference_digest: String,
    reference_results: BTreeMap<Habitat, Verdict>,
}

// Expose the installed configuration to consumers without permitting mutation
// after its digest and independent reference results have been bound.
impl Deref for Workflow {
    type Target = Manifest;
    fn deref(&self) -> &Manifest {
        &self.manifest
    }
}

impl Workflow {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let value = json::parse(bytes, MAX_MANIFEST).context("invalid workflow JSON")?;
        let mut manifest: Manifest =
            serde_json::from_value(value).context("invalid workflow manifest")?;
        manifest.validate()?;
        let canonical = serde_json::to_vec(&manifest)?;
        ensure!(
            canonical.len() <= MAX_MANIFEST,
            "canonical workflow exceeds {MAX_MANIFEST} bytes"
        );
        let digest = hash(&canonical);
        manifest.graph(&digest).validate()?;
        let reference_digest = hash(&serde_json::to_vec(&manifest.reference)?);
        let mut reference_results = BTreeMap::new();
        for (&site, recipient) in &manifest.recipients {
            let baseline = recipient.evaluate(Ok(&manifest.reference));
            if let Some(check) = baseline.checks.iter().find(|c| !c.passed) {
                bail!(
                    "reference failed for {site}, check {:?}, export path {:?}: {}",
                    check.id,
                    check.path,
                    check.message
                );
            }
            reference_results.insert(site, baseline);
        }
        Ok(Self {
            manifest,
            canonical,
            digest,
            reference_digest,
            reference_results,
        })
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical
    }
    pub fn reference_digest(&self) -> &str {
        &self.reference_digest
    }
    pub fn has_transplants(&self) -> bool {
        self.manifest.format == "ecopods.workflow.v2"
    }
    pub(crate) fn reference_bytes(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&self.manifest.reference)?)
    }
    pub fn policy(&self) -> GraphPolicy {
        self.manifest.graph(&self.digest)
    }

    /// Check the declared document constraints. A v2 handoff also requires the
    /// signed, receiver-specific observations of the actual business program.
    pub fn assess(&self, candidate: &[u8]) -> Assessment {
        let document =
            json::parse(candidate, MAX_OUTPUT).map_err(|e| format!("invalid exported JSON: {e}"));
        let cells = self
            .recipients
            .iter()
            .map(|(&site, recipient)| {
                let reference = self.reference_results[&site].clone();
                let candidate = recipient.evaluate(document.as_ref().map_err(String::as_str));
                (
                    site,
                    PairedResult {
                        reference,
                        candidate,
                    },
                )
            })
            .collect();
        Assessment {
            workflow_digest: self.digest.clone(),
            reference_digest: self.reference_digest.clone(),
            candidate_digest: hash(candidate),
            cells,
        }
    }
}

impl Manifest {
    fn validate(&mut self) -> Result<()> {
        ensure!(
            matches!(
                self.format.as_str(),
                "ecopods.workflow.v1" | "ecopods.workflow.v2"
            ),
            "unsupported workflow format"
        );
        ensure!(
            !self.name.trim().is_empty()
                && self.name.len() <= 128
                && !self.name.chars().any(char::is_control),
            "workflow name must be 1–128 printable bytes"
        );
        ensure!(
            (1..=1024).contains(&self.budget),
            "workflow budget must be 1–1024"
        );
        ensure!(
            self.inputs.len() <= MAX_INPUTS,
            "workflow allows at most {MAX_INPUTS} inputs"
        );
        for name in std::iter::once(&self.export).chain(&self.inputs) {
            validate_name(name)?;
            ensure!(
                !name.bytes().any(|c| c.is_ascii_uppercase()),
                "workflow file names must be lowercase"
            );
        }
        self.inputs.sort();
        ensure!(
            self.inputs.windows(2).all(|w| w[0] != w[1]),
            "duplicate input file name"
        );
        self.entries.sort();
        let total: usize = self.recipients.values().map(|r| r.checks.len()).sum();
        ensure!(total <= 64, "workflow allows at most 64 checks in total");
        let mut case_count = 0;
        for (site, recipient) in &mut self.recipients {
            recipient.to.sort();
            recipient.validate(*site)?;
            match (&*self.format, &recipient.transplant) {
                ("ecopods.workflow.v2", Some(trial)) => {
                    trial.validate(*site)?;
                    case_count += trial.cases.len();
                }
                ("ecopods.workflow.v2", None) => bail!("missing transplant for {site} in v2"),
                (_, Some(_)) => bail!("transplant on {site} requires a v2 workflow"),
                (_, None) => {}
            }
        }
        ensure!(
            case_count <= 16,
            "workflow allows at most 16 transplant cases in total"
        );
        Ok(())
    }

    fn graph(&self, digest: &str) -> GraphPolicy {
        GraphPolicy {
            contract: digest.to_owned(),
            entries: self.entries.clone(),
            routes: self
                .recipients
                .iter()
                .map(|(&site, r)| (site, r.to.clone()))
                .collect(),
        }
    }
}

impl Recipient {
    fn validate(&self, site: Habitat) -> Result<()> {
        ensure!(
            (1..=16).contains(&self.checks.len()),
            "{site} must have 1–16 checks"
        );
        let mut ids = BTreeSet::new();
        for check in &self.checks {
            let (id, path) = check.id_and_path();
            validate_name(id).with_context(|| format!("invalid check id on {site}"))?;
            ensure!(ids.insert(id), "duplicate check id {id:?} on {site}");
            ensure!(
                json::valid_pointer(path),
                "invalid JSON Pointer on {site} check {id:?}"
            );
        }
        Ok(())
    }

    fn evaluate(&self, document: Result<&Value, &str>) -> Verdict {
        let checks: Vec<_> = self
            .checks
            .iter()
            .map(|check| check.evaluate(document))
            .collect();
        Verdict {
            passed: !checks.is_empty() && checks.iter().all(|r| r.passed),
            checks,
        }
    }
}

impl Check {
    fn id_and_path(&self) -> (&str, &str) {
        match self {
            Self::Schema { id, path, .. } | Self::Accepts { id, path, .. } => (id, path),
        }
    }

    fn evaluate(&self, document: Result<&Value, &str>) -> CheckResult {
        let (id, path) = self.id_and_path();
        let mut result = CheckResult {
            id: id.into(),
            path: path.into(),
            instance_path: None,
            passed: false,
            message: String::new(),
        };
        let value = match document.and_then(|v| {
            v.pointer(path)
                .ok_or("JSON Pointer is missing from the export")
        }) {
            Ok(value) => value,
            Err(message) => {
                result.message = message.into();
                return result;
            }
        };
        let (outcome, success) = match self {
            Self::Schema { schema, .. } => (
                schema::check(schema, value),
                "export matches recipient schema",
            ),
            Self::Accepts { instance, .. } => (
                schema::check(value, instance),
                "exported schema accepts consumer fixture",
            ),
        };
        match outcome {
            Ok(()) => {
                result.passed = true;
                result.message = success.into();
            }
            Err(failure) => {
                match self {
                    Self::Schema { .. } => {
                        if let Some(instance_path) = failure.instance_path {
                            result.path.push_str(&instance_path);
                        } else {
                            result.message =
                                format!("invalid recipient schema at {:?}: ", failure.schema_path);
                        }
                    }
                    Self::Accepts { .. } => {
                        result.path.push_str(&failure.schema_path);
                        result.instance_path = failure.instance_path;
                    }
                }
                result.message.push_str(&failure.message);
            }
        }
        result
    }
}
