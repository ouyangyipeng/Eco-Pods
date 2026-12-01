//! A controlled reintroduction and a repaired generation expose the effect of habitat memory.
use super::*;
use crate::catalog::RememberedCase;
use crate::cli::{Args, print_json};
use crate::producer::Produced;
use serde_json::{Value, json};
use std::process::{Command, Stdio};

const MANIFEST_BYTES: &[u8] = include_bytes!("../../examples/transplant/workflow.json");
const PRODUCE: &[u8] = include_bytes!("../../examples/transplant/produce.sh");
const ARCHIVE: &[u8] = include_bytes!("../../examples/transplant/archive.sh");
const BOOKING: &[u8] = include_bytes!("../../examples/transplant/booking.sh");
const GENERATIONS: [(&str, &[u8]); 3] = [
    (
        "capacity-four",
        include_bytes!("../../examples/transplant/candidate.json"),
    ),
    (
        "capacity-repeat",
        include_bytes!("../../examples/transplant/candidate.json"),
    ),
    (
        "capacity-restored",
        include_bytes!("../../examples/transplant/restored.json"),
    ),
];

pub(crate) fn demo(args: &mut Args, state: &Path) -> Result<()> {
    let live = args.flag("--live");
    let json = args.flag("--json");
    let path = args
        .opt("--output")?
        .map(PathBuf::from)
        .unwrap_or_else(|| state.join("inspection.html"));
    args.end()?;
    let generations = if live {
        live_trials(state)?
    } else {
        local_trials()?
    };
    let report = json!({"schema":"ecopods.ecosystem-demo.v1","mode":if live {"openshell"}else{"local-example"},"generations":generations});
    crate::view::render_html(&report, &path, include_str!("../../ui/workflow.js"))?;
    if json {
        print_json(&report)?;
    } else {
        print_generations(&generations, live, &path)?;
    }
    let complete = generations.iter().all(|generation| {
        generation["receivers"].as_object().is_some_and(|sites| {
            sites.values().all(|site| {
                matches!(
                    site["ecological_status"].as_str(),
                    Some("adapted" | "incompatible")
                ) && site["delivery_error"].is_null()
                    && (!live
                        || (matches!(site["status"].as_str(), Some("held" | "qualified"))
                            && (site["status"] != "qualified"
                                || site["applied"].as_u64().is_some_and(|count| count > 0))))
            })
        })
    });
    ensure!(
        complete,
        "some habitats could not finish observation or delivery; the report preserves their evidence at {}",
        path.display()
    );
    Ok(())
}

