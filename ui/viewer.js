(() => {
  "use strict";
  const $ = (id) => document.getElementById(id);
  const data = JSON.parse($("eco-data").textContent);
  const node = (name, value, cls) => {
    const element = document.createElement(name);
    if (cls) element.className = cls;
    if (value !== undefined) element.textContent = String(value);
    return element;
  };
  const badge = (name, style) => node("span", name, "tag " + (style || ""));
  const prettify = (value) => JSON.stringify(value, null, 2);
  const short = (value) => value.slice(0, 12);
  const sites = ["review", "preview"];
  const title = (site) =>
    site === "review" ? "Private review" : "Current preview";
  const options = (select, list) =>
    list.forEach(([key, text]) => {
      const o = node("option", text);
      o.value = String(key);
      select.append(o);
    });
  const table = (heads) => {
    const result = node("table"),
      head = node("tr");
    heads.forEach((text) => head.append(node("th", text)));
    result.createTHead().append(head);
    result.createTBody();
    return result;
  };
  const line = (key, val) => {
    const row = node("div", undefined, "row");
    row.append(node("strong", key), node("div", val, "mono break"));
    return row;
  };
  const counter = (value, label) => {
    const el = node("div", undefined, "counter");
    el.append(node("strong", value), node("span", label));
    return el;
  };
  const byDigest = new Map(
    data.artifacts.map((a) => [a.evaluation.trial.candidate_digest, a]),
  );
  const origin = (digest) => {
    const req = data.checkpoint?.requests.find((r) => r.artifact === digest);
    return req ? req.roots.join(" + ") : "Artifact";
  };
  let selected = byDigest.has(data.selection)
    ? data.selection
    : data.events.find((e) => e.op === data.selection && data.selection)
        ?.artifact || byDigest.keys().next().value;
  let activeTab = "timeline",
    cellKey = "candidate-preview",
    windowSize = 1,
    order = "habitat";

  function renderTrials() {
    const item = byDigest.get(selected);
    if (!item) return;
    const report = item.evaluation.trial;
    const siteTrial = (site) => (item.trials ? item.trials[site] : report);
    $("binding").textContent = selected;
    $("summary").textContent =
      "Cross-trial evidence and receiver-confirmed effects · " + report.backend;
    $("routes").replaceChildren();
    sites.forEach((site) => {
      const route = node(
        "button",
        undefined,
        "route" + (item[site] ? "" : " no"),
      );
      const status =
        item.sites?.[site]?.status || (item[site] ? "qualified" : "held");
      const label = {
        qualified: "Trial qualified",
        held: "On hold",
        stale: "New trial required",
        unavailable: "Evidence unavailable",
      }[status];
      route.append(
        node("strong", title(site)),
        badge(label, item[site] ? "" : "warn"),
      );
      const known = data.ledger.domains.find(
        (d) => d.habitat === site,
      )?.healthy;
      const effects = data.ledger.effects.filter(
        (e) => e.habitat === site && e.digest === selected,
      );
      const actions = [...new Set(effects.map((e) => e.action))].join(", ");
      const fact = !known
        ? "Receiver evidence incomplete"
        : effects.length
          ? effects.length + " recorded · " + actions
          : "No recorded effect";
      route.append(node("small", fact, "effect-note"));
      route.onclick = () => {
        cellKey = "candidate-" + site;
        renderTrials();
      };
      $("routes").append(route);
    });
    const matrix = table(["Version", "Review", "Preview"]);
    for (const role of ["reference", "candidate"]) {
      const row = node("tr");
      row.append(node("td", role === "reference" ? "Reference" : "Candidate"));
      sites.forEach((site) => {
        const c = siteTrial(site)?.cells.find(
          (entry) => entry.role === role && entry.habitat === site,
        );
        const td = node("td"),
          key = role + "-" + site;
        if (c) {
          const b = node(
            "button",
            undefined,
            "cell" + (key === cellKey ? " active" : ""),
          );
          b.append(
            badge(
              c.passed
                ? "Passed"
                : c.status === "unavailable"
                  ? "Unavailable"
                  : "Failed",
              c.passed ? "" : "warn",
            ),
          );
          b.setAttribute(
            "aria-label",
            role + " " + site + " " + (c.passed ? "passed" : "failed"),
          );
          b.onclick = () => {
            cellKey = key;
            renderTrials();
          };
          td.append(b);
        }
        row.append(td);
      });
      matrix.tBodies[0].append(row);
    }
    $("matrix").replaceChildren(matrix);
    const selectedSite = cellKey.split("-")[1];
    const c = siteTrial(selectedSite)?.cells.find(
      (entry) => entry.role + "-" + entry.habitat === cellKey,
    );
    $("cell").replaceChildren();
    if (!c) return;
    const box = node("div", undefined, "cell-note");
    box.append(
      badge("Isolated trial", "blue"),
      node("h3", title(c.habitat) + " · " + c.role),
    );
    const steps = table(["Build", "Observed", "Expected"]);
    const state = (s) =>
      c.habitat === "preview" ? "current " + s.latest : s.archive.join(", ");
    c.trace.forEach((step) => {
      const row = node("tr");
      [step.event.build, state(step.after), state(step.expected)].forEach((v) =>
        row.append(node("td", v)),
      );
      steps.tBodies[0].append(row);
    });
    box.append(steps);
    if (c.reason) box.append(node("p", c.reason, "reason"));
    $("cell").append(box);
  }

  function renderTimeline(body) {
    const events = data.events.filter((e) => e.artifact === selected);
    for (const e of events) {
      const item = node("details", undefined, "entry"),
        summary = node("summary");
      const labels = {
        trial: ["Trial recorded", "blue"],
        authorized: ["Authorized", "neutral"],
        receipt: ["Receipt recorded", ""],
        decision: ["Held / refused", "warn"],
      };
      const label = labels[e.kind] || [e.kind, "neutral"];
      summary.append(
        badge(...label),
        document.createTextNode(
          "  " + (e.habitat ? title(e.habitat) : "Coordinator"),
        ),
      );
      item.append(
        summary,
        node(
          "span",
          "#" +
            e.seq +
            " · " +
            new Date(e.at * 1000).toISOString() +
            (e.op ? " · " + e.op : ""),
          "mono",
        ),
        node("div", e.detail, "reason"),
      );
      if (data.selection && e.op === data.selection) item.open = true;
      body.append(item);
    }
    if (!events.length)
      body.append(node("p", "No events recorded for this artifact.", "empty"));
  }

  function renderReceipts(body) {
    const unavailable = data.ledger.domains.filter((x) => !x.healthy);
    if (unavailable.length)
      body.append(
        node(
          "p",
          "Incomplete evidence. Unverified records from " +
            unavailable.map((x) => title(x.habitat)).join(", ") +
            " are excluded.",
          "reason",
        ),
      );
    const list = data.receipts.filter((r) => r.body.digest === selected);
    if (!list.length)
      body.append(
        node(
          "p",
          "No verified receiver record is available for this artifact.",
          "empty",
        ),
      );
    for (const receipt of list) {
      const r = receipt.body,
        details = node("details", undefined, "row");
      details.append(
        node("summary", r.operation + " · " + r.disposition),
        line("Receiving habitat", title(r.habitat)),
        node("pre", prettify(receipt)),
      );
      body.append(details);
    }
  }

  function renderReplay(body) {
    body.append(
      badge("Hypothetical replay", "blue"),
      node(
        "p",
        "The same saved checkpoint is replayed without contacting a receiver. Time is measured in scheduler ticks.",
        "empty",
      ),
    );
    if (!data.checkpoint) {
      body.append(
        node("p", "No dispatch checkpoint in this snapshot.", "empty"),
      );
      return;
    }
    if (data.run_status === "incomplete")
      body.append(
        node(
          "p",
          "The observed dispatch did not record a completion. Its projected results cannot be compared with a completed run.",
          "reason",
        ),
      );
    const controls = node("div", undefined, "filters");
    const select = (label, choices, current, change) => {
      const control = node("label", label),
        menu = node("select");
      options(menu, choices);
      menu.value = String(current);
      menu.onchange = () => {
        change(menu.value);
        renderEvidence();
      };
      control.append(menu);
      controls.append(control);
    };
    select(
      "Window width",
      [
        [1, "1 contact"],
        [2, "2 contacts"],
        [3, "3 contacts"],
      ],
      windowSize,
      (v) => {
        windowSize = Number(v);
      },
    );
    select(
      "Ordering",
      [
        ["habitat", "Downstream reach"],
        ["deadline", "Deadline baseline"],
      ],
      order,
      (v) => {
        order = v;
      },
    );
    body.append(controls);
    const result = data.replays.find(
      (r) => r.width === windowSize && r.order === order,
    );
    const output = table([
      "Operation",
      "Observed tick",
      "Replay tick",
      "Projection",
    ]);
    for (const d of result?.decisions || []) {
      const actual = data.live.find((item) => item.op === d.op);
      const row = node("tr");
      [d.op, actual ? actual.tick : "—", d.tick, d.result].forEach((v) =>
        row.append(node("td", v)),
      );
      output.tBodies[0].append(row);
    }
    body.append(output);
  }

  function renderEvidence() {
    const body = $("evidence");
    body.replaceChildren();
    document
      .querySelectorAll("[data-view]")
      .forEach((b) =>
        b.setAttribute("aria-pressed", String(b.dataset.view === activeTab)),
      );
    if (activeTab === "timeline") renderTimeline(body);
    if (activeTab === "receipts") renderReceipts(body);
    if (activeTab === "replay") renderReplay(body);
  }
  $("counters").append(
    counter(byDigest.size, "Artifacts"),
    counter(data.ledger.effects.length, "Recorded effects"),
    counter(data.receipts.length, "Receiver records"),
  );
  for (const h of data.ledger.domains.filter((x) => !x.healthy || x.paused)) {
    const message = node("p", undefined, "cell-note");
    message.append(
      badge(h.healthy ? "Paused" : "Evidence incomplete", "warn"),
      document.createTextNode(
        "  " + title(h.habitat) + " · " + (h.issues.join(" · ") || h.reason),
      ),
    );
    $("health").append(message);
  }
  options(
    $("artifact"),
    [...byDigest.keys()].map((d) => [d, origin(d) + " · " + short(d)]),
  );
  if (selected) $("artifact").value = selected;
  $("artifact").onchange = (e) => {
    selected = e.target.value;
    renderTrials();
    renderEvidence();
  };
  document.querySelectorAll("[data-view]").forEach((b) => {
    b.onclick = () => {
      activeTab = b.dataset.view;
      renderEvidence();
    };
  });
  $("raw").textContent = prettify(data);
  renderTrials();
  renderEvidence();
})();
