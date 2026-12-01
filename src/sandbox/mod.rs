//! Trusted host entry points for running a job and releasing its declared output.
mod command;
mod demo;
mod inspect;
mod job;
mod recovery;
mod selection;
pub(crate) mod transplant;

use crate::catalog::{Catalog, hash, private_dir};
use crate::contract::{MAX_MANIFEST, Workflow};
use crate::domain::Habitat;
use crate::ledger::{Disposition, Ledger, Permit, Receipt};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub(crate) use command::handle;
pub(crate) use demo::demo;
pub(crate) use inspect::explain;
pub(crate) use recovery::recovery_sample;

const MANIFEST: &str = "installed-workflow.json";
const MAX_CONTENT: usize = crate::producer::MAX_OUTPUT;

pub(crate) fn installed(state: &Path) -> Result<bool> {
    if state.join(MANIFEST).try_exists()? {
        return Ok(true);
    }
    if !state.join("ledger").try_exists()? {
        return Ok(false);
    }
    Ok(Ledger::open_existing(state)?.graph_policy()?.is_some())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    received: Option<Origin>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Origin {
    export: String,
    receiver: Habitat,
    effect: String,
    receipt: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    format: String,
    contract: String,
    run: String,
    program: String,
    inputs: BTreeMap<String, Input>,
    output: String,
    content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    runtime: String,
    sandbox: String,
}

struct Sandbox {
    catalog: Catalog,
    ledger: Ledger,
    workflow: Workflow,
}

fn bounded_file(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= limit as u64,
        "expected a regular file of at most {limit} bytes: {}",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "file grew beyond the size limit");
    Ok(bytes)
}

fn sha(value: &str) -> Result<()> {
    ensure!(
        value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "expected a SHA-256 digest"
    );
    Ok(())
}

fn object(state: &Path, digest: &str) -> Result<Vec<u8>> {
    sha(digest)?;
    let data = bounded_file(&state.join("objects").join(digest), MAX_CONTENT)?;
    ensure!(
        hash(&data) == digest,
        "stored object failed content verification"
    );
    Ok(data)
}

impl Sandbox {
    fn open(state: &Path, write: bool) -> Result<Self> {
        let ledger = Ledger::open_existing(state)?;
        let workflow = load_workflow(state, &ledger)?;
        let catalog = Catalog::open(state, write)?;
        Ok(Self {
            catalog,
            ledger,
            workflow,
        })
    }

    fn envelope(&self, id: &str) -> Result<Export> {
        let envelope: Export = serde_json::from_slice(&object(&self.catalog.state, id)?)?;
        ensure!(
            envelope.format == "ecopods.export.v1"
                && envelope.contract == self.workflow.digest()
                && envelope.output == self.workflow.export,
            "export does not belong to this workflow"
        );
        sha(&envelope.content)?;
        Ok(envelope)
    }

    fn evidence(&self, id: &str) -> Result<(Export, crate::contract::Assessment, String)> {
        let envelope = self.envelope(id)?;
        let bytes = envelope.read_content(&self.catalog.state)?;
        let assessment = self.workflow.assess(&bytes);
        let key = hash(&serde_json::to_vec(&assessment)?);
        Ok((envelope, assessment, key))
    }

    fn deliver(
        &self,
        id: &str,
        site: Habitat,
        operation: &str,
        upstream: Option<&str>,
    ) -> Result<Receipt> {
        if let Some(old) = self.ledger.lookup(operation)? {
            let source = old
                .delivery
                .as_ref()
                .and_then(|route| route.path.last())
                .and_then(|r| r.effect_id.as_deref());
            ensure!(
                old.action == crate::ledger::Action::Deliver
                    && old.digest == id
                    && old.habitat == site
                    && source == upstream,
                "operation ID is bound to a different handoff"
            );
            if let Some(receipt) = self.ledger.reconcile(operation)? {
                ensure!(
                    receipt.disposition == Disposition::Applied,
                    "operation was fenced without an effect"
                );
                return Ok(receipt);
            }
        }
        let (export, assessment, evidence) = self.evidence(id)?;
        ensure!(
            export.runtime == crate::producer::runtime_identity(),
            "producer configuration changed; run the job with a new ID before a new delivery"
        );
        ensure!(
            assessment.qualified(site),
            "export does not meet the receiving contract for {site}"
        );
        let checked = selection::decision(self, id, site, &export, &assessment, &evidence)?;
        ensure!(
            checked.outcome == crate::ledger::TrialOutcome::Verified,
            "receiver {site} held the export after its trial"
        );
        let permit = self
            .ledger
            .reserve_delivery(operation, id, site, &checked.key, upstream)?;
        let receipt = crate::transport::deliver(&self.catalog, &permit)?;
        self.ledger.settle(&receipt)?;
        ensure!(
            receipt.disposition == Disposition::Applied,
            "receiver fenced this operation without an effect"
        );
        Ok(receipt)
    }
}

impl Export {
    fn read_content(&self, state: &Path) -> Result<Vec<u8>> {
        let bytes = object(state, &self.content)?;
        ensure!(
            self.size.is_none_or(|n| n == bytes.len() as u64),
            "export length does not match its envelope"
        );
        Ok(bytes)
    }
}

