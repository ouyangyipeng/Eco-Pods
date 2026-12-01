use crate::{
    catalog::Catalog,
    domain::Habitat,
    ledger::Ledger,
    memory, release, service, tide,
    trial::{Artifact, Backend},
    view, workflow,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    str::FromStr,
};

const HELP: &str = "Eco-Pods — try an artifact in each receiving environment

  ecopods demo                         Try a change, repeat it, then observe a repair locally
  ecopods demo --live                  Repeat it in Linux microVMs with actual receiver receipts
  ecopods demo [--live] [--output report.html] [--json]

  ecopods install WORKFLOW.json
  ecopods run JOB.sh --id RUN [--input name=path ...] [--from name=receiver/sequence ...] [--json]
  ecopods gate RUN|EXPORT --to RECEIVER [--json]
  ecopods deliver RUN|EXPORT --to RECEIVER --op ID [--from receiver/sequence]
  ecopods read receiver/sequence [--out FILE]
  ecopods list
  ecopods explain RUN|EXPORT [--output report.html] [--json]
  ecopods audit|recover RECEIVER
  ecopods pause RECEIVER --reason TEXT
  ecopods help build-index              Earlier build-index workflow and operator commands

All commands accept --state DIR. Live jobs use the configured OpenShell gateway.";

const BUILD_HELP: &str = "Build-index workflow and operator commands:

  ecopods demo [--backend declarative|openshell] [--output report.html]
  ecopods trial ARTIFACT [--source ID | --parent SHA ...] [--backend BACKEND] [--json]
  ecopods explain SHA|OP [--output report.html] [--json]
  ecopods dispatch BATCH.json
  ecopods serve                         NDJSON over a private inherited pipe
  ecopods replay [--width N] [--order habitat|deadline]
  ecopods head SHA --revision N          register the trusted current preview build
  ecopods release-request SHA --op OP --revision N --until UNIX --out REQUEST
  ecopods publish REQUEST --qa-sig FILE --approval-sig FILE
  ecopods consume SHA --op ID --upstream preview/SEQUENCE
  ecopods audit|recover RECEIVER
  ecopods pause RECEIVER --reason TEXT
  ecopods reconcile|fence OP
  ecopods memory trust --validator-key HEX --approver-key HEX
  ecopods memory propose ARTIFACT --to HABITAT --events 41,44,42 --until UNIX --out CASE
  ecopods memory import CASE --qa-sig FILE --approval-sig FILE

All commands accept --state DIR (default .ecopods). trial auto-selects OpenShell
for .patch jobs. The declarative backend interprets bounded data only.";

pub(crate) struct Args(Vec<String>);
impl Args {
    pub(crate) fn opt(&mut self, name: &str) -> Result<Option<String>> {
        let Some(i) = self.0.iter().position(|v| v == name) else {
            return Ok(None);
        };
        self.0.remove(i);
        ensure!(
            self.0.get(i).is_some_and(|v| !v.starts_with("--")),
            "missing value for {name}"
        );
        Ok(Some(self.0.remove(i)))
    }
    pub(crate) fn required(&mut self, name: &str) -> Result<String> {
        self.opt(name)?.with_context(|| format!("missing {name}"))
    }
    pub(crate) fn flag(&mut self, name: &str) -> bool {
        if let Some(i) = self.0.iter().position(|v| v == name) {
            self.0.remove(i);
            true
        } else {
            false
        }
    }
    pub(crate) fn pos(&mut self) -> Result<String> {
        ensure!(
            !self.0.is_empty() && !self.0[0].starts_with("--"),
            "missing positional argument"
        );
        Ok(self.0.remove(0))
    }
    pub(crate) fn end(&self) -> Result<()> {
        ensure!(self.0.is_empty(), "unexpected arguments: {:?}", self.0);
        Ok(())
    }
}

pub(crate) fn print_json(value: &impl Serialize) -> Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

fn read(path: &str, max: usize) -> Result<Vec<u8>> {
    let file = fs::File::open(path).with_context(|| format!("open {path}"))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= max as u64,
        "input file exceeds limit or is not regular"
    );
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max, "input grew beyond limit");
    Ok(bytes)
}