fn print_generations(generations: &[Value], live: bool, path: &Path) -> Result<()> {
    if live {
        let applied: u64 = generations
            .iter()
            .filter_map(|g| g["receivers"].as_object())
            .flat_map(|sites| sites.values())
            .filter_map(|site| site["applied"].as_u64())
            .sum();
        println!("真实 Linux 微虚机交互移植 · 实际签收 {applied} 笔");
    } else {
        println!("本机运行内置预订和归档程序 · 观察模式，无实际交付");
    }
    for row in generations {
        println!(
            "\n{}",
            row["export"]["run"].as_str().context("missing run name")?
        );
        let booking = &row["receivers"]["booking"];
        if let Some(five) = booking["transplant"]["cases"]
            .as_array()
            .and_then(|cases| cases.iter().find(|case| case["id"] == "five-seats"))
            && let (Some(reference), Some(candidate)) = (
                five["reference"]["observation"]["booked_seats"].as_u64(),
                five["candidate"]["observation"]["booked_seats"].as_u64(),
            )
        {
            let first = booking["transplant"]["priority"]
                .as_array()
                .is_some_and(|order| order.first().is_some_and(|id| id == "five-seats"));
            let label = if first {
                "优先复查五人预约"
            } else {
                "五人预约"
            };
            println!("  {label} · 参照订到 {reference} 席，候选订到 {candidate} 席");
        }
        for (site, info) in row["receivers"].as_object().context("missing habitats")? {
            let order = info["transplant"]["cases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|c| c["reference"]["status"] != "not_run")
                .filter_map(|c| c["id"].as_str())
                .collect::<Vec<_>>()
                .join(" → ");
            println!(
                "  {site}  {}  {order}",
                info["ecological_status"].as_str().unwrap_or("unavailable")
            );
        }
    }
    println!("\n观察报告 {}", path.canonicalize()?.display());
    Ok(())
}

fn live_trials(state: &Path) -> Result<Vec<Value>> {
    let files = tempfile::tempdir()?;
    for (name, bytes) in [
        ("workflow.json", MANIFEST_BYTES),
        ("produce.sh", PRODUCE),
        ("archive.sh", ARCHIVE),
        ("booking.sh", BOOKING),
    ] {
        fs::write(files.path().join(name), bytes)?;
    }
    install(state, &files.path().join("workflow.json"))?;
    let s = Sandbox::open(state, true)?;
    let program = files.path().join("produce.sh");
    let mut generations = Vec::new();
    for (name, settings) in GENERATIONS {
        let source = files.path().join(name);
        fs::write(&source, settings)?;
        let inputs = [format!("settings.json={}", source.display())];
        let mut run = job::run(&s, name, &program, &inputs, &[])?;
        // Rerun only inconclusive cells once. This cannot change a signed mismatch
        // into a pass, rerun the producer, or consume a receiver's delivery budget.
        let retry = run["transplants"]
            .as_object()
            .is_some_and(|sites| sites.values().any(|v| v == "unavailable"));
        if retry {
            run = job::run(&s, name, &program, &inputs, &[])?;
        }
        let id = run["export"]
            .as_str()
            .context("demo export was not captured")?;
        let failures = handoffs(&s, id, name)?;
        let mut snapshot = inspect::snapshot(&s, id)?;
        for (site, reason) in failures {
            snapshot["receivers"][site.as_str()]["delivery_error"] = json!(reason);
        }
        snapshot["retried_inconclusive"] = json!(retry);
        generations.push(snapshot);
    }
    Ok(generations)
}

fn handoffs(s: &Sandbox, id: &str, run: &str) -> Result<BTreeMap<Habitat, String>> {
    use std::collections::{BTreeSet, VecDeque};
    let (export, checks, key) = s.evidence(id)?;
    let mut routes: VecDeque<(Habitat, Option<String>)> = s
        .workflow
        .entries
        .iter()
        .map(|&site| (site, None))
        .collect();
    let mut signed = BTreeSet::new();
    let mut failures = BTreeMap::new();
    while let Some((site, upstream)) = routes.pop_front() {
        if signed.contains(&site) {
            continue;
        }
        let result = selection::decision(s, id, site, &export, &checks, &key).and_then(|d| {
            if d.outcome != crate::ledger::TrialOutcome::Verified {
                return Ok(None);
            }
            let receipt = s.deliver(id, site, &format!("{run}-{site}"), upstream.as_deref())?;
            Ok(Some(
                receipt
                    .effect_id
                    .clone()
                    .context("applied delivery lacks its effect ID")?,
            ))
        });
        match result {
            Ok(Some(effect)) => {
                signed.insert(site);
                failures.remove(&site);
                routes.extend(
                    s.workflow.recipients[&site]
                        .to
                        .iter()
                        .map(|&next| (next, Some(effect.clone()))),
                );
            }
            Ok(None) => {}
            Err(error) => {
                failures.insert(site, format!("{error:#}"));
            }
        }
    }
    Ok(failures)
}

fn local_trials() -> Result<Vec<Value>> {
    let workflow = Workflow::from_bytes(MANIFEST_BYTES)?;
    let mut memories = BTreeMap::<Habitat, Vec<RememberedCase>>::new();
    let mut counter = 0u64;
    let mut generations = Vec::new();
    for (name, input) in GENERATIONS {
        let content = local_program(PRODUCE, &[("settings.json", input)], "settings.json")?;
        let checks = workflow.assess(&content);
        let content_sha = hash(&content);
        let export_id = hash(&serde_json::to_vec(&(
            transplant::EXAMPLE_RUNTIME,
            name,
            &content_sha,
        ))?);
        let mut habitats = BTreeMap::new();
        for (&site, recipient) in &workflow.recipients {
            let program = match site.as_str() {
                "archive" => ARCHIVE,
                "booking" => BOOKING,
                _ => anyhow::bail!("unknown bundled consumer"),
            };
            let memory = memories.get(&site).cloned().unwrap_or_default();
            let priority = memory.iter().map(|m| m.case_id.clone()).collect::<Vec<_>>();
            let report = transplant::run_example(
                &workflow,
                site,
                program,
                &content,
                &priority,
                |artifact, case| {
                    counter += 1;
                    let bytes = local_program(
                        program,
                        &[("artifact.json", artifact), ("case.json", case)],
                        "observation.json",
                    )?;
                    Ok(Produced {
                        bytes,
                        runtime: transplant::EXAMPLE_RUNTIME.into(),
                        sandbox: format!("local-example-{counter}"),
                    })
                },
            )?;
            if let Some(id) = report.failed_case() {
                memories.insert(
                    site,
                    vec![RememberedCase {
                        case_id: id.into(),
                        source_export: export_id.clone(),
                        evidence: hash(&serde_json::to_vec(&report)?),
                    }],
                );
            }
            habitats.insert(site,json!({"status":"observed","ecological_status":report.verdict(),"memory":memory,
                "case_matches":report.case_matches(),"case_inputs":recipient.transplant.as_ref().map(|s|s.case_inputs()),
                "transplant":report,"checks":checks.cells[&site],
                "entry":workflow.entries.contains(&site),"routes":recipient.to,"receipts":[],"applied":0,"health":null,"attestation":null}));
        }
        generations.push(json!({"schema":"ecopods.workflow.inspection.v2","workflow":workflow.name,"contract":workflow.digest(),
            "export_id":export_id,"export":{"run":name,"output":workflow.export,"program":hash(PRODUCE),"content":content_sha,
                "inputs":{"settings.json":{"content":hash(input)}},"size":content.len(),"runtime":transplant::EXAMPLE_RUNTIME,"sandbox":null},
            "reference":workflow.reference_digest(),"evidence":null,"receivers":habitats,"roots":[],"operations":[]}));
    }
    Ok(generations)
}

// Only embedded, first-party programs and fixed sample inputs reach this function.
// There is no state directory, external workflow argument, host credential or delivery permit.
fn local_program(program: &[u8], inputs: &[(&str, &[u8])], output: &str) -> Result<Vec<u8>> {
    let work = tempfile::tempdir()?;
    let input = work.path().join("in");
    let out = work.path().join("out");
    fs::create_dir(&input)?;
    fs::create_dir(&out)?;
    for (name, data) in inputs {
        fs::write(input.join(name), data)?;
    }
    let script = work.path().join("bundled.sh");
    fs::write(&script, program)?;
    let result = Command::new("/bin/sh")
        .arg(&script)
        .current_dir(work.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("ECOPODS_INPUT_DIR", &input)
        .env("ECOPODS_OUTPUT_DIR", &out)
        .stdin(Stdio::null())
        .output()
        .context("start bundled business example")?;
    ensure!(
        result.status.success(),
        "bundled program failed: {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    bounded_file(&out.join(output), crate::producer::MAX_OUTPUT)
}