pub(crate) fn receive(state: &Path, ledger: &Ledger, site: Habitat, p: &Permit) -> Result<Receipt> {
    // All inputs needed by this child are public contract/evidence data and its own
    // receiver store. It never needs to open the gateway or use a producer credential.
    let workflow = load_workflow(state, ledger)?;
    let envelope: Export = serde_json::from_slice(&object(state, &p.digest)?)?;
    ensure!(
        envelope.format == "ecopods.export.v1"
            && envelope.contract == workflow.digest()
            && envelope.output == workflow.export,
        "export/contract mismatch at receiver"
    );
    let bytes = envelope.read_content(state)?;
    if ledger.receipt(site, &p.operation)?.is_none() {
        ensure!(
            envelope.runtime == crate::producer::runtime_identity(),
            "producer configuration is no longer current"
        );
    }
    let evidence = workflow.assess(&bytes);
    let static_key = hash(&serde_json::to_vec(&evidence)?);
    ensure!(
        evidence.qualified(site) && p.attestation.trial.context_digest == workflow.digest(),
        "receiver cannot corroborate sandbox export evidence"
    );
    if workflow.has_transplants() {
        let record = selection::checked_record(
            state,
            &workflow,
            site,
            &p.digest,
            &bytes,
            &static_key,
            &p.attestation.trial.evidence_digest,
        )?;
        ensure!(
            record.trial.verdict() == transplant::Verdict::Adapted,
            "receiver trial has no matching reference and candidate observations"
        );
    } else {
        ensure!(
            static_key == p.attestation.trial.evidence_digest,
            "receiver evidence differs from the permit"
        );
    }
    ledger.receive_export_at(
        site,
        p,
        &state.join("objects").join(&p.digest),
        &bytes,
        &envelope.content,
    )
}

fn load_workflow(state: &Path, ledger: &Ledger) -> Result<Workflow> {
    let workflow = Workflow::from_bytes(&bounded_file(&state.join(MANIFEST), MAX_MANIFEST)?)?;
    ledger.graph_matches(&workflow.policy())?;
    Ok(workflow)
}

fn install(state: &Path, file: &Path) -> Result<Workflow> {
    let workflow = Workflow::from_bytes(&bounded_file(file, MAX_MANIFEST)?)?;
    if state.join(MANIFEST).try_exists()? {
        let existing = Sandbox::open(state, false)?;
        ensure!(
            existing.workflow.digest() == workflow.digest(),
            "state is bound to a different contract; install into a new state directory"
        );
        for recipient in existing.workflow.recipients.values() {
            if let Some(trial) = &recipient.transplant {
                object(state, &trial.sha256)?;
            }
        }
        return Ok(workflow);
    }
    if state.try_exists()? {
        ensure!(
            fs::symlink_metadata(state)?.is_dir() && fs::read_dir(state)?.next().is_none(),
            "install requires a new or empty directory; existing custody has been preserved"
        );
    }
    let parent = state
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    private_dir(parent)?;
    let fresh = tempfile::Builder::new()
        .prefix(".eco-install-")
        .tempdir_in(parent)?;
    let cat = Catalog::open(fresh.path(), true)?;
    for recipient in workflow.recipients.values() {
        if let Some(trial) = &recipient.transplant {
            let source = file.with_file_name(&trial.program);
            let bytes = bounded_file(&source, crate::producer::MAX_PROGRAM)?;
            ensure!(
                !bytes.is_empty() && !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok(),
                "invalid receiver program {}",
                trial.program
            );
            ensure!(
                hash(&bytes) == trial.sha256,
                "receiver program digest mismatch for {}",
                trial.program
            );
            cat.store_bytes(&trial.sha256, &bytes)?;
        }
    }
    let ledger = Ledger::open_graph(fresh.path(), &workflow.policy())?;
    ledger.graph_matches(&workflow.policy())?;
    let mut f = File::create(fresh.path().join(MANIFEST))?;
    f.write_all(workflow.canonical_bytes())?;
    f.sync_all()?;
    drop(cat);
    File::open(fresh.path())?.sync_all()?;
    if let Err(error) = fs::rename(fresh.path(), state) {
        if let Ok(existing) = Sandbox::open(state, false)
            && existing.workflow.digest() == workflow.digest()
        {
            return Ok(workflow);
        }
        return Err(error.into());
    }
    File::open(parent)?.sync_all()?;
    Ok(workflow)
}

fn new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut f = tempfile::NamedTempFile::new_in(parent)?;
    f.write_all(bytes)?;
    f.as_file().sync_all()?;
    f.persist_noclobber(path)
        .context("output path must be new")?;
    Ok(())
}

fn effect_site(effect: &str) -> Result<Habitat> {
    let (site, n) = effect
        .split_once('/')
        .context("expected receiver/sequence")?;
    let seq = n.parse::<u64>()?;
    ensure!(
        seq > 0 && seq.to_string() == n,
        "invalid receiver effect sequence"
    );
    site.parse()
}
