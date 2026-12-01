use super::*;
use crate::ledger::{TrialOutcome, TrialRecord};
use crate::producer;
use serde_json::{Value, json};

enum Source {
    File(PathBuf),
    Received(String),
}

fn bind(spec: &str, from_receiver: bool, map: &mut BTreeMap<String, Source>) -> Result<()> {
    let (name, value) = spec
        .split_once('=')
        .context("expected name=path or name=receiver/sequence")?;
    ensure!(!value.is_empty(), "empty input for {name}");
    let source = if from_receiver {
        Source::Received(value.into())
    } else {
        Source::File(value.into())
    };
    ensure!(
        map.insert(name.into(), source).is_none(),
        "duplicate input binding {name}"
    );
    Ok(())
}

struct Mounted {
    files: BTreeMap<String, Vec<u8>>,
    origins: BTreeMap<String, Input>,
}

fn mount(s: &Sandbox, paths: &[String], effects: &[String]) -> Result<Mounted> {
    let mut bindings = BTreeMap::new();
    for item in paths {
        bind(item, false, &mut bindings)?;
    }
    for item in effects {
        bind(item, true, &mut bindings)?;
    }
    ensure!(
        bindings.len() == s.workflow.inputs.len()
            && s.workflow.inputs.iter().all(|n| bindings.contains_key(n)),
        "supply exactly the inputs declared by the installed workflow: {:?}",
        s.workflow.inputs
    );
    let mut files = BTreeMap::new();
    let mut origins = BTreeMap::new();
    let mut total = 0usize;
    for (name, source) in bindings {
        let (data, received) = match source {
            Source::File(p) => (bounded_file(&p, MAX_CONTENT - total)?, None),
            Source::Received(effect) => {
                let site = effect_site(&effect)?;
                let result = s.ledger.received_export(site, &effect)?;
                ensure!(
                    result.receipt.effect_id.as_deref() == Some(&effect),
                    "receipt does not bind the requested input"
                );
                let e = s.envelope(&result.receipt.digest)?;
                ensure!(
                    e.content == result.content_sha256 && hash(&result.content) == e.content,
                    "receiver content does not match its source export"
                );
                let receipt = hash(&serde_json::to_vec(&result.receipt)?);
                (
                    result.content,
                    Some(Origin {
                        export: result.receipt.digest.clone(),
                        receiver: site,
                        effect,
                        receipt,
                    }),
                )
            }
        };
        total += data.len();
        ensure!(total <= MAX_CONTENT, "total input size exceeds one MiB");
        origins.insert(
            name.clone(),
            Input {
                content: hash(&data),
                received,
            },
        );
        files.insert(name, data);
    }
    Ok(Mounted { files, origins })
}

fn lock_run(state: &Path, id: &str) -> Result<File> {
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            && !matches!(id, "." | ".."),
        "invalid run ID"
    );
    ensure!(sha(id).is_err(), "a run ID cannot be a SHA-256 digest");
    // Locks use the ID, not the untrusted output, so a retry cannot mint a second origin.
    let dir = state.join("jobs");
    private_dir(&dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(hash(id.as_bytes())))?;
    lock.lock()?;
    Ok(lock)
}

pub(super) fn run(
    s: &Sandbox,
    id: &str,
    program: &Path,
    paths: &[String],
    effects: &[String],
) -> Result<Value> {
    let _lock = lock_run(&s.catalog.state, id)?;
    let mounted = mount(s, paths, effects)?;
    let script = bounded_file(program, producer::MAX_PROGRAM)?;
    let program = hash(&script);
    let request = hash(&serde_json::to_vec(&(
        s.workflow.digest(),
        &program,
        &mounted.origins,
        &s.workflow.export,
    ))?);
    let captured = s.catalog.start_job(id, &request)?;
    let export = match captured {
        Some(previous) => previous,
        None => {
            let produced = producer::run(&script, &mounted.files, &s.workflow.export)?;
            let content = hash(&produced.bytes);
            s.catalog.store_bytes(&content, &produced.bytes)?;
            let envelope = Export {
                format: "ecopods.export.v1".into(),
                contract: s.workflow.digest().into(),
                run: id.into(),
                program,
                inputs: mounted.origins,
                output: s.workflow.export.clone(),
                content,
                size: Some(produced.bytes.len() as u64),
                runtime: produced.runtime,
                sandbox: produced.sandbox,
            };
            let bytes = serde_json::to_vec(&envelope)?;
            let export = hash(&bytes);
            s.catalog.store_bytes(&export, &bytes)?;
            s.catalog.capture_job(id, &request, &export)?;
            export
        }
    };
    attest(s, id, &export)
}

fn attest(s: &Sandbox, id: &str, export: &str) -> Result<Value> {
    let (evidence, assessment, key) = s.evidence(export)?;
    ensure!(evidence.run == id, "run does not bind captured export");
    let parents: std::collections::BTreeSet<_> = evidence
        .inputs
        .values()
        .filter_map(|v| v.received.as_ref().map(|r| r.export.clone()))
        .collect();
    if parents.is_empty() {
        s.ledger.register_root(id, export, s.workflow.budget)?;
    } else {
        s.ledger
            .derive(export, &parents.into_iter().collect::<Vec<_>>())?;
    }
    ensure!(
        s.catalog
            .record("workflow-assessment", &evidence.content, &assessment)?
            == key,
        "assessment changed"
    );
    let mut awaiting_receiver = BTreeMap::new();
    for site in s.workflow.recipients.keys().copied() {
        let version = s.catalog.issue_version(export, site, &key)?;
        let outcome = if assessment.qualified(site) {
            TrialOutcome::Verified
        } else {
            TrialOutcome::Failed
        };
        let record = s.ledger.record_trial(
            export,
            site,
            &TrialRecord {
                version,
                context_digest: s.workflow.digest().into(),
                evidence_digest: key.clone(),
                outcome,
            },
        );
        if let Err(error) = record {
            // The captured file stays available to healthy receivers. Retrying the run
            // registers the same evidence at any receiver that has since recovered.
            awaiting_receiver.insert(site, format!("{error:#}"));
        }
    }
    s.catalog.ready_job(id, export)?;
    Ok(
        json!({"run":id,"export":export,"content":evidence.content,"size":evidence.size,"sandbox":evidence.sandbox,"runtime":evidence.runtime,"contract":evidence.contract,
        "input_sources":evidence.inputs,"evidence":key,"assessment":assessment,"awaiting_receivers":awaiting_receiver}),
    )
}
