use super::*;
use anyhow::{Context, anyhow, bail};
use ring::{
    rand::SystemRandom,
    signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey},
};
use rusqlite::{Connection, OpenFlags, params};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    time::Duration,
};

const AUTHORITIES: [&str; 3] = ["gateway", "verifier", "approver"];
const TRUST_FILE: &str = ".ecopods-ledger-trust.json";
const COMMON: &str = "
 PRAGMA application_id=1162039120;
 PRAGMA user_version=1;
 CREATE TABLE trust(role TEXT PRIMARY KEY, public_key BLOB NOT NULL) STRICT;
 CREATE TABLE identity(role TEXT PRIMARY KEY) STRICT;";
const GATEWAY: &str = "
 CREATE TABLE domains(habitat TEXT PRIMARY KEY, epoch INTEGER NOT NULL CHECK(epoch>0),
    paused INTEGER NOT NULL CHECK(paused IN(0,1)), reason TEXT NOT NULL) STRICT;
 CREATE TABLE artifacts(digest TEXT PRIMARY KEY, origin TEXT NOT NULL) STRICT;
 CREATE TABLE roots(id TEXT PRIMARY KEY, digest TEXT NOT NULL UNIQUE REFERENCES artifacts,
    budget INTEGER NOT NULL CHECK(budget>=0), enrollment TEXT NOT NULL, closing_proof TEXT) STRICT;
 CREATE TABLE lineage(digest TEXT REFERENCES artifacts, root TEXT REFERENCES roots,
    PRIMARY KEY(digest,root)) STRICT;
 CREATE TABLE operations(op TEXT PRIMARY KEY, digest TEXT NOT NULL REFERENCES artifacts,
    habitat TEXT NOT NULL REFERENCES domains, action TEXT NOT NULL, target TEXT NOT NULL,
    revision INTEGER NOT NULL, state TEXT NOT NULL CHECK(state IN('reserved','spent','fenced','shadow')),
    permit TEXT NOT NULL, settlement TEXT) STRICT;
 CREATE UNIQUE INDEX logical_operation ON operations(digest,habitat,action,target,revision)
    WHERE state!='fenced';
 CREATE TABLE aliases(alias TEXT PRIMARY KEY, op TEXT NOT NULL REFERENCES operations) STRICT;
 CREATE TABLE charges(op TEXT REFERENCES operations,root TEXT REFERENCES roots,PRIMARY KEY(op,root)) STRICT;
 CREATE INDEX charges_by_root ON charges(root);";
const RECIPIENT: &str = "
 CREATE TABLE local_state(id INTEGER PRIMARY KEY CHECK(id=1), epoch INTEGER NOT NULL CHECK(epoch>0),
    paused INTEGER NOT NULL CHECK(paused IN(0,1))) STRICT;
 INSERT INTO local_state VALUES(1,1,0);
 CREATE TABLE barriers(epoch INTEGER PRIMARY KEY,paused INTEGER NOT NULL,after_sequence INTEGER NOT NULL) STRICT;
 INSERT INTO barriers VALUES(1,0,0);
 CREATE TABLE targets(target TEXT PRIMARY KEY) STRICT;
 CREATE TABLE heads(target TEXT REFERENCES targets, revision INTEGER NOT NULL,
    digest TEXT NOT NULL,PRIMARY KEY(target,revision)) STRICT;
 CREATE TABLE trials(digest TEXT NOT NULL,version INTEGER NOT NULL,record TEXT NOT NULL,
    PRIMARY KEY(digest,version)) STRICT;
 CREATE TABLE approvals(digest TEXT NOT NULL,target TEXT REFERENCES targets,version INTEGER NOT NULL,
    revision INTEGER NOT NULL,op TEXT NOT NULL,record TEXT NOT NULL,PRIMARY KEY(digest,target,version,revision,op)) STRICT;
 CREATE TABLE receipts(seq INTEGER PRIMARY KEY,op TEXT NOT NULL UNIQUE,record TEXT NOT NULL) STRICT;
 CREATE TABLE effects(seq INTEGER PRIMARY KEY REFERENCES receipts,op TEXT NOT NULL UNIQUE,
    digest TEXT NOT NULL,action TEXT NOT NULL,target TEXT NOT NULL,revision INTEGER NOT NULL,
    effect_id TEXT NOT NULL UNIQUE,source_effect_id TEXT, UNIQUE(digest,action,target,revision)) STRICT;";

