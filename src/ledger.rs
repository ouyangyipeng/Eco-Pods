//! Trusted local gateway and independently durable, single-recipient registries.
//! Candidate processes receive artifact bytes and have no access to this state directory.

use crate::domain::{GraphPolicy, Habitat};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::ops::Deref;
use std::path::{Path, PathBuf};

mod audit;
mod consume;
mod custody;
mod delivery;
mod evidence;
mod graph;
mod policy;
mod probe;
mod storage;

pub use audit::{Budget, DomainHealth, Effect, Operation, Snapshot};
pub use graph::ReceivedExport;
pub use probe::{ProbeChallenge, ReadinessAttestation, ReadinessProof};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Stage,
    Publish,
    Consume,
    Shadow,
    Deliver,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stage => "stage",
            Self::Publish => "publish",
            Self::Consume => "consume",
            Self::Shadow => "shadow",
            Self::Deliver => "deliver",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrialOutcome {
    Verified,
    Failed,
    Shadow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrialRecord {
    pub version: u64,
    pub context_digest: String,
    pub evidence_digest: String,
    pub outcome: TrialOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signed<T> {
    pub body: T,
    pub signer: String,
    pub signature: String,
}

impl<T> Deref for Signed<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.body
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attestation {
    pub digest: String,
    pub habitat: Habitat,
    pub trial: TrialRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub operation: String,
    pub until: u64,
    pub digest: String,
    pub habitat: Habitat,
    pub target: String,
    pub action: Action,
    pub trial_hash: String,
    pub independent_evidence_digest: String,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermitBody {
    pub protocol: u32,
    pub tenant: String,
    pub principal: String,
    pub operation: String,
    pub digest: String,
    pub habitat: Habitat,
    pub action: Action,
    pub target: String,
    pub epoch: u64,
    pub revision: u64,
    pub roots: Vec<String>,
    pub charged_roots: Vec<String>,
    pub attestation: Signed<Attestation>,
    pub approval: Option<Signed<Approval>>,
    pub upstream: Option<PublishedEffect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryRoute>,
}

pub type Permit = Signed<PermitBody>;

impl PermitBody {
    fn source_effect(&self) -> Option<&str> {
        self.delivery
            .as_ref()
            .and_then(|route| route.path.last())
            .or_else(|| self.upstream.as_ref().map(|proof| &proof.receipt))
            .and_then(|receipt| receipt.effect_id.as_deref())
    }
}

/// Receipts are kept once per traversed edge. An embedded permit would recursively repeat
/// the complete proof at every hop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryRoute {
    pub contract: String,
    pub path: Vec<Receipt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedEffect {
    pub permit: Box<Permit>,
    pub receipt: Receipt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Applied,
    Fenced,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptBody {
    pub operation: String,
    pub habitat: Habitat,
    pub digest: String,
    pub action: Action,
    pub target: String,
    pub revision: u64,
    pub epoch: u64,
    pub recorded_at: u64,
    pub permit_hash: String,
    pub sequence: u64,
    pub previous_hash: Option<String>,
    pub disposition: Disposition,
    pub effect_id: Option<String>,
    pub source_effect_id: Option<String>,
}

pub type Receipt = Signed<ReceiptBody>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactOrigin {
    pub digest: String,
    pub parents: Vec<String>,
    pub roots: Vec<String>,
}

pub struct Ledger {
    root: PathBuf,
    receiver: Option<Habitat>,
}

const TENANT: &str = "local";
const PRINCIPAL: &str = "managed-artifact-intake";

impl Ledger {
    /// Initialize once under `state/ledger`. Existing stores are opened without CREATE.
    pub fn open(state: &Path) -> Result<Self> {
        storage::open(state, None)
    }

    pub fn open_graph(state: &Path, policy: &GraphPolicy) -> Result<Self> {
        policy.validate()?;
        storage::open(state, Some(policy))
    }

    pub fn graph_policy(&self) -> Result<Option<GraphPolicy>> {
        let role = self.receiver.as_ref().map_or("gateway", Habitat::as_str);
        storage::graph_policy(&self.reader(role)?)
    }

    pub(crate) fn graph_matches(&self, policy: &GraphPolicy) -> Result<()> {
        ensure!(
            self.graph_policy()?.as_ref() == Some(policy),
            "workflow differs from the trusted ledger enrollment"
        );
        Ok(())
    }

    pub fn open_existing(state: &Path) -> Result<Self> {
        let ledger = Self {
            root: state.join("ledger"),
            receiver: None,
        };
        ledger.reader("gateway")?;
        Ok(ledger)
    }

    /// No gateway connection or gateway signing identity is required by a receiver process.
    pub(crate) fn open_receiver(state: &Path, habitat: Habitat) -> Result<Self> {
        let ledger = Self {
            root: state.join("ledger"),
            receiver: Some(habitat),
        };
        ledger.db(habitat.as_str())?;
        Ok(ledger)
    }
}

fn check_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= 256,
        "invalid identifier length"
    );
    ensure!(
        id.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_./:@".contains(&c))
            && id.split('/').all(|part| !matches!(part, "" | "." | "..")),
        "invalid identifier"
    );
    Ok(())
}

fn check_digest(digest: &str) -> Result<()> {
    ensure!(
        digest.len() == 64
            && digest
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
        "expected lowercase SHA-256 digest"
    );
    Ok(())
}

fn check_number(n: u64) -> Result<()> {
    ensure!(
        n > 0 && n <= i64::MAX as u64,
        "version must be a positive SQLite integer"
    );
    Ok(())
}
