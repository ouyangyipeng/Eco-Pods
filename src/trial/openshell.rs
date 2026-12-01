use super::{Action, Artifact, Event, Habitat, Observation, artifact, replay};
use anyhow::{Context, Result, anyhow, bail, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

pub(crate) const POLICY: &[u8] = include_bytes!("../../runtime/openshell-policy.json");
const STEP: &str = include_str!("../../runtime/step.sh");
pub(crate) const IMAGE: &str = "registry-1.docker.io/library/buildpack-deps@sha256:c1074fbc2283024832adb97a9dab3f7717bbbb49e606cd00ccbfcdcb4ca92c8d";
pub(crate) const VERSION: &str = "0.1.10";
pub(super) const DRIVERS: &[&str] = &["vm", "docker", "podman"];
const CAPTURE_LIMIT: usize = 64 * 1024;

pub(super) fn identity(driver: &str) -> String {
    format!(
        "openshell/{VERSION} {driver}/{VERSION} {IMAGE} step-sha256={}",
        super::sha256(STEP.as_bytes())
    )
}

pub(crate) struct OpenShell {
    private: TempDir,
    driver: String,
    pub(super) identity: String,
}

impl OpenShell {
    pub(crate) fn connect() -> Result<Self> {
        let path = binary_path()?;
        let private = tempfile::tempdir()?;
        let verified = private.path().join("openshell");
        fs::copy(&path, &verified).context("copy trusted CLI into private trial directory")?;
        let mut hash = Sha256::new();
        io::copy(&mut File::open(&verified)?, &mut hash)?;
        ensure!(
            hex::encode(hash.finalize()) == cli_pin()?,
            "OpenShell binary differs from the official v0.1.10 release tarball"
        );
        fs::write(private.path().join("policy.json"), POLICY)?;
        let mut runtime = Self {
            private,
            driver: String::new(),
            identity: String::new(),
        };
        let version = runtime.invoke("version", &["--version"], &[], 5)?;
        ensure!(
            version.trim() == "openshell 0.1.10",
            "unsupported OpenShell CLI"
        );
        let registered = registered_endpoint()?;
        let info = runtime.json("gateway info", &["gateway", "info", "--output", "json"])?;
        ensure!(
            info["gateway"] == "eco-pods"
                && info["status"] == "healthy"
                && info["version"] == VERSION,
            "requires healthy eco-pods gateway v0.1.10"
        );
        let endpoint = info["server"].as_str().unwrap_or_default();
        ensure!(
            endpoint == registered,
            "gateway endpoint changed during preflight"
        );
        let drivers = info["compute_drivers"]
            .as_array()
            .context("missing compute driver")?;
        ensure!(
            drivers.len() == 1,
            "expected exactly one dedicated compute driver"
        );
        let driver = drivers[0]["name"].as_str().unwrap_or_default();
        ensure!(
            DRIVERS.contains(&driver) && drivers[0]["capabilities"]["driver_version"] == VERSION,
            "unsupported OpenShell driver or driver version"
        );
        runtime.identity = identity(driver);
        runtime.driver = driver.to_owned();
        Ok(runtime)
    }

    pub(super) fn replay(
        &self,
        artifact: &Artifact,
        habitat: Habitat,
        events: &[Event],
    ) -> Result<Observation> {
        self.with_sandbox(
            |name| {
                Ok(replay(habitat, events, |event, state| {
                    self.step(name, artifact, habitat, event, state.latest)
                }))
            },
            |observation, problem| Ok(Observation::unavailable(observation.trace, problem)),
        )
    }

    pub(crate) fn with_producer_vm<T>(&self, job: impl FnOnce(&str) -> Result<T>) -> Result<T> {
        ensure!(
            self.driver == "vm",
            "managed producers require the OpenShell MicroVM driver"
        );
        self.with_sandbox(job, |_, problem| Err(problem))
    }

    fn with_sandbox<T>(
        &self,
        job: impl FnOnce(&str) -> Result<T>,
        cleanup_failed: impl FnOnce(T, anyhow::Error) -> Result<T>,
    ) -> Result<T> {
        let mut nonce = [0; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow!("cannot allocate sandbox identity"))?;
        let owner = hex::encode(nonce);
        // v0.1.10 sandbox names are limited to 19 bytes.
        let name = format!("ep-{}", &owner[..16]);
        let result = self.create_sandbox(&name, &owner).and_then(|()| job(&name));
        let cleanup = self
            .cleanup(&name, &owner)
            .with_context(|| format!("reconcile sandbox {name}"));
        match (result, cleanup) {
            (outcome, Ok(())) => outcome,
            (Ok(output), Err(problem)) => cleanup_failed(output, problem),
            (Err(problem), Err(cleanup)) => {
                Err(problem.context(format!("also failed to {cleanup:#}")))
            }
        }
    }

    fn create_sandbox(&self, name: &str, owner: &str) -> Result<()> {
        let label = format!("ecopods-run={owner}");
        let policy = self.private.path().join("policy.json");
        let policy = policy.to_str().context("non-UTF-8 policy path")?;
        self.invoke(
            "sandbox create",
            &[
                "sandbox",
                "create",
                "--name",
                name,
                "--label",
                &label,
                "--detach",
                "--no-keep",
                "--no-auto-providers",
                "--no-tty",
                "--timeout",
                "90",
                "--from",
                IMAGE,
                "--policy",
                policy,
                "--cpu",
                "1",
                "--memory",
                "256Mi",
                "--",
                "/bin/sleep",
                "240",
            ],
            &[],
            120,
        )?;
        ensure!(
            self.owns_sandbox(name, owner)?,
            "sandbox was not allocated to this run"
        );
        self.verify_policy(name)
    }

    fn cleanup(&self, name: &str, owner: &str) -> Result<()> {
        if !self.owns_sandbox(name, owner)? {
            return Ok(());
        }
        self.invoke("sandbox delete", &["sandbox", "delete", name], &[], 20)?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.owns_sandbox(name, owner)? {
            ensure!(
                Instant::now() < deadline,
                "sandbox deletion is still pending"
            );
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn owns_sandbox(&self, name: &str, owner: &str) -> Result<bool> {
        let selector = format!("ecopods-run={owner}");
        let list = self.json(
            "sandbox list",
            &[
                "sandbox",
                "list",
                "--selector",
                &selector,
                "--output",
                "json",
            ],
        )?;
        let items = list["sandboxes"]
            .as_array()
            .context("unrecognized sandbox inventory")?;
        if let Some(item) = items.iter().find(|item| item["name"] == name) {
            ensure!(
                item["labels"]["ecopods-run"] == owner,
                "sandbox owner changed"
            );
            return Ok(true);
        }
        Ok(false)
    }

    fn verify_policy(&self, name: &str) -> Result<()> {
        let effective = self.json(
            "effective policy",
            &["policy", "get", name, "--full", "--output", "json"],
        )?;
        ensure!(
            effective["sandbox"] == name
                && effective["policy_source"] == "sandbox"
                && effective["status"] == "effective",
            "sandbox has no independently verified effective policy"
        );
        let mut required: Value = serde_json::from_slice(POLICY)?;
        // OpenShell omits empty maps from its canonical policy export.
        required.as_object_mut().unwrap().remove("network_policies");
        ensure!(
            effective["policy"] == required,
            "sandbox effective policy differs from the pinned no-egress policy"
        );
        Ok(())
    }

    fn step(
        &self,
        name: &str,
        item: &Artifact,
        habitat: Habitat,
        event: Event,
        latest: u32,
    ) -> Result<Action> {
        let (format, source) = match &item.program {
            artifact::Program::Manifest(manifest) => ("manifest", manifest.guest_job()),
            artifact::Program::Patch => ("patch", artifact::BASE_JOB.to_owned()),
            artifact::Program::Shell => ("shell", String::new()),
        };
        let answer = self.invoke(
            "sandbox exec",
            &[
                "sandbox",
                "exec",
                name,
                "--no-login-shell",
                "--no-tty",
                "--timeout",
                "6",
                "--",
                "/bin/bash",
                "-c",
                STEP,
                "eco-step",
                item.digest(),
                format,
                &source,
                habitat.as_str(),
                &event.build.to_string(),
                &latest.to_string(),
            ],
            item.bytes(),
            12,
        )?;
        if let Some(code) = answer.trim_end().strip_prefix("job-failed ") {
            return Ok(code.parse().map_or(Action::Invalid, Action::JobFailed));
        }
        let Some(raw_action) = answer.strip_prefix("action ") else {
            return Ok(Action::Invalid);
        };
        let mut words = raw_action.split_ascii_whitespace();
        Ok(match (words.next(), words.next(), words.next()) {
            (Some("hold"), None, None) => Action::Hold,
            (Some("archive"), Some(n), None) => n.parse().map_or(Action::Invalid, Action::Archive),
            (Some("point"), Some(n), None) => n.parse().map_or(Action::Invalid, Action::Point),
            _ => Action::Invalid,
        })
    }

    fn json(&self, label: &str, args: &[&str]) -> Result<Value> {
        serde_json::from_str(&self.invoke(label, args, &[], 15)?)
            .context("invalid OpenShell JSON response")
    }

    fn invoke(&self, label: &str, args: &[&str], input: &[u8], seconds: u64) -> Result<String> {
        let out = self.invoke_bytes(label, args, input, seconds, CAPTURE_LIMIT)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    pub(crate) fn invoke_bytes(
        &self,
        label: &str,
        args: &[&str],
        input: &[u8],
        seconds: u64,
        limit: usize,
    ) -> Result<Vec<u8>> {
        let mut command = Command::new(self.private.path().join("openshell"));
        command.env_clear().env("PATH", "/usr/bin:/bin");
        for key in [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ] {
            if let Some(value) = env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .args([
                "--gateway",
                "eco-pods",
                "--workspace",
                "default",
                "--color",
                "never",
            ])
            .args(args);
        bounded_output(command, input, seconds, limit, label != "sandbox exec")
            .with_context(|| format!("OpenShell {label} failed"))
    }
}

fn binary_path() -> Result<PathBuf> {
    if let Some(path) = env::var_os("ECOPODS_OPENSHELL_BIN") {
        let path = PathBuf::from(path);
        ensure!(path.is_absolute(), "ECOPODS_OPENSHELL_BIN must be absolute");
        return Ok(path);
    }
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .filter(|p| p.is_absolute()).map(|p| p.join("openshell")).find(|p| p.is_file())
        .context("OpenShell 0.1.10 is unavailable; install the official CLI and register the dedicated eco-pods gateway")
}

fn registered_endpoint() -> Result<String> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|v| PathBuf::from(v).join(".config")))
        .context("no OpenShell client configuration")?;
    let file = File::open(base.join("openshell/gateways/eco-pods/metadata.json"))
        .context("register the dedicated local mTLS gateway as eco-pods")?;
    let metadata: Value = serde_json::from_reader(file.take(16 * 1024))?;
    let endpoint = metadata["gateway_endpoint"]
        .as_str()
        .context("missing gateway endpoint")?;
    ensure!(
        metadata["name"] == "eco-pods"
            && metadata["auth_mode"] == "mtls"
            && metadata["is_remote"] == false
            && local_tls(endpoint),
        "eco-pods requires a local mTLS gateway registration"
    );
    Ok(endpoint.into())
}

fn cli_pin() -> Result<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => {
            Ok("8bac324f853253eaae4404ef19a75a17a15e3b4abbc4a2e198e1532cac839e9d")
        }
        ("linux", "aarch64") => {
            Ok("81b953289fcd5200fb71f2ea1fae05a3c566afa30dc6342a19b59f455300bb82")
        }
        ("linux", "x86_64") => {
            Ok("d5a9917ac5b774f15f98b3a5f5a5ccc5297bbe5a0bcc81dac7e12244c44e6c70")
        }
        _ => bail!("no pinned OpenShell CLI for this platform"),
    }
}

