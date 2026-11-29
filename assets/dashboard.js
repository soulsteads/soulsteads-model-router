(() => {
  "use strict";

  const byId = (id) => document.getElementById(id);
  const form = byId("access-form");
  const keyInput = byId("operator-key");
  const refreshButton = byId("refresh-button");
  const signoutButton = byId("signout-button");
  const notice = byId("notice");
  const connection = byId("connection-state");
  const lastUpdated = byId("last-updated");
  const summary = byId("summary");
  const routesNode = byId("routes");
  const probesNode = byId("probes");
  const policyNode = byId("policy");
  const filter = byId("route-filter");

  let bearerKey = null;
  let generation = 0;
  let activeController = null;
  let payload = null;

  function element(name, text, className) {
    const node = document.createElement(name);
    if (text !== undefined) node.textContent = text;
    if (className) node.className = className;
    return node;
  }

  function clear(node) {
    node.replaceChildren();
  }

  function value(value) {
    if (value === null || value === undefined || value === "") return "Unavailable";
    return String(value);
  }

  function number(value) {
    return typeof value === "number" ? new Intl.NumberFormat().format(value) : "Unavailable";
  }

  function age(value) {
    if (typeof value !== "number") return "Unavailable";
    if (value < 60) return `${value}s ago`;
    if (value < 3600) return `${Math.floor(value / 60)}m ago`;
    return `${Math.floor(value / 3600)}h ago`;
  }

  function percent(value) {
    return typeof value === "number" ? `${value.toFixed(1)}%` : "Unavailable";
  }

  function setNotice(message, state) {
    notice.textContent = message;
    notice.className = `notice${state ? ` ${state}` : ""}`;
  }

  function setConnection(label, state) {
    connection.textContent = label;
    connection.className = `badge ${state}`;
  }

  function setActions(connected) {
    refreshButton.disabled = !connected;
    signoutButton.disabled = !connected;
  }

  function empty(node, message) {
    clear(node);
    node.append(element("p", message, "empty"));
  }

  function clearData(message) {
    payload = null;
    empty(summary, "No router status loaded.");
    empty(routesNode, "No route data loaded.");
    empty(probesNode, "No probe data loaded.");
    empty(policyNode, "No policy context loaded.");
    lastUpdated.textContent = "No status loaded";
    setNotice(message || "Enter an operator bearer key to load status.");
  }

  function stat(label, amount) {
    const card = element("article", undefined, "stat");
    card.append(element("span", label, "stat-label"));
    card.append(element("strong", amount, "stat-value"));
    return card;
  }

  function definitionList(entries) {
    const list = element("dl");
    for (const [label, data] of entries) {
      list.append(element("dt", label));
      list.append(element("dd", data));
    }
    return list;
  }

  function renderSummary(data) {
    clear(summary);
    const routes = data.routes && typeof data.routes === "object" ? Object.values(data.routes) : [];
    summary.append(
      stat("Requests total", number(data.requests_total)),
      stat("Rejected total", number(data.rejects_total)),
      stat("Upstream errors", number(data.upstream_errors_total)),
      stat("Reported routes", data.routes && typeof data.routes === "object" ? number(routes.length) : "Unavailable"),
    );
  }

  function matchesRoute(name, route, query) {
    if (!query) return true;
    return [name, route.model, route.state].some((part) => value(part).toLowerCase().includes(query));
  }

  function renderRoutes(data) {
    clear(routesNode);
    const routes = data.routes && typeof data.routes === "object" ? Object.entries(data.routes) : [];
    const query = filter.value.trim().toLowerCase();
    const visible = routes.filter(([name, route]) => route && matchesRoute(name, route, query));
    if (!visible.length) {
      routesNode.append(element("p", routes.length ? "No routes match this filter." : "No routes were reported by the router.", "empty"));
      return;
    }
    visible.sort(([left], [right]) => left.localeCompare(right));
    for (const [name, route] of visible) {
      const card = element("article", undefined, "route-card");
      const heading = element("h3", name);
      const state = value(route.state);
      const badge = element("span", state.replaceAll("_", " "), `badge ${state}`);
      heading.append(document.createTextNode(" "));
      heading.append(badge);
      card.append(heading);
      card.append(element("p", `Model: ${value(route.model)}`, "route-meta"));
      card.append(definitionList([
        ["Model presence", route.model_present === true ? "Present" : route.model_present === false ? "Missing" : "Unavailable"],
        ["Capacity", typeof route.active === "number" && typeof route.limit === "number" ? `${route.active} active / ${route.limit} limit` : "Unavailable"],
        ["Attempts, lifetime", number(route.attempts_total)],
        ["Attempts, 5 min", number(route.attempts_5m)],
        ["Traffic, lifetime", percent(route.traffic_percent_total)],
        ["Traffic, 5 min", percent(route.traffic_percent_5m)],
        ["Last checked", age(route.last_checked_age_seconds)],
        ["Last qualified", age(route.last_qualified_age_seconds)],
      ]));
      routesNode.append(card);
    }
  }

  function probeItem(routeName, label, probe) {
    const item = element("article", undefined, "item");
    const status = probe && typeof probe === "object"
      ? `${value(probe.stage)}: ${value(probe.outcome)}${typeof probe.http_status === "number" ? ` (${probe.http_status})` : ""}`
      : "Unavailable";
    item.append(element("strong", `${routeName} — ${label}`));
    item.append(element("span", status));
    if (probe && typeof probe === "object") {
      item.append(element("span", `Observed ${age(probe.age_seconds)} · latency ${typeof probe.latency_ms === "number" ? `${probe.latency_ms} ms` : "Unavailable"}`));
    }
    return item;
  }

  function renderProbes(data) {
    clear(probesNode);
    const list = element("div", undefined, "list");
    const routes = data.routes && typeof data.routes === "object" ? Object.entries(data.routes).sort(([a], [b]) => a.localeCompare(b)) : [];
    let count = 0;
    for (const [name, route] of routes) {
      if (route.last_probe) {
        list.append(probeItem(name, "Latest", route.last_probe));
        count += 1;
      }
      if (route.last_failed_probe) {
        list.append(probeItem(name, "Last failed", route.last_failed_probe));
        count += 1;
      }
    }
    if (!count) list.append(element("p", "No probe diagnostics are available yet.", "empty"));
    probesNode.append(list);
  }

  function renderPolicy(data) {
    clear(policyNode);
    const list = element("div", undefined, "list");
    const audit = data.audit && typeof data.audit === "object" ? data.audit : {};
    const leases = Array.isArray(data.leases) ? data.leases : null;
    const policies = audit.routing_policies && typeof audit.routing_policies === "object" ? Object.entries(audit.routing_policies) : [];
    const context = element("article", undefined, "item");
    context.append(element("strong", "Policy generation"));
    context.append(element("span", `Generation ${value(audit.policy_generation)} · policy identity ${value(audit.policy_sha256)}`));
    list.append(context);
    const affinity = element("article", undefined, "item");
    affinity.append(element("strong", "Affinity leases"));
    affinity.append(element("span", `${leases ? `${number(leases.length)} active` : "Count unavailable"} · lease TTL ${typeof data.lease_ttl_seconds === "number" ? `${data.lease_ttl_seconds}s` : "Unavailable"}`));
    list.append(affinity);
    for (const [name, policy] of policies.sort(([a], [b]) => a.localeCompare(b))) {
      const item = element("article", undefined, "item");
      item.append(element("strong", `Routing policy: ${name}`));
      item.append(element("span", `Mode ${value(policy.mode)} · version ${value(policy.version)} · identity ${value(policy.policy_sha256)}`));
      list.append(item);
    }
    policyNode.append(list);
  }

  function render(data) {
    renderSummary(data);
    renderRoutes(data);
    renderProbes(data);
    renderPolicy(data);
  }

  function signOut(message) {
    generation += 1;
    bearerKey = null;
    keyInput.value = "";
    filter.value = "";
    if (activeController) activeController.abort();
    activeController = null;
    setActions(false);
    setConnection("Not connected", "muted");
    clearData(message || "Signed out. Status data was cleared.");
    keyInput.focus();
  }

  async function loadStatus() {
    if (!bearerKey) return;
    generation += 1;
    const ownGeneration = generation;
    if (activeController) activeController.abort();
    const controller = new AbortController();
    activeController = controller;
    setNotice("Loading current router status…", "pending");
    setConnection("Loading", "muted");
    try {
      const response = await fetch("/status", {
        method: "GET",
        cache: "no-store",
        credentials: "omit",
        redirect: "error",
        headers: { Authorization: `Bearer ${bearerKey}` },
        signal: controller.signal,
      });
      if (ownGeneration !== generation || !bearerKey) return;
      if (response.status === 401 || response.status === 403) {
        signOut("Operator authentication failed. Status data was cleared.");
        return;
      }
      if (!response.ok) throw new Error("status request failed");
      const data = await response.json();
      if (ownGeneration !== generation || !bearerKey) return;
      payload = data;
      render(payload);
      setActions(true);
      setConnection("Connected", "serving");
      lastUpdated.textContent = `Updated ${new Date().toLocaleTimeString()}`;
      setNotice("Current status loaded. Refresh is read-only.");
    } catch (error) {
      if (error.name === "AbortError" || ownGeneration !== generation || !bearerKey) return;
      setConnection("Read failed", "stale");
      setNotice(payload ? "Refresh failed. Showing the last loaded status." : "Status could not be read. Refresh to try again.", "error");
    } finally {
      if (ownGeneration === generation) activeController = null;
    }
  }

  form.addEventListener("submit", (event) => {
    event.preventDefault();
    const candidate = keyInput.value;
    keyInput.value = "";
    if (!candidate) {
      setNotice("Enter an operator bearer key.", "error");
      return;
    }
    filter.value = "";
    clearData();
    bearerKey = candidate;
    setActions(true);
    loadStatus();
  });
  refreshButton.addEventListener("click", loadStatus);
  signoutButton.addEventListener("click", () => signOut());
  filter.addEventListener("input", () => {
    if (payload) renderRoutes(payload);
  });
  clearData();
  keyInput.disabled = false;
  byId("connect-button").disabled = false;
  window.addEventListener("pagehide", () => signOut());
})();