fn write_new(path: &str, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    let path = Path::new(path);
    let mut file = tempfile::NamedTempFile::new_in(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .context("destination must be new")?;
    Ok(())
}

fn backend(args: &mut Args, path: &str) -> Result<Backend> {
    let default = if Path::new(path).extension().is_some_and(|e| e == "patch") {
        "openshell"
    } else {
        "declarative"
    };
    Backend::from_str(&args.opt("--backend")?.unwrap_or_else(|| default.into()))
}

pub fn run() -> Result<()> {
    let mut args = Args(std::env::args().skip(1).collect());
    if args.0 == ["help", "build-index"] {
        println!("{BUILD_HELP}");
        return Ok(());
    }
    if args.0 == ["help"] {
        println!("{HELP}");
        return Ok(());
    }
    if args.0.is_empty() || args.flag("--help") || args.flag("-h") {
        println!("{HELP}");
        return Ok(());
    }
    let command = args.pos()?;
    let explicit_backend = args.0.iter().any(|a| a == "--backend");
    let preferred = if command == "demo" && !explicit_backend {
        ".ecopods/ecosystem"
    } else {
        ".ecopods"
    };
    let state = PathBuf::from(args.opt("--state")?.unwrap_or_else(|| preferred.into()));
    match command.as_str() {
        "install" | "run" | "gate" | "deliver" | "read" | "list" => {
            crate::sandbox::handle(&command, &mut args, &state)
        }
        "explain" if crate::sandbox::installed(&state)? => {
            crate::sandbox::explain(&mut args, &state)
        }
        "demo" if !explicit_backend => crate::sandbox::demo(&mut args, &state),
        "demo" | "trial" | "explain" => interface(&command, &mut args, &state),
        "memory" => memory_command(&mut args, &state),
        "release-request" | "publish" => release_command(&command, &mut args, &state),
        "__receive" => {
            let habitat = args.required("--to")?.parse()?;
            args.end()?;
            crate::transport::receive(&state, habitat)
        }
        "__probe" => {
            let habitat = args.required("--to")?.parse()?;
            args.end()?;
            crate::readiness::respond(&state, habitat)
        }
        _ => operate(&command, &mut args, &state),
    }
}

fn interface(command: &str, args: &mut Args, state: &Path) -> Result<()> {
    let json = args.flag("--json");
    if command == "trial" {
        let source = args.opt("--source")?;
        let mut parents = Vec::new();
        while let Some(p) = args.opt("--parent")? {
            parents.push(p);
        }
        let backend_option = args.opt("--backend")?;
        let file = args.pos()?;
        args.end()?;
        let artifact = Artifact::from_path(Path::new(&file))?;
        let backend = backend_option
            .as_deref()
            .unwrap_or(if artifact.requires_isolation() {
                "openshell"
            } else {
                "declarative"
            })
            .parse()?;
        let (cat, ledger) = workflow::prepare(state)?;
        let (id, ev) = workflow::ingest(
            &cat,
            &ledger,
            &artifact,
            backend,
            source.as_deref(),
            &parents,
        )?;
        if json {
            return print_json(&json!({"evidence_id":id,"evaluation":ev}));
        }
        println!(
            "Artifact {}\nEvidence {}\nReview {}\nPreview {}",
            artifact.digest(),
            id,
            verdict(ev.qualifies(Habitat::Review)),
            verdict(ev.qualifies(Habitat::Preview))
        );
        return Ok(());
    }
    let output = args.opt("--output")?.map(PathBuf::from);
    let (cat, ledger, selected) = if command == "demo" {
        let runner = backend(args, "")?;
        args.end()?;
        let (c, l) = workflow::prepare(state)?;
        workflow::demo(&c, &l, runner)?;
        (c, l, None)
    } else {
        let id = args.pos()?;
        args.end()?;
        (
            Catalog::open(state, false)?,
            Ledger::open_existing(state)?,
            Some(id),
        )
    };
    let report = view::report(&cat, &ledger, selected.as_deref())?;
    if output.is_some() || command == "demo" {
        let dest = output.unwrap_or_else(|| state.join("inspection.html"));
        view::write_html(&report, &dest)?;
        if !json {
            println!(
                "Inspection: {}\nReceiver records: {}",
                dest.canonicalize()?.display(),
                report.receipts.len()
            );
        }
    }
    if json {
        return print_json(&report);
    }
    if let Some(id) = selected {
        if let Some(p) = ledger.lookup(&id)? {
            return print_json(
                &json!({"permit":p,"receiver":ledger.receipt(p.habitat,&p.operation)?}),
            );
        }
        let a = report
            .artifacts
            .iter()
            .find(|a| a["evaluation"]["trial"]["candidate_digest"] == id)
            .context("unknown artifact")?;
        for site in Habitat::ALL {
            let binding = &a["sites"][site.as_str()];
            println!(
                "{site}: {} · {}",
                binding["status"].as_str().unwrap_or("unavailable"),
                binding["evidence"]
                    .as_str()
                    .or(binding["reason"].as_str())
                    .unwrap_or("missing evidence")
            );
        }
        for event in report.events.iter().filter(|e| e.artifact == id) {
            println!(
                "{} {} {} {}",
                event.seq,
                event.kind,
                event.habitat.map(|h| h.to_string()).unwrap_or_default(),
                event.detail
            );
        }
    }
    Ok(())
}

fn verdict(passed: bool) -> &'static str {
    if passed { "qualified" } else { "held" }
}

