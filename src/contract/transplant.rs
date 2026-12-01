use super::json;
use crate::domain::Habitat;
use crate::producer::validate_name;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

const MAX_VALUE_BYTES: usize = 4 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transplant {
    pub program: String,
    pub sha256: String,
    pub cases: Vec<TransplantCase>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransplantCase {
    pub id: String,
    pub input: Value,
    pub expect: Value,
}

// A missing field preserves the v1 wire format. An explicit null is a malformed
// program declaration under either version.
pub(super) fn present<'de, D: Deserializer<'de>>(
    decoder: D,
) -> Result<Option<Transplant>, D::Error> {
    Transplant::deserialize(decoder).map(Some)
}

impl Transplant {
    pub(crate) fn case_inputs(&self) -> std::collections::BTreeMap<&str, &Value> {
        self.cases
            .iter()
            .map(|case| (case.id.as_str(), &case.input))
            .collect()
    }
    pub(super) fn validate(&self, site: Habitat) -> Result<()> {
        validate_name(&self.program).with_context(|| format!("invalid program name on {site}"))?;
        ensure!(
            self.sha256.len() == 64
                && self
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{site} requires a lowercase program SHA-256"
        );
        ensure!(
            (1..=8).contains(&self.cases.len()),
            "{site} must have 1–8 transplant cases"
        );
        let mut ids = BTreeSet::new();
        for case in &self.cases {
            validate_name(&case.id).with_context(|| format!("invalid case id on {site}"))?;
            ensure!(
                ids.insert(&case.id),
                "duplicate case id {:?} on {site}",
                case.id
            );
            for (name, value) in [("input", &case.input), ("expect", &case.expect)] {
                parse_observation(&serde_json::to_vec(value)?)
                    .with_context(|| format!("invalid {name} on {site} case {:?}", case.id))?;
            }
        }
        Ok(())
    }

    pub(crate) fn ordered_cases(&self, priority: &[String]) -> Result<Vec<&TransplantCase>> {
        let mut ordered = Vec::with_capacity(self.cases.len());
        let mut promoted = BTreeSet::new();
        for id in priority {
            ensure!(
                promoted.insert(id.as_str()),
                "duplicate priority case {id:?}"
            );
            ordered.push(
                self.cases
                    .iter()
                    .find(|case| case.id == *id)
                    .with_context(|| format!("unknown priority case {id:?}"))?,
            );
        }
        ordered.extend(
            self.cases
                .iter()
                .filter(|case| !promoted.contains(case.id.as_str())),
        );
        Ok(ordered)
    }
}

pub(crate) fn parse_observation(bytes: &[u8]) -> Result<Value> {
    let value = json::parse_limited(bytes, MAX_VALUE_BYTES, 24, 256)?;
    ensure!(
        serde_json::to_vec(&value)?.len() <= MAX_VALUE_BYTES,
        "canonical JSON exceeds {MAX_VALUE_BYTES} bytes"
    );
    Ok(value)
}
