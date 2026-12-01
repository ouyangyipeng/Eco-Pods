use anyhow::{Result, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

pub fn default_topology() -> BTreeMap<String, Vec<String>> {
    BTreeMap::from([
        ("review".into(), Vec::new()),
        ("preview".into(), vec!["review".into()]),
    ])
}

/// A receiver identity is also a directory name and the signer of its receipts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Habitat {
    Review,
    Preview,
    Named(HabitatName),
}

impl Habitat {
    pub const ALL: [Self; 2] = [Self::Review, Self::Preview];

    pub fn as_str(&self) -> &str {
        match self {
            Self::Review => "review",
            Self::Preview => "preview",
            Self::Named(name) => name.as_str(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct HabitatName([u8; 32]);

impl HabitatName {
    fn as_str(&self) -> &str {
        let end = self.0.iter().position(|c| *c == 0).unwrap_or(self.0.len());
        std::str::from_utf8(&self.0[..end]).expect("habitat contains only validated ASCII")
    }
}

impl Ord for Habitat {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl PartialOrd for Habitat {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl FromStr for Habitat {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let bytes = value.as_bytes();
        ensure!(
            (1..=32).contains(&bytes.len())
                && bytes[0].is_ascii_lowercase()
                && bytes
                    .iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
                && !value.ends_with('-')
                && !value.contains("--"),
            "habitat must be a lowercase ASCII slug of 1 to 32 characters"
        );
        ensure!(
            !matches!(value, "gateway" | "verifier" | "approver"),
            "habitat conflicts with a reserved signing identity"
        );
        Ok(match value {
            "review" => Self::Review,
            "preview" => Self::Preview,
            _ => {
                let mut slug = [0; 32];
                slug[..bytes.len()].copy_from_slice(bytes);
                Self::Named(HabitatName(slug))
            }
        })
    }
}

impl fmt::Display for Habitat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for HabitatName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl Serialize for Habitat {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Habitat {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphPolicy {
    pub contract: String,
    pub entries: Vec<Habitat>,
    pub routes: BTreeMap<Habitat, Vec<Habitat>>,
}

impl GraphPolicy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.contract.len() == 64
                && self
                    .contract
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            "contract must be a lowercase SHA-256 digest"
        );
        ensure!(
            (1..=64).contains(&self.routes.len()),
            "a workflow needs 1 to 64 habitats"
        );
        let entries: BTreeSet<_> = self.entries.iter().copied().collect();
        ensure!(
            !entries.is_empty()
                && entries.len() == self.entries.len()
                && entries.iter().all(|h| self.routes.contains_key(h)),
            "workflow entries must be distinct registered habitats"
        );
        let mut incoming: BTreeMap<_, usize> = self.routes.keys().map(|h| (*h, 0)).collect();
        for targets in self.routes.values() {
            let unique: BTreeSet<_> = targets.iter().collect();
            ensure!(unique.len() == targets.len(), "duplicate workflow route");
            for target in targets {
                let count = incoming.get_mut(target).ok_or_else(|| {
                    anyhow::anyhow!("route names an unregistered habitat {target}")
                })?;
                *count += 1;
            }
        }
        let mut ready: Vec<_> = incoming
            .iter()
            .filter(|(_, n)| **n == 0)
            .map(|(h, _)| *h)
            .collect();
        ensure!(
            ready.iter().all(|h| entries.contains(h)),
            "a habitat without incoming routes must be a declared entry"
        );
        let mut visited = 0;
        while let Some(h) = ready.pop() {
            visited += 1;
            for next in &self.routes[&h] {
                let count = incoming.get_mut(next).expect("registered route");
                *count -= 1;
                if *count == 0 {
                    ready.push(*next);
                }
            }
        }
        ensure!(
            visited == self.routes.len(),
            "workflow routes contain a cycle"
        );
        Ok(())
    }
}
