use super::{Action, sha256};
use crate::domain::Habitat;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::fs::OpenOptions;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const MAX_BYTES: usize = 16 * 1024;
const REFERENCE: &[u8] = include_bytes!("../../examples/reference.json");
const STALE: &[u8] = include_bytes!("../../examples/stale.json");
const HEALTHY: &[u8] = include_bytes!("../../examples/healthy.json");
pub(super) const BASE_JOB: &str = include_str!("../../runtime/job.sh");

#[derive(Clone, Debug)]
pub struct Artifact {
    bytes: Vec<u8>,
    digest: String,
    pub(super) program: Program,
}

#[derive(Clone, Debug)]
pub(super) enum Program {
    Manifest(Manifest),
    Shell,
    Patch,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    format: String,
    name: String,
    review: ArchiveRule,
    preview: PointerRule,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ArchiveRule {
    ArchiveEach,
    Skip,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PointerRule {
    HighestBuild,
    LastArrival,
    Hold,
}

impl Artifact {
    pub fn from_path(path: &Path) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        #[cfg(not(unix))]
        ensure!(
            path.symlink_metadata()?.is_file(),
            "artifact must be a regular file"
        );
        // Check the opened object so a concurrent path replacement cannot change its type.
        let file = options
            .open(path)
            .context("cannot open regular artifact file")?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "artifact must be a regular file");
        ensure!(
            meta.len() <= MAX_BYTES as u64,
            "artifact exceeds 16384 bytes"
        );
        let mut bytes = Vec::new();
        file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
        Self::from_bytes(&bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_BYTES,
            "artifact must be 1–16384 bytes"
        );
        let input = std::str::from_utf8(bytes).context("artifact must be UTF-8")?;
        ensure!(!input.contains('\0'), "NUL in artifact");
        let program = if input.starts_with("#!/bin/sh\n") {
            Program::Shell
        } else if input.starts_with("--- ") || input.starts_with("diff --git ") {
            validate_patch(input)?;
            Program::Patch
        } else {
            let manifest: Manifest =
                serde_json::from_slice(bytes).context("invalid manifest artifact")?;
            ensure!(
                manifest.format == "ecopods.manifest.v1",
                "unsupported manifest format"
            );
            ensure!(
                !manifest.name.is_empty() && manifest.name.len() <= 128,
                "invalid manifest name length"
            );
            Program::Manifest(manifest)
        };
        Ok(Self {
            bytes: bytes.to_vec(),
            digest: sha256(bytes),
            program,
        })
    }

    pub fn reference() -> Self {
        Self::from_bytes(REFERENCE).expect("bundled reference manifest")
    }

    pub fn stale_candidate() -> Self {
        Self::from_bytes(STALE).expect("bundled stale manifest")
    }

    pub fn healthy_candidate() -> Self {
        Self::from_bytes(HEALTHY).expect("bundled healthy manifest")
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn requires_isolation(&self) -> bool {
        !matches!(self.program, Program::Manifest(_))
    }
}

fn validate_patch(input: &str) -> Result<()> {
    let mut lines = input.lines().peekable();
    if lines.peek() == Some(&"diff --git a/job.sh b/job.sh") {
        lines.next();
        if lines.peek().is_some_and(|line| line.starts_with("index ")) {
            lines.next();
        }
    }
    ensure!(
        lines.next() == Some("--- a/job.sh") && lines.next() == Some("+++ b/job.sh"),
        "only unified patches to the bundled job.sh baseline are supported"
    );
    ensure!(
        lines.peek().is_some_and(|h| h.starts_with("@@ ")),
        "patch has no hunk"
    );
    for line in lines {
        ensure!(
            line.starts_with([' ', '+', '-'])
                || line.starts_with("@@ ")
                || line == "\\ No newline at end of file",
            "invalid single-file patch"
        );
        ensure!(
            !line.starts_with("--- ") && !line.starts_with("+++ "),
            "multi-file patches are unsupported"
        );
    }
    Ok(())
}

impl Manifest {
    pub(super) fn action(&self, habitat: Habitat, build: u32, latest: u32) -> Action {
        match habitat {
            Habitat::Review => match self.review {
                ArchiveRule::ArchiveEach => Action::Archive(build),
                ArchiveRule::Skip => Action::Hold,
            },
            Habitat::Preview => match self.preview {
                PointerRule::HighestBuild if build > latest => Action::Point(build),
                PointerRule::LastArrival => Action::Point(build),
                _ => Action::Hold,
            },
            _ => Action::Invalid,
        }
    }

    // Only fixed instructions from the closed manifest vocabulary become code.
    pub(super) fn guest_job(&self) -> String {
        let review = match self.review {
            ArchiveRule::ArchiveEach => "printf 'archive %s\\n' \"$2\"",
            ArchiveRule::Skip => "printf 'hold\\n'",
        };
        let preview = match self.preview {
            PointerRule::HighestBuild => {
                "if [ \"$2\" -gt \"$3\" ]; then printf 'point %s\\n' \"$2\"; else printf 'hold\\n'; fi"
            }
            PointerRule::LastArrival => "printf 'point %s\\n' \"$2\"",
            PointerRule::Hold => "printf 'hold\\n'",
        };
        format!(
            "#!/bin/sh\nset -eu\ncase \"$1\" in\nreview) {review} ;;\npreview) {preview} ;;\n*) exit 64 ;;\nesac\n"
        )
    }
}
