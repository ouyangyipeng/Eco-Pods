(() => {
  "use strict";
  const data = JSON.parse(document.getElementById("eco-data").textContent);
  const byId = (id) => document.getElementById(id);
  const node = (tag, text, cls) => {
    const el = document.createElement(tag);
    if (text !== undefined) el.textContent = String(text);
    if (cls) el.className = cls;
    return el;
  };
  const tag = (name, style) => node("span", name, "tag " + (style || ""));
  const pretty = (value) => JSON.stringify(value, null, 2);
  const domains = Object.entries(data.receivers);
  let selected =
    domains.find(([, r]) => r.status === "held")?.[0] || domains[0][0];
  let tab = "decisions";
  const effects = (r) =>
    r.receipts.filter((receipt) => receipt.body.disposition === "applied");
  const total = domains.reduce((count, [, r]) => count + effects(r).length, 0);

  document.body.classList.add("workflow");
  document.querySelector("h1").textContent = "Where this file can go";
  document.querySelector(".header-label").textContent = "Export inspection";
  document.title = data.export.output + " · Eco-Pods";
  byId("summary").textContent =
    data.workflow + " · " + data.export.run + " · " + data.export.output;
  byId("route-title").textContent = "Sandbox output";
  byId("evidence-title").textContent = "Receiver evidence";
  document.querySelector('label[for="artifact"]').textContent = "Exported file";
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
  [
    [Object.keys(data.export.inputs).length, "Mounted inputs"],
    [domains.length, "Receivers"],
    [total, "Signed effects"],
  ].forEach(([value, text]) => {
    const count = node("div", undefined, "counter");
    count.append(node("strong", value), node("span", text));
    counters.append(count);
  });
  for (const [name, input] of Object.entries(data.export.inputs)) {
    const detail = node("details", undefined, "row");
    detail.append(
      node(
        "summary",
        name + " · " + (input.received ? input.received.effect : "host input"),
      ),
      node("pre", pretty(input)),
    );
    byId("matrix").append(detail);
  }
  const origin = node("details", undefined, "cell-note");
  origin.append(
    node("summary", "Sandbox run and export identity"),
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
  const tabs = byId("tabs");
  tabs.replaceChildren();
  for (const [key, text] of [
    ["decisions", "Contract checks"],
    ["receipts", "Receiver receipts"],
    ["routes", "Allowed routes"],
  ]) {
    const b = node("button", text);
    b.dataset.tab = key;
    b.onclick = () => {
      tab = key;
      render();
    };
    tabs.append(b);
  }
  function routes() {
    const list = byId("routes");
    list.replaceChildren();
    for (const [name, r] of domains) {
      const b = node(
        "button",
        undefined,
        "route" + (r.status === "qualified" ? "" : " no"),
      );
      b.setAttribute("aria-pressed", String(selected === name));
      b.append(
        node("strong", name),
        tag(r.status, r.status === "qualified" ? "" : "warn"),
        node(
          "small",
          effects(r).length +
            " recorded · " +
            (r.entry ? "direct entry" : "upstream receipt required"),
          "effect-note",
        ),
      );
      b.onclick = () => {
        selected = name;
        render();
      };
      list.append(b);
    }
  }
  function checks(panel, r) {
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
        panel.append(row);
      }
    }
  }
  function receipts(panel, r) {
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
    panel.append(node("h3", "Recorded handoffs for this file"));
    const edge = (from, to) => {
      const dest = data.receivers[to];
      const actual = effects(dest).find(({ body }) =>
        from === null
          ? !body.source_effect_id
          : body.source_effect_id?.split("/")[0] === from,
      );
      const line = node("button", undefined, "handoff");
      const label = from === null ? data.export.output : from;
      line.append(
        node("strong", label + " → " + to),
        tag(actual ? "Signed" : "No receipt", actual ? "" : "neutral"),
      );
      if (actual)
        line.append(node("small", actual.body.effect_id, "effect-note"));
      line.onclick = () => {
        selected = to;
        tab = actual ? "receipts" : "decisions";
        render();
      };
      panel.append(line);
    };
    for (const [name, recipient] of domains)
      if (recipient.entry) edge(null, name);
    for (const [name, recipient] of domains)
      for (const dest of recipient.routes) edge(name, dest);
    panel.append(node("h3", "Source allowance"));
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
  function render() {
    routes();
    const panel = byId("evidence");
    panel.replaceChildren();
    for (const b of tabs.children)
      b.setAttribute("aria-pressed", String(b.dataset.tab === tab));
    const r = data.receivers[selected];
    if (tab !== "routes") panel.append(node("h3", selected));
    if (tab === "decisions") checks(panel, r);
    else if (tab === "receipts") receipts(panel, r);
    else routeMap(panel);
  }
  byId("raw").textContent = pretty(data);
  render();
})();