const GRAPH_ENROLLMENT: &str = "
 PRAGMA user_version=2;
 CREATE TABLE graph_policy(id INTEGER PRIMARY KEY CHECK(id=1),record TEXT NOT NULL) STRICT;";
const EXPORTS: &str = "
 CREATE TABLE deliveries(op TEXT PRIMARY KEY REFERENCES effects(op),envelope BLOB NOT NULL,
    content_sha256 TEXT NOT NULL,content BLOB NOT NULL,
    CHECK(length(envelope) BETWEEN 1 AND 1048576),CHECK(length(content)<=1048576)) STRICT;";

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Enrollment {
    Graph(GraphEnrollment),
    Legacy(BTreeMap<String, String>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphEnrollment {
    version: u32,
    policy: GraphPolicy,
    keys: BTreeMap<String, String>,
}

impl Enrollment {
    fn policy(&self) -> Option<&GraphPolicy> {
        match self {
            Self::Graph(graph) => Some(&graph.policy),
            Self::Legacy(_) => None,
        }
    }

    fn keys(&self) -> &BTreeMap<String, String> {
        match self {
            Self::Graph(graph) => &graph.keys,
            Self::Legacy(keys) => keys,
        }
    }
}

pub(super) fn sites(policy: Option<&GraphPolicy>) -> Vec<Habitat> {
    match policy {
        Some(graph) => graph.routes.keys().copied().collect(),
        None => Habitat::ALL.to_vec(),
    }
}

pub(super) fn open(state: &Path, policy: Option<&GraphPolicy>) -> Result<Ledger> {
    fs::create_dir_all(state)?;
    let root = state.join("ledger");
    let ledger = Ledger {
        root,
        receiver: None,
    };
    if !ledger.root.try_exists()? {
        let initializer = fs::File::open(state)?;
        initializer.lock()?;
        if !ledger.root.try_exists()? {
            enroll(state, &ledger.root, policy)?;
        }
    }
    ensure!(
        fs::symlink_metadata(&ledger.root)?.is_dir(),
        "invalid ledger directory"
    );
    ensure!(
        ledger.graph_policy()?.as_ref() == policy,
        "state is enrolled for a different workflow"
    );
    Ok(ledger)
}

fn enroll(state: &Path, root: &Path, policy: Option<&GraphPolicy>) -> Result<()> {
    let anchor = state.join(TRUST_FILE);
    ensure!(
        !anchor.try_exists()?,
        "previously enrolled ledger is missing; restore its original custody"
    );
    let temp = tempfile::Builder::new()
        .prefix(".ledger-init-")
        .tempdir_in(state)?;
    let pins = initialize(temp.path(), policy)?;
    let mut trust = tempfile::NamedTempFile::new_in(state)?;
    serde_json::to_writer(&mut trust, &pins)?;
    trust.as_file().sync_all()?;
    trust
        .persist_noclobber(&anchor)
        .context("another initializer owns this ledger enrollment; reopen the completed state")?;
    // A crash before the rename leaves an enrollment with unavailable custody. A later
    // startup must not silently regenerate the authority or restore credits.
    fs::File::open(state)?.sync_all()?;
    fs::rename(temp.path(), root)?;
    fs::File::open(state)?.sync_all()?;
    Ok(())
}

fn initialize(root: &Path, policy: Option<&GraphPolicy>) -> Result<Enrollment> {
    let sites = sites(policy);
    let mut pins = BTreeMap::new();
    for role in AUTHORITIES
        .into_iter()
        .chain(sites.iter().map(Habitat::as_str))
    {
        let dir = root.join(role);
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let bytes = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| anyhow!("could not provision signer"))?;
        let mut key = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(dir.join("identity.pk8"))?;
        key.write_all(bytes.as_ref())?;
        key.sync_all()?;
        pins.insert(
            role.into(),
            keypair(bytes.as_ref())?.public_key().as_ref().to_vec(),
        );
    }
    let ledger = Ledger {
        root: root.into(),
        receiver: None,
    };
    for role in std::iter::once("gateway").chain(sites.iter().map(Habitat::as_str)) {
        let dir = root.join(role);
        let mut db = Connection::open(dir.join("store.sqlite3"))?;
        let tx = db.transaction()?;
        tx.execute_batch(COMMON)?;
        tx.execute("INSERT INTO identity VALUES(?1)", [role])?;
        tx.execute_batch(if role == "gateway" {
            GATEWAY
        } else {
            RECIPIENT
        })?;
        for (owner, pin) in &pins {
            tx.execute("INSERT INTO trust VALUES(?1,?2)", params![owner, pin])?;
        }
        if role == "gateway" {
            for site in &sites {
                tx.execute("INSERT INTO domains VALUES(?1,1,0,'')", [site.as_str()])?;
            }
        }
        if let Some(graph) = policy {
            tx.execute_batch(GRAPH_ENROLLMENT)?;
            let proof = ledger.sign("gateway", "workflow-enrollment", graph, &tx)?;
            tx.execute("INSERT INTO graph_policy VALUES(1,?1)", [json(&proof)?])?;
            if role != "gateway" {
                tx.execute_batch(EXPORTS)?;
                tx.execute("INSERT INTO targets VALUES(?1)", [role])?;
            }
        }
        tx.commit()?;
        fs::File::open(dir)?.sync_all()?;
    }
    for role in ["approver", "verifier"] {
        fs::File::open(root.join(role))?.sync_all()?;
    }
    fs::File::open(root)?.sync_all()?;
    let keys = pins
        .into_iter()
        .map(|(role, key)| (role, hex::encode(key)))
        .collect();
    Ok(match policy {
        Some(policy) => Enrollment::Graph(GraphEnrollment {
            version: 2,
            policy: policy.clone(),
            keys,
        }),
        None => Enrollment::Legacy(keys),
    })
}

impl Ledger {
    fn enrollment(&self) -> Result<Enrollment> {
        let anchor = self
            .root
            .parent()
            .context("missing state directory")?
            .join(TRUST_FILE);
        let enrollment: Enrollment = serde_json::from_reader(
            fs::File::open(anchor).context("missing pinned ledger trust configuration")?,
        )?;
        if let Enrollment::Graph(graph) = &enrollment {
            ensure!(graph.version == 2, "unsupported graph enrollment version");
            graph.policy.validate()?;
        }
        let sites = sites(enrollment.policy());
        let roles: BTreeSet<_> = AUTHORITIES
            .into_iter()
            .chain(sites.iter().map(Habitat::as_str))
            .collect();
        ensure!(
            enrollment.keys().len() == roles.len()
                && roles.iter().all(|r| enrollment.keys().contains_key(*r)),
            "incorrect trust configuration"
        );
        Ok(enrollment)
    }

    pub(super) fn db(&self, role: &str) -> Result<Connection> {
        self.connection(role, OpenFlags::SQLITE_OPEN_READ_WRITE)
    }

    pub(super) fn reader(&self, role: &str) -> Result<Connection> {
        self.connection(role, OpenFlags::SQLITE_OPEN_READ_ONLY)
    }

    fn connection(&self, role: &str, flags: OpenFlags) -> Result<Connection> {
        ensure!(
            self.receiver
                .as_ref()
                .is_none_or(|site| site.as_str() == role),
            "receiver handle is restricted to its own registry"
        );
        let enrollment = self.enrollment()?;
        ensure!(
            enrollment.keys().contains_key(role),
            "unregistered ledger role {role}"
        );
        let dir = self.root.join(role);
        ensure!(
            fs::symlink_metadata(&dir)?.is_dir(),
            "invalid {role} store directory"
        );
        let path = dir.join("store.sqlite3");
        ensure!(
            fs::symlink_metadata(&path)
                .with_context(|| format!("{role} store unavailable"))?
                .is_file(),
            "{role} store must be a regular file"
        );
        let db = Connection::open_with_flags(path, flags)?;
        db.busy_timeout(Duration::from_secs(10))?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;",
        )?;
        let id: String = db.query_row("SELECT role FROM identity", [], |row| row.get(0))?;
        ensure!(id == role, "store identity mismatch");
        let schema: (u32, u32) = db.query_row(
            "SELECT (SELECT * FROM pragma_application_id),(SELECT * FROM pragma_user_version)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let version = if enrollment.policy().is_some() { 2 } else { 1 };
        ensure!(
            schema == (1162039120, version),
            "unsupported or mismatched ledger format"
        );
        let mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        ensure!(mode == "delete", "unsupported transaction journal mode");
        let count: usize = db.query_row("SELECT COUNT(*) FROM trust", [], |row| row.get(0))?;
        ensure!(
            enrollment.keys().len() == count,
            "incorrect store trust configuration"
        );
        for (role, expected) in enrollment.keys() {
            ensure!(
                *expected == hex::encode(public_key(&db, role)?),
                "store disagrees with pinned {role} identity"
            );
        }
        let policy = graph_policy(&db)?;
        ensure!(
            policy.as_ref() == enrollment.policy(),
            "store disagrees with enrolled workflow"
        );
        if role == "gateway" {
            let mut q = db.prepare("SELECT habitat FROM domains")?;
            let registered = q
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<BTreeSet<_>>>()?;
            let expected = sites(policy.as_ref())
                .iter()
                .map(ToString::to_string)
                .collect();
            ensure!(
                registered == expected,
                "gateway disagrees with enrolled habitats"
            );
        }
        Ok(db)
    }

    pub(super) fn sign<T: Serialize>(
        &self,
        role: &str,
        use_: &str,
        body: T,
        pins: &Connection,
    ) -> Result<Signed<T>> {
        ensure!(
            self.receiver
                .as_ref()
                .is_none_or(|site| site.as_str() == role),
            "receiver handle is restricted to its own signer"
        );
        let key = keypair(
            &fs::read(self.root.join(role).join("identity.pk8"))
                .with_context(|| format!("{role} identity unavailable"))?,
        )?;
        ensure!(
            key.public_key().as_ref() == public_key(pins, role)?,
            "incorrect {role} identity"
        );
        let signature = hex::encode(key.sign(&message(use_, &body)?).as_ref());
        Ok(Signed {
            body,
            signer: role.into(),
            signature,
        })
    }
}

pub(super) fn graph_policy(db: &Connection) -> Result<Option<GraphPolicy>> {
    let version: u32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == 1 {
        return Ok(None);
    }
    ensure!(version == 2, "unsupported ledger format");
    let record: String = db.query_row("SELECT record FROM graph_policy WHERE id=1", [], |r| {
        r.get(0)
    })?;
    let policy: Signed<GraphPolicy> = parse(&record)?;
    verify(db, "gateway", "workflow-enrollment", &policy)?;
    policy.validate()?;
    Ok(Some(policy.body))
}

fn keypair(bytes: &[u8]) -> Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_pkcs8(bytes).map_err(|_| anyhow!("invalid signer identity"))
}

fn public_key(db: &Connection, role: &str) -> Result<Vec<u8>> {
    Ok(
        db.query_row("SELECT public_key FROM trust WHERE role=?1", [role], |r| {
            r.get(0)
        })?,
    )
}

fn message<T: Serialize>(use_: &str, body: &T) -> Result<Vec<u8>> {
    let mut bytes = format!("eco-pods/ledger/1/{use_}\n").into_bytes();
    serde_json::to_writer(&mut bytes, body)?;
    Ok(bytes)
}

pub(super) fn verify<T: Serialize>(
    db: &Connection,
    role: &str,
    use_: &str,
    signed: &Signed<T>,
) -> Result<()> {
    ensure!(signed.signer == role, "incorrect {use_} signer");
    let signature = hex::decode(&signed.signature).context("invalid signature encoding")?;
    if UnparsedPublicKey::new(&ED25519, public_key(db, role)?)
        .verify(&message(use_, &signed.body)?, &signature)
        .is_err()
    {
        bail!("invalid {use_} signature");
    }
    Ok(())
}

pub(super) fn hash(value: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

pub(super) fn json(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}
pub(super) fn parse<T: DeserializeOwned>(text: &str) -> Result<T> {
    Ok(serde_json::from_str(text)?)
}
