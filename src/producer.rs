//! Run one producer in a fresh Linux MicroVM and collect one declared file.
use crate::trial::openshell::{IMAGE, OpenShell, POLICY, VERSION};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;

pub(crate) const MAX_PROGRAM: usize = 16 * 1024;
pub(crate) const MAX_INPUTS: usize = 16;
pub(crate) const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_OUTPUT: usize = 1024 * 1024;
const GUEST: &str = include_str!("../runtime/producer.py");
const HEADER_LIMIT: usize = 128;

pub(crate) struct Produced {
    pub bytes: Vec<u8>,
    pub runtime: String,
    pub sandbox: String,
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    let valid = (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    ensure!(
        valid,
        "expected a 1–64 byte ASCII filename starting with a letter or digit and containing only letters, digits, '.', '_' or '-'"
    );
    Ok(())
}

pub(crate) fn runtime_identity() -> String {
    let mut hash = Sha256::new();
    for source in [
        include_bytes!("producer.rs").as_slice(),
        include_bytes!("trial/openshell.rs"),
        GUEST.as_bytes(),
        POLICY,
    ] {
        hash.update((source.len() as u64).to_be_bytes());
        hash.update(source);
    }
    format!(
        "openshell/{VERSION} vm/{VERSION} {IMAGE} producer-v1-sha256={}",
        hex::encode(hash.finalize())
    )
}

pub(crate) fn run(
    program: &[u8],
    inputs: &BTreeMap<String, Vec<u8>>,
    output: &str,
) -> Result<Produced> {
    validate_name(output)?;
    let payload = pack(program, inputs)?;
    let runtime = OpenShell::connect()?;
    let (bytes, sandbox) = runtime.with_producer_vm(|name| {
        let ready = guest(&runtime, name, "run", &payload, HEADER_LIMIT)?;
        let (device, inode) = directory_identity(&ready)?;
        let request = format!("{device} {inode} {output}\n");
        let captured = guest(
            &runtime,
            name,
            "collect",
            request.as_bytes(),
            MAX_OUTPUT + HEADER_LIMIT,
        )?;
        Ok((verify_export(captured)?, name.to_owned()))
    })?;
    Ok(Produced {
        bytes,
        runtime: runtime_identity(),
        sandbox,
    })
}

fn pack(program: &[u8], inputs: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>> {
    ensure!(
        (1..=MAX_PROGRAM).contains(&program.len()),
        "producer program must be 1–16384 bytes"
    );
    ensure!(
        std::str::from_utf8(program).is_ok() && !program.contains(&0),
        "producer program must be a UTF-8 shell script without NUL bytes"
    );
    ensure!(
        inputs.len() <= MAX_INPUTS,
        "producer accepts at most {MAX_INPUTS} input files"
    );
    let mut wire = Vec::new();
    writeln!(wire, "{}", inputs.len())?;
    append_record(&mut wire, "program.sh", program)?;
    let mut remaining = MAX_INPUT_BYTES;
    for (name, bytes) in inputs {
        validate_name(name)?;
        remaining = remaining
            .checked_sub(bytes.len())
            .context("declared inputs exceed 1 MiB total")?;
        append_record(&mut wire, name, bytes)?;
    }
    Ok(wire)
}

fn append_record(wire: &mut Vec<u8>, name: &str, bytes: &[u8]) -> Result<()> {
    writeln!(
        wire,
        "{name} {} {}",
        bytes.len(),
        crate::trial::sha256(bytes)
    )?;
    wire.extend_from_slice(bytes);
    Ok(())
}

fn guest(
    runtime: &OpenShell,
    name: &str,
    phase: &str,
    input: &[u8],
    limit: usize,
) -> Result<Vec<u8>> {
    runtime
        .invoke_bytes(
            "sandbox exec",
            &[
                "sandbox",
                "exec",
                name,
                "--no-login-shell",
                "--no-tty",
                "--timeout",
                "10",
                "--",
                "/usr/bin/python3",
                "-I",
                "-B",
                "-S",
                "-c",
                GUEST,
                phase,
            ],
            input,
            18,
            limit,
        )
        .with_context(|| format!("managed producer {phase}"))
}

fn directory_identity(response: &[u8]) -> Result<(u64, u64)> {
    let text = std::str::from_utf8(response).context("malformed guest supervisor result")?;
    let mut words = text.split_ascii_whitespace();
    match (words.next(), words.next(), words.next(), words.next()) {
        (Some("ready"), Some(dev), Some(ino), None) => Ok((dev.parse()?, ino.parse()?)),
        (Some("exit"), Some(status), None, None) => {
            bail!("producer exited with status {}", status.parse::<i32>()?)
        }
        (Some("reject"), Some("stage"), None, None) => {
            bail!("guest could not verify and stage declared files")
        }
        (Some("reject"), Some("isolation"), None, None) => {
            bail!("required Linux producer isolation is unavailable")
        }
        _ => bail!("invalid guest supervisor result"),
    }
}

fn verify_export(mut reply: Vec<u8>) -> Result<Vec<u8>> {
    let pos = reply
        .iter()
        .take(HEADER_LIMIT)
        .position(|b| *b == b'\n')
        .context("missing export header")?;
    let mut words = std::str::from_utf8(&reply[..pos])?.split_ascii_whitespace();
    match (words.next(), words.next(), words.next(), words.next()) {
        (Some("file"), Some(size), Some(digest), None) => {
            let bytes = &reply[pos + 1..];
            ensure!(
                bytes.len() <= MAX_OUTPUT && bytes.len() == size.parse::<usize>()?,
                "export size mismatch"
            );
            ensure!(
                crate::trial::sha256(bytes) == digest,
                "export SHA-256 mismatch"
            );
        }
        (Some("reject"), Some("missing"), None, None) => {
            bail!("producer did not write the declared output")
        }
        (Some("reject"), Some("type"), None, None) => {
            bail!("declared output must be a single regular file without links")
        }
        (Some("reject"), Some("size"), None, None) => bail!("declared output exceeds 1 MiB"),
        (Some("reject"), Some("identity"), None, None) => {
            bail!("declared output identity changed before collection")
        }
        _ => bail!("invalid guest export header"),
    }
    Ok(reply.split_off(pos + 1))
}
