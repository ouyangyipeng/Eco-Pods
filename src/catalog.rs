use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::domain::Habitat;

pub fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn private_dir(dir: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir)?;
    Ok(())
}

/// Held through receiver commit to order signed policy activation against in-flight delivery.
pub fn policy_guard(state: &Path, exclusive: bool) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(exclusive)
        .open(state.join("policy.lock"))?;
    if exclusive {
        file.lock()?
    } else {
        file.lock_shared()?
    }
    Ok(file)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Event {
    pub seq: i64,
    pub at: i64,
    pub artifact: String,
    pub habitat: Option<Habitat>,
    pub op: Option<String>,
    pub kind: String,
    pub detail: String,
}

pub struct Catalog {
    db: Connection,
    pub state: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RememberedCase {
    pub case_id: String,
    pub source_export: String,
    pub evidence: String,
}

impl Catalog {
    pub fn open(state: &Path, write: bool) -> Result<Self> {
        if write {
            private_dir(state)?;
            fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(state.join("policy.lock"))?;
        }
        let flags = if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let db = Connection::open_with_flags(state.join("catalog.sqlite"), flags).with_context(
            || {
                format!(
                    "open catalog at {} (initialize with trial or demo)",
                    state.display()
                )
            },
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        if write {
            db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
                CREATE TABLE IF NOT EXISTS records (
                   id TEXT PRIMARY KEY, kind TEXT NOT NULL, artifact TEXT NOT NULL, body TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS revisions (
                   artifact TEXT NOT NULL, habitat TEXT NOT NULL, evidence TEXT NOT NULL,
                   version INTEGER NOT NULL, PRIMARY KEY(artifact,habitat));
                CREATE TABLE IF NOT EXISTS dispatch_runs (
                   seq INTEGER PRIMARY KEY, checkpoint TEXT NOT NULL, completed TEXT);
                CREATE TABLE IF NOT EXISTS sandbox_jobs (
                   id TEXT PRIMARY KEY, request TEXT NOT NULL, export TEXT UNIQUE, ready INTEGER NOT NULL DEFAULT 0);
                CREATE TABLE IF NOT EXISTS habitat_findings (
                   seq INTEGER PRIMARY KEY, observed_at INTEGER NOT NULL DEFAULT (unixepoch()),
                   workflow TEXT NOT NULL, runtime TEXT NOT NULL, habitat TEXT NOT NULL,
                   export TEXT NOT NULL, case_id TEXT NOT NULL, evidence TEXT NOT NULL,
                   UNIQUE(export,habitat));
                CREATE INDEX IF NOT EXISTS habitat_findings_scope
                   ON habitat_findings(workflow,runtime,habitat,observed_at);
                CREATE TABLE IF NOT EXISTS events (
                   seq INTEGER PRIMARY KEY, key TEXT UNIQUE NOT NULL, at INTEGER NOT NULL DEFAULT (unixepoch()),
                   artifact TEXT NOT NULL, habitat TEXT, op TEXT, kind TEXT NOT NULL, detail TEXT NOT NULL);")?;
        }
        Ok(Self {
            db,
            state: state.into(),
        })
    }

    pub fn store_bytes(&self, digest: &str, bytes: &[u8]) -> Result<PathBuf> {
        ensure!(hash(bytes) == digest, "artifact bytes do not match digest");
        let dir = self.state.join("objects");
        private_dir(&dir)?;
        let target = dir.join(digest);
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(&target) {
            Ok(_) => {
                fs::File::open(dir)?.sync_all()?;
            }
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => ensure!(
                hash(&fs::read(&target)?) == digest,
                "object store integrity check failed"
            ),
            Err(e) => return Err(e.error.into()),
        }
        Ok(target)
    }

    pub fn record<T: Serialize>(&self, kind: &str, artifact: &str, object: &T) -> Result<String> {
        let body = serde_json::to_string(object)?;
        let id = hash(body.as_bytes());
        self.db.execute("INSERT INTO records(id,kind,artifact,body) VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO NOTHING",
            params![id,kind,artifact,body])?;
        Ok(id)
    }

    pub fn issue_version(&self, artifact: &str, habitat: Habitat, evidence: &str) -> Result<u64> {
        Ok(self.db.query_row("INSERT INTO revisions VALUES(?1,?2,?3,1)
                ON CONFLICT(artifact,habitat) DO UPDATE SET version=version+(evidence != excluded.evidence),
                evidence=excluded.evidence RETURNING version",
                params![artifact,habitat.as_str(),evidence], |row| row.get(0))?)
    }

    pub fn current_evidence(&self, artifact: &str, habitat: Habitat) -> Result<(String, u64)> {
        Ok(self.db.query_row(
            "SELECT evidence,version FROM revisions WHERE artifact=?1 AND habitat=?2",
            params![artifact, habitat.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    pub(crate) fn remember(
        &self,
        workflow: &str,
        runtime: &str,
        site: Habitat,
        finding: &RememberedCase,
    ) -> Result<()> {
        self.db.execute(
            "INSERT INTO habitat_findings(workflow,runtime,habitat,export,case_id,evidence)
            VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(export,habitat) DO NOTHING",
            params![
                workflow,
                runtime,
                site.as_str(),
                finding.source_export,
                finding.case_id,
                finding.evidence
            ],
        )?;
        Ok(())
    }

    pub(crate) fn remembered(
        &self,
        workflow: &str,
        runtime: &str,
        site: Habitat,
        export: &str,
    ) -> Result<Vec<RememberedCase>> {
        // Only re-order already authorized cases. A retry of this same export is not a new generation.
        let mut query = self.db.prepare("SELECT case_id, export, evidence FROM (
            SELECT seq, case_id, export, evidence, row_number() OVER (PARTITION BY case_id ORDER BY seq DESC) AS latest
            FROM habitat_findings WHERE workflow=?1 AND runtime=?2 AND habitat=?3 AND export<>?4
            AND observed_at>=unixepoch()-30*86400) WHERE latest=1 ORDER BY seq DESC")?;
        Ok(query
            .query_map(params![workflow, runtime, site.as_str(), export], |r| {
                Ok(RememberedCase {
                    case_id: r.get(0)?,
                    source_export: r.get(1)?,
                    evidence: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get<T: DeserializeOwned>(&self, id: &str, kind: &str) -> Result<T> {
        let text: String = self.db.query_row(
            "SELECT body FROM records WHERE id=?1 AND kind=?2",
            params![id, kind],
            |r| r.get(0),
        )?;
        ensure!(
            hash(text.as_bytes()) == id,
            "stored record integrity check failed"
        );
        Ok(serde_json::from_str(&text)?)
    }

    pub fn records<T: DeserializeOwned>(&self, kind: &str) -> Result<Vec<(String, T)>> {
        let mut stmt = self
            .db
            .prepare("SELECT id, body FROM records WHERE kind=?1 ORDER BY rowid")?;
        let rows = stmt.query_map([kind], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.map(|v| {
            let (id, body) = v?;
            ensure!(id == hash(body.as_bytes()), "record integrity check failed");
            Ok((id, serde_json::from_str(&body)?))
        })
        .collect()
    }

    pub fn begin_run(&self, checkpoint: &str) -> Result<i64> {
        Ok(self.db.query_row(
            "INSERT INTO dispatch_runs(checkpoint) VALUES(?1) RETURNING seq",
            [checkpoint],
            |r| r.get(0),
        )?)
    }

    pub fn finish_run(&self, seq: i64, run: &crate::service::DispatchRun) -> Result<()> {
        let id = self.record("dispatch-run", "dispatch", run)?;
        ensure!(self.db.execute("UPDATE dispatch_runs SET completed=?1 WHERE seq=?2 AND checkpoint=?3 AND completed IS NULL",
            params![id,seq,run.checkpoint_id])?==1,"dispatch run identity changed");
        Ok(())
    }

    pub fn recent_run(
        &self,
    ) -> Result<Option<(crate::tide::Checkpoint, Option<crate::service::DispatchRun>)>> {
        let row = self
            .db
            .query_row(
                "SELECT checkpoint,completed FROM dispatch_runs ORDER BY seq DESC LIMIT 1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        row.map(|(id, done)| {
            let run: Option<crate::service::DispatchRun> =
                done.map(|k| self.get(&k, "dispatch-run")).transpose()?;
            ensure!(
                run.as_ref().is_none_or(|r| r.checkpoint_id == id),
                "dispatch result belongs to another checkpoint"
            );
            Ok((self.get(&id, "checkpoint")?, run))
        })
        .transpose()
    }

    pub fn log(
        &self,
        key: &str,
        artifact: &str,
        habitat: Option<Habitat>,
        op: Option<&str>,
        kind: &str,
        detail: &str,
    ) -> Result<()> {
        self.db.execute("INSERT INTO events(key,artifact,habitat,op,kind,detail) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(key) DO NOTHING",
            params![key,artifact,habitat.as_ref().map(Habitat::as_str),op,kind,detail])?;
        Ok(())
    }

    pub fn events(&self) -> Result<Vec<Event>> {
        let mut stmt = self
            .db
            .prepare("SELECT seq,at,artifact,habitat,op,kind,detail FROM events ORDER BY seq")?;
        let mut rows = stmt.query([])?;
        let mut result = Vec::new();
        while let Some(r) = rows.next()? {
            let habitat: Option<String> = r.get(3)?;
            result.push(Event {
                seq: r.get(0)?,
                at: r.get(1)?,
                artifact: r.get(2)?,
                habitat: habitat.map(|n| n.parse()).transpose()?,
                op: r.get(4)?,
                kind: r.get(5)?,
                detail: r.get(6)?,
            });
        }
        Ok(result)
    }

    pub fn start_job(&self, run: &str, request: &str) -> Result<Option<String>> {
        self.db.execute(
            "INSERT INTO sandbox_jobs(id,request) VALUES(?1,?2) ON CONFLICT(id) DO NOTHING",
            params![run, request],
        )?;
        let (old, export): (String, Option<String>) = self.db.query_row(
            "SELECT request,export FROM sandbox_jobs WHERE id=?1",
            [run],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(
            old == request,
            "run ID is already bound to different inputs or program"
        );
        Ok(export)
    }

    pub fn capture_job(&self, run: &str, request: &str, export: &str) -> Result<()> {
        ensure!(self.db.execute("UPDATE sandbox_jobs SET export=?3 WHERE id=?1 AND request=?2 AND (export IS NULL OR export=?3)",
            params![run,request,export])?==1,"run already captured a different export");
        Ok(())
    }

    pub fn ready_job(&self, run: &str, export: &str) -> Result<()> {
        ensure!(
            self.db.execute(
                "UPDATE sandbox_jobs SET ready=1 WHERE id=?1 AND export=?2",
                params![run, export]
            )? == 1,
            "capture changed"
        );
        Ok(())
    }

    pub fn exports(&self) -> Result<Vec<String>> {
        let mut s = self
            .db
            .prepare("SELECT export FROM sandbox_jobs WHERE ready=1 ORDER BY rowid")?;
        Ok(s.query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?)
    }
    pub fn resolve_export(&self, key: &str) -> Result<String> {
        self.db
            .query_row(
                "SELECT export FROM sandbox_jobs WHERE ready=1 AND (id=?1 OR export=?1)",
                [key],
                |r| r.get(0),
            )
            .context("no completed export for that run or digest")
    }
}
