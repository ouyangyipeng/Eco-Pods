use super::*;
use crate::cli::{Args, print_json};
use serde_json::json;

pub(crate) fn handle(command: &str, args: &mut Args, state: &Path) -> Result<()> {
    match command {
        "install" => {
            let path = args.pos()?;
            args.end()?;
            let workflow = install(state, Path::new(&path))?;
            print_json(
                &json!({"workflow":workflow.name,"contract":workflow.digest(),"output":workflow.export,
                "entries":workflow.policy().entries,"routes":workflow.policy().routes}),
            )
        }
        "run" => {
            let id = args.required("--id")?;
            let json = args.flag("--json");
            let mut paths = Vec::new();
            let mut effects = Vec::new();
            while let Some(v) = args.opt("--input")? {
                paths.push(v)
            }
            while let Some(v) = args.opt("--from")? {
                effects.push(v)
            }
            let program = args.pos()?;
            args.end()?;
            let r = job::run(
                &Sandbox::open(state, true)?,
                &id,
                Path::new(&program),
                &paths,
                &effects,
            )?;
            if json {
                print_json(&r)
            } else {
                println!(
                    "Run {id}\nExport {}\nContent {}",
                    r["export"].as_str().unwrap_or_default(),
                    r["content"].as_str().unwrap_or_default()
                );
                if let Some(pending) = r["awaiting_receivers"].as_object() {
                    for (site, reason) in pending {
                        eprintln!(
                            "Awaiting {site}: {}",
                            reason.as_str().unwrap_or("receiver unavailable")
                        );
                    }
                }
                if let Some(results) = r["transplants"].as_object() {
                    for (site, verdict) in results {
                        println!(
                            "{site}: {}",
                            verdict.as_str().context("invalid transplant verdict")?
                        );
                    }
                }
                Ok(())
            }
        }
        "gate" => gate(args, state),
        "list" => {
            args.end()?;
            let s = Sandbox::open(state, false)?;
            let mut runs = Vec::new();
            for id in s.catalog.exports()? {
                let e = s.envelope(&id)?;
                runs.push(json!({"run":e.run,"export":id,"content":e.content}));
            }
            print_json(&runs)
        }
        "deliver" => {
            let site = args.required("--to")?.parse()?;
            let op = args.required("--op")?;
            let upstream = args.opt("--from")?;
            let name = args.pos()?;
            args.end()?;
            let s = Sandbox::open(state, true)?;
            let id = s.catalog.resolve_export(&name)?;
            print_json(&s.deliver(&id, site, &op, upstream.as_deref())?)
        }
        "read" => {
            let out = args.opt("--out")?;
            let effect = args.pos()?;
            args.end()?;
            let site = effect_site(&effect)?;
            let receiver = Ledger::open_receiver(state, site)?;
            let result = receiver.received_export(site, &effect)?;
            if let Some(path) = out {
                new_file(Path::new(&path), &result.content)
            } else {
                std::io::stdout().lock().write_all(&result.content)?;
                Ok(())
            }
        }
        _ => anyhow::bail!("unsupported command"),
    }
}

fn gate(args: &mut Args, state: &Path) -> Result<()> {
    let site: Habitat = args.required("--to")?.parse()?;
    let json = args.flag("--json");
    let input = args.pos()?;
    args.end()?;
    let s = Sandbox::open(state, false)?;
    let id = s.catalog.resolve_export(&input)?;
    let (export, assessment, evidence) = s.evidence(&id)?;
    ensure!(
        export.runtime == crate::producer::runtime_identity(),
        "producer configuration changed; run the job with a new ID before a new delivery"
    );
    let cell = assessment
        .cells
        .get(&site)
        .context("unregistered receiver")?;
    let checked = selection::decision(&s, &id, site, &export, &assessment, &evidence)?;
    let passed = checked.outcome == crate::ledger::TrialOutcome::Verified;
    let verdict = checked.experiment.as_ref().map(|r| r.trial.verdict());
    if json {
        print_json(
            &json!({"export":id,"receiver":site,"passed":passed,"checks":cell,"evidence":checked.key,
                "ecological_status":verdict,"experiment":checked.experiment}),
        )?;
    } else {
        println!("{site}: {}", if passed { "passed" } else { "held" });
        if let Some(verdict) = verdict {
            println!(
                "Transplant: {}",
                serde_json::to_value(verdict)?
                    .as_str()
                    .context("invalid verdict")?
            );
        }
        if let Some(case_id) = checked
            .experiment
            .as_ref()
            .and_then(|r| r.trial.failed_case())
        {
            println!("Failed case: {case_id}");
        }
        for check in &cell.candidate.checks {
            if !check.passed {
                println!("{}  {}", check.path, check.message);
            }
        }
    }
    ensure!(passed, "receiving contract did not pass for {site}");
    Ok(())
}