fn operate(command: &str, args: &mut Args, state: &Path) -> Result<()> {
    if command == "replay" {
        let width = args.opt("--width")?.unwrap_or_else(|| "1".into()).parse()?;
        let order = match args.opt("--order")?.as_deref() {
            None | Some("habitat") => tide::Order::Habitat,
            Some("deadline") => tide::Order::Deadline,
            _ => bail!("unknown order"),
        };
        args.end()?;
        let (input, _) = Catalog::open(state, false)?
            .recent_run()?
            .context("no dispatch checkpoint")?;
        return print_json(
            &json!({"kind":"hypothetical","width":width,"order":order,"decisions":tide::replay(&input,width,order)?}),
        );
    }
    let ledger = Ledger::open_existing(state)?;
    match command {
        "serve" => {
            args.end()?;
            service::serve(&Catalog::open(state, true)?, &ledger)
        }
        "dispatch" => {
            let path = args.pos()?;
            args.end()?;
            let batch = serde_json::from_slice(&read(&path, 1_048_576)?)?;
            print_json(&service::dispatch(
                &Catalog::open(state, true)?,
                &ledger,
                batch,
            )?)
        }
        "head" => {
            let n = args.required("--revision")?.parse()?;
            let digest = args.pos()?;
            args.end()?;
            ledger.set_preview_head(workflow::target(&Habitat::Preview), &digest, n)
        }
        "consume" => {
            let op = args.required("--op")?;
            let up = args.required("--upstream")?;
            let digest = args.pos()?;
            args.end()?;
            print_json(&workflow::consume(
                &Catalog::open(state, true)?,
                &ledger,
                &digest,
                &op,
                &up,
            )?)
        }
        "audit" | "recover" => {
            let site = args.pos()?.parse()?;
            args.end()?;
            health(command, state, &ledger, site)
        }
        "pause" => {
            let reason = args.required("--reason")?;
            let h = args.pos()?.parse()?;
            args.end()?;
            ledger.pause(h, &reason)?;
            Ok(())
        }
        "reconcile" | "fence" => {
            let id = args.pos()?;
            args.end()?;
            let receipt = if command == "fence" {
                let r = ledger.fence(&id)?;
                ledger.settle(&r)?;
                Some(r)
            } else {
                ledger.reconcile(&id)?
            };
            print_json(&receipt)
        }
        _ => bail!("unknown command {command:?}. See ecopods --help"),
    }
}

fn health(command: &str, state: &Path, ledger: &Ledger, site: Habitat) -> Result<()> {
    let managed = ledger.graph_policy()?.is_some();
    if managed
        && command == "audit"
        && let Err(error) = crate::sandbox::recovery_sample(state, ledger, site)
    {
        ledger.pause(
            site,
            "installed workflow or receiver reference failed audit",
        )?;
        return Err(error).context("receiver workflow audit failed");
    }
    if !managed && site == Habitat::Preview {
        let (_, problems) = view::inspect_releases(&Catalog::open(state, false)?, ledger)?;
        if !problems.is_empty() {
            ledger.pause(site, "external release evidence mismatch")?;
            bail!("external approval audit failed: {}", problems.join(", "));
        }
    }
    let h = if command == "audit" {
        ledger.audit(site)?
    } else {
        crate::readiness::recover(state, site)?
    };
    print_json(&h)?;
    ensure!(h.healthy, "habitat requires reconciliation");
    Ok(())
}

fn release_command(command: &str, args: &mut Args, state: &Path) -> Result<()> {
    let ledger = Ledger::open_existing(state)?;
    if command == "release-request" {
        let op = args.required("--op")?;
        let rev = args.required("--revision")?.parse()?;
        let until = args.required("--until")?.parse()?;
        let out = args.required("--out")?;
        let id = args.pos()?;
        args.end()?;
        return write_new(
            &out,
            &release::request(&Catalog::open(state, false)?, &ledger, &id, &op, rev, until)?,
        );
    }
    let (bytes, qa, approval) = signed_input(args)?;
    print_json(&release::publish(
        &Catalog::open(state, true)?,
        &ledger,
        &bytes,
        &qa,
        &approval,
    )?)
}

fn signed_input(args: &mut Args) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let qa = args.required("--qa-sig")?;
    let approver = args.required("--approval-sig")?;
    let file = args.pos()?;
    args.end()?;
    Ok((read(&file, 8192)?, read(&qa, 64)?, read(&approver, 64)?))
}

fn memory_command(args: &mut Args, state: &Path) -> Result<()> {
    match args.pos()?.as_str() {
        "trust" => {
            let qa = args.required("--validator-key")?;
            let approver = args.required("--approver-key")?;
            args.end()?;
            memory::configure(state, &qa, &approver)
        }
        "propose" => {
            let to = args.required("--to")?.parse()?;
            let events = args
                .required("--events")?
                .split(',')
                .map(str::parse)
                .collect::<std::result::Result<Vec<u32>, _>>()?;
            let until = args.required("--until")?.parse()?;
            let path = args.required("--out")?;
            let file = args.pos()?;
            let runner = backend(args, &file)?;
            args.end()?;
            write_new(
                &path,
                &memory::propose(
                    &Artifact::from_path(Path::new(&file))?,
                    runner,
                    to,
                    &events,
                    until,
                )?,
            )
        }
        "import" => {
            let (bytes, qa, approval) = signed_input(args)?;
            let cat = Catalog::open(state, true)?;
            println!("{}", memory::import(&cat, &bytes, &qa, &approval)?);
            Ok(())
        }
        _ => bail!("unknown memory command"),
    }
}