fn local_tls(endpoint: &str) -> bool {
    ["https://127.0.0.1:", "https://localhost:", "https://[::1]:"]
        .into_iter()
        .any(|prefix| {
            endpoint
                .strip_prefix(prefix)
                .and_then(|p| p.parse::<u16>().ok())
                .is_some_and(|p| p != 0)
        })
}

fn capture(
    stream: impl Read + Send + 'static,
    limit: usize,
) -> thread::JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        stream.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn diagnostic(stderr: &[u8]) -> &'static str {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    for (term, hint) in [
        ("registry", "image registry unavailable"),
        ("configuration", "sandbox configuration was not admitted"),
        ("timed out", "gateway operation timed out"),
        (
            "invalid argument",
            "gateway rejected the request parameters",
        ),
        ("certificate", "gateway certificate could not be verified"),
        ("connect", "gateway connection failed"),
    ] {
        if message.contains(term) {
            return hint;
        }
    }
    "inspect the dedicated gateway logs"
}

fn bounded_output(
    mut command: Command,
    input: &[u8],
    seconds: u64,
    limit: usize,
    control_plane: bool,
) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("missing OpenShell stdin")?;
    let stdout = capture(
        child.stdout.take().context("missing OpenShell stdout")?,
        limit,
    );
    let stderr = capture(
        child.stderr.take().context("missing OpenShell stderr")?,
        CAPTURE_LIMIT,
    );
    let input = input.to_owned();
    let writer = thread::spawn(move || stdin.write_all(&input));
    let until = Instant::now() + Duration::from_secs(seconds);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= until {
            child.kill().context("cancel timed-out OpenShell CLI")?;
            child.wait()?;
            bail!("deadline of {seconds}s exceeded");
        }
        thread::sleep(Duration::from_millis(15));
    };
    let errors = stderr
        .join()
        .map_err(|_| anyhow!("OpenShell diagnostic worker failed"))??;
    if !status.success() {
        let hint = if control_plane {
            diagnostic(&errors)
        } else {
            "guest execution transport or deadline failed"
        };
        bail!("CLI returned {status} ({hint})");
    }
    writer
        .join()
        .map_err(|_| anyhow!("OpenShell input worker failed"))??;
    let out = stdout
        .join()
        .map_err(|_| anyhow!("OpenShell output worker failed"))??;
    ensure!(
        out.len() <= limit,
        "OpenShell output exceeded {limit} bytes"
    );
    Ok(out)
}
