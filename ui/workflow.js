(() => {
  "use strict";
  const byId = (id) => document.getElementById(id);
  // Keep the recorded decimal token when a browser would round a business value.
  const snapshot = JSON.parse(
    byId("eco-data").textContent,
    (_key, value, token) =>
      typeof value === "number" &&
      token?.source &&
      JSON.rawJSON &&
      String(value) !== token.source
        ? JSON.rawJSON(token.source)
        : value,
  );
  const node = (tag, text, cls) => {
    const el = document.createElement(tag);
    if (text !== undefined) el.textContent = String(text);
    if (cls) el.className = cls;
    return el;
  };
  const tag = (name, style) => node("span", name, "tag " + (style || ""));
  const pretty = (value) => JSON.stringify(value, null, 2);
  const attempted = (c) =>
    c.reference.status !== "not_run" || c.candidate.status !== "not_run";
  const ecologies = {
    adapted: [
      "Adapted",
      "",
      "Reference and candidate met the expected response in every case.",
    ],
    incompatible: [
      "Candidate incompatible",
      "warn",
      "The reference met the expected response for a case that the candidate failed.",
    ],
    habitat_unready: [
      "Habitat needs review",
      "blue",
      "The reference itself differed from the expected response in this habitat.",
    ],
    unavailable: [
      "Infrastructure unavailable",
      "unavailable",
      "This habitat has incomplete consumer observations.",
    ],
  };
  const ecology = (r) =>
    ecologies[r.ecological_status] || ecologies.unavailable;
  const admission = {
    qualified: "Admission gate passed",
    held: "Admission held",
    unavailable: "Admission evidence unavailable",
    "needs rerun": "New run required",
    paused: "Receiver paused",
    observed: "Local observation",
  };
  const demo = snapshot.schema === "ecopods.ecosystem-demo.v1";
  if (demo) compareGenerations(snapshot.generations);
  else inspect(snapshot);

  function compareGenerations(generations) {
    const main = document.querySelector("main");
    const template = main.cloneNode(true);
    const bar = node("nav", undefined, "generation-bar");
    bar.setAttribute("aria-label", "Trial generations");
    const switcher = node("div", undefined, "generation-options");
    switcher.append(node("strong", "Compare runs"));
    bar.append(switcher);
    document.querySelector("header").after(bar);
    let currentSite;
    function open(index, caseId) {
      const previous = currentSite?.();
      if (currentSite)
        main.replaceChildren(...template.cloneNode(true).childNodes);
      currentSite = inspect(generations[index], previous, caseId, open);
      for (const b of switcher.querySelectorAll("button"))
        b.setAttribute(
          "aria-pressed",
          String(Number(b.dataset.generation) === index),
        );
    }
    const labels = {
      "capacity-four": "First exposure",
      "capacity-repeat": "Same file, retried",
      "capacity-restored": "After repair",
    };
    generations.forEach((report, index) => {
      const run = report.export.run;
      const label = Object.hasOwn(labels, run) ? labels[run] : run;
      const b = node("button");
      b.setAttribute("aria-label", "Generation " + (index + 1) + " · " + label);
      b.append(
        node("span", "Generation ", "generation-word"),
        index + 1 + " · " + label,
      );
      b.title = run;
      b.dataset.generation = index;
      b.onclick = () => open(index);
      switcher.append(b);
    });
    open(0);
  }

  function bookingFinding(data) {
    const booking = data.receivers.booking;
    const trial = booking?.transplant?.cases.find((c) => c.id === "five-seats");
    if (
      trial?.reference.status !== "observed" ||
      trial.candidate.status !== "observed"
    )
      return;
    const requested = booking.case_inputs?.[trial.id]?.seats;
    const reference = trial.reference.observation?.booked_seats;
    const candidate = trial.candidate.observation?.booked_seats;
    if (![requested, reference, candidate].every(Number.isSafeInteger)) return;
    if (requested === reference && requested === candidate)
      return (
        "The reference and candidate each booked all " +
        requested +
        " requested seats."
      );
    return (
      "For the same " +
      requested +
      "-seat request, the reference booked " +
      reference +
      " seats and the candidate booked " +
      candidate +
      "."
    );
  }

  function inspect(data, previousSite, previousCase, openGeneration) {
    const domains = Object.entries(data.receivers);
    const trials = data.schema === "ecopods.workflow.inspection.v2";
    const local =
      data.export.runtime === "ecopods.local-example.v1" ||
      (demo && snapshot.mode === "local-example");
    const generationIndex = demo ? snapshot.generations.indexOf(data) : 0;
    const firstTab = trials ? "trials" : "decisions";
    const lastCase = new Map();
    if (previousSite && previousCase) lastCase.set(previousSite, previousCase);
    let selected =
      (previousSite &&
        Object.hasOwn(data.receivers, previousSite) &&
        previousSite) ||
      domains.find(([, r]) => r.ecological_status === "incompatible")?.[0] ||
      domains.find(([, r]) => r.status === "held")?.[0] ||
      domains[0][0];
    let tab = firstTab;
    const effects = (r) =>
      r.receipts.filter((receipt) => receipt.body.disposition === "applied");
    const total = domains.reduce(
      (count, [, r]) => count + effects(r).length,
      0,
    );
    const signedLabel = (r) => {
      if (local) return "Delivery not run";
      if (!r.health?.healthy) return "Receipt evidence unavailable";
      const count = effects(r).length;
      return count === 1 ? "1 signed delivery" : count + " signed deliveries";
    };

    document.body.classList.add("workflow");
    document.body.classList.toggle("terrarium", trials);
    document.querySelector("h1").textContent = trials
      ? "Habitat trials"
      : "Where this file can go";
    document.querySelector(".header-label").textContent = trials
      ? "Terrarium"
      : "Export inspection";
    if (local)
      document.querySelector(".local").textContent = "Local business example";
    else if (demo)
      document.querySelector(".local").textContent =
        "OpenShell · Read-only snapshot";
    document.title = data.export.output + " · Eco-Pods";
    byId("summary").textContent =
      data.workflow + " · " + data.export.run + " · " + data.export.output;
    const finding = demo && bookingFinding(data);
    if (finding) byId("summary").after(node("p", finding, "business-finding"));
    else if (trials)
      byId("summary").after(
        node(
          "p",
          local
            ? "Each habitat ran the same case against both files on this machine. This example records business observations only."
            : "Each habitat uses its own consumer to test the reference and candidate in separate microVMs.",
          "section-note",
        ),
      );
    byId("route-title").textContent = trials ? "Habitats" : "Sandbox output";
    byId("evidence-title").textContent = "Receiver evidence";
    document.querySelector('label[for="artifact"]').textContent =
      "Exported file";
    const source = byId("artifact");
    source.replaceChildren(
      node("option", data.export.output + " · " + data.export.run),
    );
    source.disabled = true;
    byId("binding").textContent = "SHA-256  " + data.export.content;
    const headings = document.querySelectorAll(".panel-body > h3");
    headings[0].textContent = "Receiving environments";
    headings[1].textContent = "Input provenance";
    const counters = byId("counters");
    const allCases = domains.flatMap(([, r]) => r.transplant?.cases || []);
    const metrics = trials
      ? [
          [domains.length, "Habitats"],
          [allCases.filter(attempted).length, "Cases attempted"],
          local
            ? [
                allCases
                  .flatMap((c) => [c.reference, c.candidate])
                  .filter((arm) => arm.status === "observed").length,
                "Local observations",
              ]
            : [total, "Signed deliveries"],
        ]
      : [
          [Object.keys(data.export.inputs).length, "Mounted inputs"],
          [domains.length, "Receivers"],
          [total, "Signed effects"],
        ];
    metrics.forEach(([value, text]) => {
      const count = node("div", undefined, "counter");
      count.append(node("strong", value), node("span", text));
      counters.append(count);
    });
    for (const [name, input] of Object.entries(data.export.inputs)) {
      const detail = node("details", undefined, "row");
      detail.append(
        node(
          "summary",
          name +
            " · " +
            (input.received ? input.received.effect : "host input"),
        ),
        node("pre", pretty(input)),
      );
      byId("matrix").append(detail);
    }
    const origin = node("details", undefined, "cell-note");
    origin.append(
      node(
        "summary",
        local
          ? "Local run and export identity"
          : "Sandbox run and export identity",
      ),
      node(
        "pre",
        pretty({
          run: data.export.run,
          sandbox: data.export.sandbox,
          export: data.export_id,
          bytes: data.export.size,
          program: data.export.program,
          contract: data.contract,
          runtime: data.export.runtime,
        }),
      ),
    );
    byId("cell").replaceChildren(origin);
    if (trials) {
      const habitats = byId("routes");
      const side = habitats.parentElement;
      const provenance = node("details", undefined, "provenance");
      provenance.append(
        node("summary", "Export & input provenance"),
        node("p", data.export.output + " · " + data.export.run),
        byId("binding"),
        headings[1],
        byId("matrix"),
        origin,
      );
      side.replaceChildren(habitats, provenance);
    }
    const tabs = byId("tabs");
    tabs.replaceChildren();
    const views = trials
      ? [
          ["trials", "Consumer trials"],
          ["decisions", "Static preflight"],
          ["receipts", "Signed receipts"],
          ["routes", "Allowed routes"],
        ]
      : [
          ["decisions", "Contract checks"],
          ["receipts", "Receiver receipts"],
          ["routes", "Allowed routes"],
        ];
    for (const [key, text] of views) {
      const b = node("button", text);
      b.dataset.tab = key;
      b.onclick = () => {
        tab = key;
        render();
      };
      tabs.append(b);
    }
    function habitatButtons() {
      const list = byId("routes");
      for (const [name, r] of domains) {
        const b = node(
          "button",
          undefined,
          "route" + (r.status === "qualified" ? "" : " no"),
        );
        b.dataset.site = name;
        const [label, color] = trials
          ? ecology(r)
          : [r.status, r.status === "qualified" ? "" : "warn"];
        b.append(
          node("strong", name),
          tag(label, color),
          node(
            "small",
            trials
              ? signedLabel(r)
              : effects(r).length +
                  " recorded · " +
                  (r.entry ? "direct entry" : "upstream receipt required"),
            "effect-note",
          ),
        );
        b.onclick = () => {
          selected = name;
          if (trials && tab === "routes") tab = firstTab;
          render();
        };
        list.append(b);
      }
    }
    function trialPanel(panel, r) {
      const report = r.transplant;
      if (!report) {
        panel.append(
          node(
            "p",
            "No consumer trial record is available for this habitat.",
            "empty",
          ),
        );
        if (r.evidence_error)
          panel.append(node("p", r.evidence_error, "reason"));
        return;
      }
      panel.append(node("h3", "Trial order"));
      compareAttempts(panel, report.cases);
      if (r.memory_warning)
        panel.append(
          node(
            "p",
            "Earlier trial record · " + r.memory_warning,
            "memory-warning",
          ),
        );
      if (report.priority.length)
        panel.append(replayReason(report.priority, r.memory));
      else
        panel.append(
          node(
            "p",
            "The workflow supplied the starting order.",
            "section-note",
          ),
        );

      const details = node("section", undefined, "case-detail");
      details.id = "case-detail";
      const choose = (c) => {
        lastCase.set(selected, c.id);
        for (const b of matrix.querySelectorAll("button"))
          b.setAttribute("aria-pressed", String(b.dataset.case === c.id));
        showCase(details, c, r);
      };
      const matrix = caseTable(report.cases, r.case_matches || {}, choose);
      panel.append(matrix);
      const ran = report.cases.filter(attempted);
      const skipped = report.cases.length - ran.length;
      if (skipped && ran.length) {
        const end =
          skipped === 1
            ? " later case was skipped."
            : " later cases were skipped.";
        panel.append(
          node(
            "p",
            "Stopped after " + ran.at(-1).id + ". " + skipped + end,
            "schedule-stop",
          ),
        );
      }
      panel.append(details);
      const first =
        report.cases.find((c) => c.id === lastCase.get(selected)) ||
        ran.find(
          (c) =>
            c.reference.status === "unavailable" ||
            c.candidate.status === "unavailable" ||
            Object.values(r.case_matches?.[c.id] || {}).includes(false),
        ) ||
        report.cases[0];
      if (first) choose(first);
    }
    function compareAttempts(panel, cases) {
      if (!generationIndex) return;
      const previous = snapshot.generations[generationIndex - 1];
      const earlier = previous.receivers[selected]?.transplant?.cases;
      if (!earlier) return;
      const change =
        previous.export.content === data.export.content
          ? "Same candidate bytes as generation "
          : "Candidate bytes changed since generation ";
      const count = (rows) =>
        rows.filter(attempted).length + " of " + rows.length;
      panel.append(
        node(
          "p",
          change +
            generationIndex +
            ". Cases attempted went from " +
            count(earlier) +
            " to " +
            count(cases) +
            ".",
          "generation-change",
        ),
      );
    }
    function replayReason(priority, records) {
      const memory = node("details", undefined, "memory");
      memory.append(
        node(
          "summary",
          "Retried first after an earlier mismatch · " + priority.join(", "),
        ),
      );
      for (const record of records || []) {
        const row = node("div", undefined, "row");
        row.append(
          node("strong", record.case_id),
          node("div", "Earlier export · " + record.source_export, "mono break"),
          node("div", "Evidence · " + record.evidence, "mono break"),
        );
        memory.append(row);
        if (!openGeneration) continue;
        const earlier = snapshot.generations.findIndex(
          (g) => g.export_id === record.source_export,
        );
        if (earlier < 0) continue;
        const link = node(
          "button",
          "View generation " + (earlier + 1) + " observation",
          "earlier-case",
        );
        link.onclick = () => {
          openGeneration(earlier, record.case_id);
          document.querySelector('.case-choice[aria-pressed="true"]')?.focus();
        };
        row.append(link);
      }
      return memory;
    }
    function caseTable(cases, matches, choose) {
      const matrix = node("table", undefined, "trial-matrix");
      const head = matrix.createTHead().insertRow();
      for (const text of ["Case", "Reference", "Candidate"]) {
        const th = node("th", text);
        th.scope = "col";
        head.append(th);
      }
      const body = matrix.createTBody();
      let sequence = 0;
      for (const c of cases) {
        const row = body.insertRow();
        const th = node("th");
        th.scope = "row";
        const button = node("button", undefined, "case-choice");
        button.dataset.case = c.id;
        button.setAttribute("aria-controls", "case-detail");
        button.append(
          node("span", attempted(c) ? ++sequence : "—", "case-index"),
          node("span", c.id),
        );
        button.onclick = () => choose(c);
        th.append(button);
        row.append(th);
        for (const side of ["reference", "candidate"]) {
          const cell = row.insertCell();
          const arm = c[side];
          cell.append(tag(...armResult(arm, matches[c.id]?.[side])));
          if (arm.status === "observed") {
            const json = JSON.stringify(arm.observation);
            const preview = json.length > 96 ? json.slice(0, 95) + "…" : json;
            cell.append(node("code", preview, "result-preview"));
          }
        }
      }
      return matrix;
    }
    function showCase(panel, c, r) {
      const spec = node("dl", undefined, "case-spec");
      const field = (label, value) => {
        const short = JSON.stringify(value);
        const dd = node("dd");
        dd.append(node("pre", short.length <= 80 ? short : pretty(value)));
        spec.append(node("dt", label), dd);
      };
      if (r.case_inputs && Object.hasOwn(r.case_inputs, c.id))
        field("Case input", r.case_inputs[c.id]);
      field("Expected response", c.expect);
      const arms = node("div", undefined, "arms");
      for (const [key, name] of [
        ["reference", "Reference"],
        ["candidate", "Candidate"],
      ])
        arms.append(armView(name, c[key], r.case_matches?.[c.id]?.[key]));
      const report = r.transplant;
      const identity = node("details", undefined, "trial-identity");
      identity.append(
        node("summary", "Trial identity & input digest"),
        node(
          "pre",
          pretty({
            habitat: report.habitat,
            runtime: report.runtime,
            workflow_digest: report.workflow_digest,
            program_sha256: report.program_sha256,
            input_sha256: c.input_sha256,
            reference_sha256: report.reference_sha256,
            candidate_sha256: report.candidate_sha256,
            reference_binding: c.reference.binding,
            candidate_binding: c.candidate.binding,
          }),
        ),
      );
      panel.replaceChildren(
        node("h3", c.id + " · consumer observations"),
        spec,
        arms,
        identity,
      );
    }
    function armView(name, arm, matches) {
      const box = node("section", undefined, "arm");
      const result = armResult(arm, matches);
      box.dataset.tone = result[1];
      const heading = node("div", undefined, "arm-heading");
      heading.append(node("h4", name), tag(...result));
      box.append(heading);
      if (arm.sandbox)
        box.append(
          node(
            "small",
            (local ? "Local observation · " : "Sandbox · ") + arm.sandbox,
            "arm-origin",
          ),
        );
      if (arm.status === "observed")
        box.append(node("pre", pretty(arm.observation), "observation"));
      else
        box.append(
          node(
            "p",
            arm.status === "not_run"
              ? "Case skipped after the earlier mismatch."
              : arm.reason,
            "reason",
          ),
        );
      return box;
    }
    function armResult(arm, matches) {
      if (arm.status === "not_run") return ["Skipped", "neutral"];
      if (arm.status === "unavailable") return ["Unavailable", "unavailable"];
      if (matches === true) return ["Matches", ""];
      if (matches === false) return ["Differs", "warn"];
      return ["Observed", "blue"];
    }
    function checks(panel, r) {
      if (trials)
        panel.append(
          node(
            "p",
            "The host checked both files against this receiver’s JSON contract.",
            "section-note",
          ),
        );
      for (const [name, outcome] of [
        ["Candidate", r.checks.candidate],
        ["Reference", r.checks.reference],
      ]) {
        panel.append(node("h3", name));
        for (const check of outcome.checks) {
          const row = node("div", undefined, "row");
          row.append(
            tag(check.passed ? "Pass" : "Fail", check.passed ? "" : "warn"),
            document.createTextNode("  " + check.id),
            node("div", (check.path || "/") + " · " + check.message, "reason"),
          );
          if (check.instance_path !== undefined)
            row.append(
              node(
                "div",
                "Consumer input · " + (check.instance_path || "/"),
                "reason",
              ),
            );
          panel.append(row);
        }
      }
    }
    function receipts(panel, r) {
      if (local) {
        panel.append(
          node(
            "p",
            "This local example ends at the consumer observation. Run it with OpenShell to deliver the file and collect a signed receipt.",
            "empty",
          ),
        );
        return;
      }
      if (!r.health?.healthy)
        panel.append(
          node("p", "The receiver cannot corroborate its records.", "reason"),
        );
      if (!r.receipts.length)
        panel.append(
          node(
            "p",
            "No verified delivery receipt for this export at " + selected + ".",
            "empty",
          ),
        );
      for (const receipt of r.receipts) {
        const info = receipt.body;
        const detail = node("details", undefined, "entry");
        detail.append(
          node(
            "summary",
            (info.effect_id || info.operation) + " · " + info.disposition,
          ),
          node(
            "p",
            info.source_effect_id
              ? "Received from " + info.source_effect_id
              : "Direct entry",
            "reason",
          ),
          node("pre", pretty(receipt)),
        );
        panel.append(detail);
      }
    }
    function routeMap(panel) {
      panel.append(
        node(
          "h3",
          local ? "Permitted handoffs" : "Recorded handoffs for this file",
        ),
      );
      const edge = (from, to) => {
        const dest = data.receivers[to];
        const actual = effects(dest).filter(({ body }) =>
          from === null
            ? !body.source_effect_id
            : body.source_effect_id?.split("/")[0] === from,
        );
        const line = node("button", undefined, "handoff");
        const label = from === null ? data.export.output : from;
        const status = actual.length
          ? ["Signed", ""]
          : local
            ? ["Permitted", "neutral"]
            : dest.health?.healthy
              ? ["No receipt", "neutral"]
              : ["Evidence unavailable", "unavailable"];
        line.append(node("strong", label + " → " + to), tag(...status));
        for (const { body } of actual)
          line.append(
            node(
              "small",
              (body.source_effect_id ? body.source_effect_id + " → " : "") +
                body.effect_id,
              "effect-note",
            ),
          );
        line.onclick = () => {
          selected = to;
          tab = actual.length ? "receipts" : firstTab;
          render();
          tabs.querySelector('[aria-pressed="true"]').focus();
        };
        panel.append(line);
      };
      for (const [name, recipient] of domains)
        if (recipient.entry) edge(null, name);
      for (const [name, recipient] of domains)
        for (const dest of recipient.routes) edge(name, dest);
      if (data.roots.length) panel.append(node("h3", "Source allowance"));
      for (const root of data.roots) {
        const row = node("div", undefined, "row");
        row.append(
          node("strong", root.id),
          node(
            "div",
            root.spent +
              " signed · " +
              root.reserved +
              " reserved · " +
              root.budget +
              " total",
            "reason",
          ),
        );
        panel.append(row);
      }
    }
    function trialHeading(r) {
      const title = byId("evidence-title");
      const header = title.closest(".panel-head");
      if (tab === "routes") {
        title.textContent = "Receiving network";
        header.replaceChildren(title);
        return;
      }
      const [status, color, description] = ecology(r);
      const heading = node("div", undefined, "habitat-heading");
      title.textContent = selected;
      heading.append(title, tag(status, color));
      const decision = node("div", undefined, "admission");
      decision.append(node("strong", admission[r.status] || r.status));
      if (!r.checks.reference.passed || !r.checks.candidate.passed)
        decision.append(node("span", "Static preflight failed"));
      decision.append(node("span", signedLabel(r)));
      header.replaceChildren(
        heading,
        node("p", description, "verdict"),
        decision,
      );
      if (r.delivery_error)
        header.append(
          node("p", "Delivery attempt · " + r.delivery_error, "delivery-error"),
        );
    }
    function render() {
      const panel = byId("evidence");
      panel.replaceChildren();
      for (const b of byId("routes").children)
        b.setAttribute("aria-pressed", String(b.dataset.site === selected));
      for (const b of tabs.children)
        b.setAttribute("aria-pressed", String(b.dataset.tab === tab));
      const r = data.receivers[selected];
      if (trials) trialHeading(r);
      else if (tab !== "routes") panel.append(node("h3", selected));
      if (tab === "trials") trialPanel(panel, r);
      else if (tab === "decisions") checks(panel, r);
      else if (tab === "receipts") receipts(panel, r);
      else routeMap(panel);
    }
    byId("raw").textContent = pretty(data);
    habitatButtons();
    render();
    return () => selected;
  }
})();
