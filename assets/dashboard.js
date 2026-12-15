(() => {
  "use strict";

  const byId = (id) => document.getElementById(id);
  const form = byId("access-form");
  const keyInput = byId("operator-key");
  const refreshButton = byId("refresh-button");
  const signoutButton = byId("signout-button");
  const sessionMode = document.body.hasAttribute("data-operator-session");
  const notice = byId("notice");
  const connection = byId("connection-state");
  const lastUpdated = byId("last-updated");
  const summary = byId("summary");
  const routesNode = byId("routes");
  const probesNode = byId("probes");
  const policyNode = byId("policy");
  const filter = byId("route-filter");
  const eligibilityFilter = byId("route-eligibility-filter");
  const resultCount = byId("route-result-count");
  const routeDetail = byId("route-detail-content");
  const downloadButton = byId("download-diagnostics");
  const aliasNode = byId("alias-catalog");
  const aliasFilter = byId("alias-filter");
  const routingNode = byId("routing-policies");
  const routingFilter = byId("routing-policy-filter");
  const navigation = [...byId("operator-nav").querySelectorAll("a[href]")];

  function syncNavigation() {
    const active = navigation.find((link) => link.hash === location.hash) ?? navigation[0];
    for (const link of navigation) {
      if (link === active) link.setAttribute("aria-current", "location");
      else link.removeAttribute("aria-current");
    }
  }

  let bearerKey = null;
  let generation = 0;
  let activeController = null;
  let payload = null;
  let selectedRoute = null;
const routingPreviews = new Map();

  // These are server-defined status vocabulary, not arbitrary identifiers.
  const healthLabels = new Set(["unknown", "unreachable", "reachable", "advertised", "ready", "serving", "stale", "cooling_down"]);
  const probeStages = new Set(["discovery", "readiness", "serving"]);
  const probeOutcomes = new Set(["success", "http_error", "invalid_response", "timeout", "transport_error", "expected_model_missing", "skipped_busy"]);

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
    signoutButton.disabled = !sessionMode && !connected;
    filter.disabled = !connected || !payload;
    eligibilityFilter.disabled = !connected || !payload;
    downloadButton.disabled = !connected || !payload;
    aliasFilter.disabled = !connected || !payload;
    routingFilter.disabled = !connected || !payload;
  }

  function empty(node, message) {
    clear(node);
    node.append(element("p", message, "empty"));
  }

  function clearData(message) {
    payload = null;
    routingPreviews.clear();
    empty(summary, "No router status loaded.");
    empty(routesNode, "No route data loaded.");
    empty(probesNode, "No probe data loaded.");
    empty(policyNode, "No policy context loaded.");
    empty(aliasNode, "No alias data loaded.");
    aliasFilter.value = "";
    empty(routingNode, "No routing policy data loaded.");
    routingFilter.value = "";
    resultCount.textContent = "No route status loaded.";
    empty(routeDetail, "Select a route to inspect its status snapshot.");
    selectedRoute = null;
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
    const hasRoutes = data.routes && typeof data.routes === "object" && !Array.isArray(data.routes);
    const routes = hasRoutes ? Object.values(data.routes) : [];
    const eligibility = routes.map(routeEligibility);
    summary.append(
      stat("Requests total", number(data.requests_total)),
      stat("Rejected total", number(data.rejects_total)),
      stat("Upstream errors", number(data.upstream_errors_total)),
      stat("Reported routes", hasRoutes ? number(routes.length) : "Unavailable"),
      stat("Eligible now", hasRoutes ? number(eligibility.filter((state) => state === "eligible").length) : "Unavailable"),
      stat("At capacity", hasRoutes ? number(eligibility.filter((state) => state === "full").length) : "Unavailable"),
      stat("Needs attention", hasRoutes ? number(eligibility.filter((state) => state !== "eligible").length) : "Unavailable"),
    );
  }

  function routeEligibility(route) {
    if (!route || typeof route !== "object") return "unknown";
    if (route.enabled === false) return "disabled";
    if (route.enabled !== true) return "unknown";
    if (!healthLabels.has(route.state) || route.state === "unknown") return "unknown";
    if (route.state !== "serving" || route.model_present === false) return "unavailable";
    if (route.model_present !== true) return "unknown";
    if (!Number.isSafeInteger(route.active) || !Number.isSafeInteger(route.limit) || route.active < 0 || route.limit < 0) return "unknown";
    if (route.active >= route.limit) return "full";
    return "eligible";
  }

  function eligibilityLabel(state) {
    return ({
      eligible: "Serving with capacity",
      full: "At capacity",
      unavailable: "Not serving",
      disabled: "Disabled",
      unknown: "Eligibility unavailable",
    })[state] || "Eligibility unavailable";
  }

  function matchesRoute(name, route, query) {
    if (!query) return true;
    return [name, route.model, route.state, eligibilityLabel(routeEligibility(route))]
      .some((part) => value(part).toLowerCase().includes(query));
  }

  function focusRouteElement(node) {
    if (!node) return;
    node.focus({ preventScroll: true });
    node.scrollIntoView({ block: "center" });
  }

  function renderRoutes(data) {
    clear(routesNode);
    const hasRoutes = data.routes && typeof data.routes === "object" && !Array.isArray(data.routes);
    const routes = hasRoutes ? Object.entries(data.routes) : [];
    const query = filter.value.trim().toLowerCase();
    const stateFilter = eligibilityFilter.value;
    const visible = routes.filter(([name, route]) => route && matchesRoute(name, route, query)
      && (stateFilter === "all" || routeEligibility(route) === stateFilter));
    resultCount.textContent = `Showing ${visible.length} of ${routes.length} routes`;
    if (!visible.length) {
      routesNode.append(element("p", routes.length ? "No routes match these filters." : "No routes were reported by the router.", "empty"));
      selectedRoute = null;
      return;
    }
    if (selectedRoute && !visible.some(([name]) => name === selectedRoute)) selectedRoute = null;
    visible.sort(([left], [right]) => left.localeCompare(right));
    for (const [name, route] of visible) {
      const card = element("article", undefined, "route-card");
      const heading = element("h3", name);
      const state = value(route.state);
      const safeState = /^[a-z0-9_-]+$/i.test(state) ? state.toLowerCase() : "unknown";
      const badge = element("span", state.replaceAll("_", " "), `badge ${safeState}`);
      heading.append(document.createTextNode(" "));
      heading.append(badge);
      card.append(heading);
      card.append(element("p", `Model: ${value(route.model)}`, "route-meta"));
      const eligibility = routeEligibility(route);
      card.append(element("p", `Eligibility: ${eligibilityLabel(eligibility)}`, `route-eligibility ${eligibility}`));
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
      const inspect = element("button", "Inspect route", "route-inspect");
      inspect.type = "button";
      inspect.dataset.routeName = name;
      inspect.setAttribute("aria-label", `Inspect ${name} route`);
      inspect.setAttribute("aria-controls", "route-detail");
      inspect.setAttribute("aria-pressed", String(selectedRoute === name));
      inspect.addEventListener("click", () => {
        selectedRoute = name;
        for (const button of routesNode.querySelectorAll(".route-inspect")) {
          button.setAttribute("aria-pressed", String(button.dataset.routeName === name));
        }
        focusRouteElement(renderRouteDetail(data));
      });
      card.append(inspect);
      routesNode.append(card);
    }
  }

  function renderRouteDetail(data) {
    clear(routeDetail);
    const route = selectedRoute && data.routes && data.routes[selectedRoute];
    if (!route || typeof route !== "object") {
      selectedRoute = null;
      routeDetail.append(element("p", "Select a route to inspect its status, capacity, and recent probes.", "empty"));
      return;
    }
    const active = Number.isSafeInteger(route.active) && route.active >= 0 ? route.active : null;
    const limit = Number.isSafeInteger(route.limit) && route.limit >= 0 ? route.limit : null;
    const capacity = active !== null && limit !== null
      ? `${active} active of ${limit} slots (${Math.max(0, limit - active)} available)`
      : "Unavailable";
    const name = selectedRoute;
    const heading = element("h3", name);
    heading.tabIndex = -1;
    const back = element("button", "Back to selected route", "route-detail-back");
    back.type = "button";
    back.addEventListener("click", () => focusRouteElement(
      [...routesNode.querySelectorAll(".route-inspect")].find((button) => button.dataset.routeName === name),
    ));
    routeDetail.append(
      heading,
      back,
      element("p", `Health: ${value(route.state)} · ${eligibilityLabel(routeEligibility(route))}`, "route-detail-status"),
      definitionList([
        ["Eligibility (snapshot)", eligibilityLabel(routeEligibility(route))],
        ["Model presence", route.model_present === true ? "Present" : route.model_present === false ? "Missing" : "Unavailable"],
        ["Capacity", capacity],
        ["Last checked", age(route.last_checked_age_seconds)],
        ["Last qualified", age(route.last_qualified_age_seconds)],
        ["Last successful qualification", age(route.last_successful_qualification_age_seconds)],
      ]),
    );
    const probes = element("div", undefined, "route-detail-probes");
    if (route.last_probe) probes.append(probeItem(selectedRoute, "Latest probe", route.last_probe));
    if (route.last_failed_probe) probes.append(probeItem(selectedRoute, "Last failed probe", route.last_failed_probe));
    if (!probes.childElementCount) probes.append(element("p", "No probe diagnostics are available.", "empty"));
    routeDetail.append(probes);
    routeDetail.append(renderBackendTelemetry(route.server_metrics));
    return heading;
  }

  function renderBackendTelemetry(metrics) {
    const panel = element("div", undefined, "item");
    panel.append(element("h4", "Native backend telemetry"));
    const labels = new Map([["available", "Available"], ["partial", "Partial"], ["stale", "Stale"]]);
    const status = labels.get(metrics?.status) || "Unavailable";
    const observed = typeof metrics?.age_seconds === "number" ? ` · observed ${age(metrics.age_seconds)}` : "";
    panel.append(element("p", status + observed));
    if (metrics?.status === "available" || metrics?.status === "partial") {
      const ratio = (x) => typeof x === "number" && x >= 0 && x <= 1 ? percent(100 * x) : "Unavailable";
      panel.append(definitionList([
        ["Backend slots", number(metrics.slots_total)],
        ["Running requests", number(metrics.requests_running)],
        ["Waiting requests", number(metrics.requests_waiting)],
        ["KV cache use", ratio(metrics.kv_cache_usage_ratio)],
        ["Generation tokens/s", number(metrics.generation_tokens_per_second)],
        ["Prompt tokens/s", number(metrics.prompt_tokens_per_second)],
        ["Draft acceptance", ratio(metrics.acceptance_ratio)],
      ]));
    }
    panel.append(element("p", "Backend samples can be shared by multiple routes. Router admission limits are shown separately above.", "section-note"));
    return panel;
  }

  function renderAliasCatalog(data) {
    const catalog = data.alias_catalog;
    if (!catalog || typeof catalog !== "object" || Array.isArray(catalog)) {
      empty(aliasNode, "This router did not provide an alias catalog.");
      return;
    }
    const query = aliasFilter.value.trim().toLowerCase();
    const entries = Object.entries(catalog).sort(([a], [b]) => a.localeCompare(b));
    clear(aliasNode);
    for (const [name, alias] of entries) {
      if (!alias || !name.toLowerCase().includes(query)) continue;
      const item = element("article", undefined, "item");
      item.append(element("h3", name), definitionList([
        ["Endpoint", value(alias.endpoint)],
        ["Context limit", number(alias.context_limit)],
      ]));
      const list = element("ul");
      for (const route of Array.isArray(alias.routes) ? alias.routes : []) {
        const status = data.routes?.[route.name];
        const mode = route.enabled === false ? "Disabled for alias" : route.fallback_only ? "Fallback only" : "Primary";
        const routeState = eligibilityLabel(routeEligibility(status));
        list.append(element("li", `${value(route.name)} · Priority ${number(route.priority)} · ${mode} · Route: ${routeState}`));
      }
      item.append(list.childElementCount ? list : element("p", "No routes in this alias.", "empty"));
      aliasNode.append(item);
    }
    if (!aliasNode.childElementCount) empty(aliasNode, entries.length ? "No aliases match your search." : "No static aliases are configured.");
  }

  const routingEndpoints = new Set(["chat", "responses"]);

  function targetChip(data, policy, name) {
    const target = policy.targets && typeof policy.targets === "object" ? policy.targets[name] : undefined;
    if (!target || typeof target !== "object") return element("span", `${value(name)} · unreported target`, "routing-chip unknown");
    const kind = /^[a-z]+$/.test(value(target.kind)) ? value(target.kind).toLowerCase() : "alias";
    const node = element("span", undefined, `routing-chip ${kind}`);
    node.append(element("strong", name));
    const routes = Array.isArray(target.routes) ? target.routes.filter((route) => typeof route === "string") : [];
    if (routes.length) {
      const joined = routes.map((route) => {
        const state = value(data.routes?.[route]?.state);
        const safeState = /^[a-z0-9_-]+$/i.test(state) ? state.toLowerCase() : "unknown";
        return `${route} (${state.replaceAll("_", " ")})#${safeState}`;
      }).join(", ");
      node.append(element("span", `routes: ${joined}`));
    } else {
      node.append(element("span", kind === "alias" ? "no reachable enabled endpoints" : `${kind} provider target`));
    }
    return node;
  }

  function chip(label) {
    return element("span", label, "routing-chip predicate");
  }

  function predicateChips(when) {
    const chips = [];
    if (!when || typeof when !== "object") return chips;
    if (when.user_text && typeof when.user_text === "object") {
      const count = safeNumber(when.user_text.keyword_count);
      if (count > 0) chips.push(chip(`user text matches ${count} keyword(s)`));
      if (when.user_text.has_regex === true) chips.push(chip("user text matches policy regex"));
      if (when.user_text.case_sensitive === true) chips.push(chip("case sensitive"));
    }
    for (const cls of Array.isArray(when.credential_classes) ? when.credential_classes : []) {
      if (typeof cls === "string") chips.push(chip(`class: ${cls}`));
    }
    for (const endpoint of Array.isArray(when.endpoints) ? when.endpoints : []) {
      const safe = safeToken(endpoint, routingEndpoints);
      if (safe) chips.push(chip(`endpoint: ${safe}`));
    }
    for (const [field, label] of [["stream", "streaming"], ["tools", "tools"], ["image", "images"]]) {
      if (when[field] === true) chips.push(chip(`${label} required`));
      if (when[field] === false) chips.push(chip(`no ${label}`));
    }
    if (Number.isSafeInteger(when.min_input_bytes) && when.min_input_bytes >= 0) chips.push(chip(`at least ${number(when.min_input_bytes)} bytes`));
    if (Number.isSafeInteger(when.max_input_bytes) && when.max_input_bytes >= 0) chips.push(chip(`at most ${number(when.max_input_bytes)} bytes`));
    if (!chips.length) chips.push(chip("matches every request"));
    return chips;
  }

  function simulateRouting(policy, shape) {
    const rules = Array.isArray(policy?.rules) ? policy.rules : [];
    for (const rule of rules) {
      const when = rule?.when;
      if (!when || typeof when !== "object" || typeof rule.target !== "string") continue;
      if (Array.isArray(when.credential_classes) && when.credential_classes.length
        && !when.credential_classes.includes(shape.credentialClass)) continue;
      if (Array.isArray(when.endpoints) && when.endpoints.length
        && !when.endpoints.includes(shape.endpoint)) continue;
      if (typeof when.stream === "boolean" && when.stream !== shape.stream) continue;
      if (typeof when.tools === "boolean" && when.tools !== shape.tools) continue;
      if (typeof when.image === "boolean" && when.image !== shape.image) continue;
      if (Number.isSafeInteger(when.min_input_bytes) && when.min_input_bytes >= 0
        && shape.inputBytes < when.min_input_bytes) continue;
      if (Number.isSafeInteger(when.max_input_bytes) && when.max_input_bytes >= 0
        && shape.inputBytes > when.max_input_bytes) continue;
      // The policy regex lives in the router, so a user-text rule is reported as
      // unconfirmed here instead of guessing; every other predicate matched.
      const needsUserText = when.user_text && typeof when.user_text === "object";
      return { target: rule.target, ruleId: value(rule.id), needsUserText };
    }
    if (policy?.mode !== "shadow" && typeof policy?.decision_model === "string") {
      return { target: policy.decision_model, ruleId: null, decision: true };
    }
    if (typeof policy?.default_target === "string") {
      return { target: policy.default_target, ruleId: null };
    }
    return { target: null, ruleId: null };
  }

  function targetRoutes(policy, name) {
    const target = policy?.targets && typeof policy.targets === "object" ? policy.targets[name] : undefined;
    const routes = target?.routes;
    return Array.isArray(routes) ? routes.filter((route) => typeof route === "string") : [];
  }

  function policyMatches(name, policy, query) {
    if (!query) return true;
    const parts = [name, policy?.projection?.version];
    for (const rule of Array.isArray(policy?.projection?.rules) ? policy.projection.rules : []) parts.push(rule?.id, rule?.target);
    parts.push(policy?.projection?.decision_model,
      ...(Array.isArray(policy?.projection?.decision_targets) ? policy.projection.decision_targets : []),
      policy?.projection?.default_target);
    if (policy.targets && typeof policy.targets === "object") parts.push(...Object.keys(policy.targets));
    return parts.some((part) => value(part).toLowerCase().includes(query));
  }

  function renderRoutingPolicies(data) {
    clear(routingNode);
    const policies = data.routing_policies;
    if (!policies || typeof policies !== "object" || Array.isArray(policies)) {
      routingNode.append(element("p", "This router did not report any routing policies.", "empty"));
      return;
    }
    const query = routingFilter.value.trim().toLowerCase();
    const entries = Object.entries(policies)
      .filter(([name, policy]) => policy && typeof policy === "object" && policyMatches(name, policy, query))
      .sort(([a], [b]) => a.localeCompare(b));
    if (!entries.length) {
      routingNode.append(element("p", Object.keys(policies).length ? "No routing policies match your search." : "No routing policies are configured.", "empty"));
      return;
    }
    for (const [name, policy] of entries) {
      const projection = policy.projection && typeof policy.projection === "object" ? policy.projection : {};
      const mode = safeToken(projection.mode, new Set(["active", "shadow"])) || "unknown";
      const item = element("article", undefined, "routing-policy");
      const heading = element("h3", name);
      heading.append(document.createTextNode(" "));
      heading.append(element("span", `${mode} mode`, `badge ${mode}`));
      item.append(heading);
      item.append(element("p", `Version ${value(projection.version)} · policy identity ${value(policy.policy_sha256)} · ${number(Array.isArray(projection.rules) ? projection.rules.length : 0)} rule(s)`, "route-meta"));

      const path = element("div", undefined, "routing-path");
      path.append(element("span", "client request", "routing-node"));
      path.append(element("span", "→", "routing-arrow"));
      path.append(element("span", `alias ${name}`, "routing-node alias"));
      const rules = (Array.isArray(projection.rules) ? projection.rules : []).filter((rule) => rule && typeof rule === "object");
      if (rules.length) {
        path.append(element("span", "→", "routing-arrow"));
        path.append(element("span", `first match of ${rules.length} rule(s)`, "routing-node rule"));
      }
      const fallback = typeof projection.decision_model === "string"
        ? { label: "judge", target: projection.decision_model }
        : typeof projection.default_target === "string"
          ? { label: "default", target: projection.default_target }
          : null;
      if (fallback) {
        path.append(element("span", "→", "routing-arrow"));
        path.append(element("span", `${fallback.label}: ${fallback.target}`, "routing-node target"));
      }
      item.append(path);

      const list = element("div", undefined, "routing-rules");
      rules.forEach((rule, index) => {
        const row = element("article", undefined, "routing-rule");
        row.append(element("strong", `#${index + 1} ${value(rule.id)} → ${value(rule.target)}`));
        for (const chipNode of predicateChips(rule.when)) row.append(chipNode);
        list.append(row);
      });
      if (rules.length) item.append(list);

      const decisionTargets = Array.isArray(projection.decision_targets) ? projection.decision_targets.filter((t) => typeof t === "string") : [];
      const extras = element("div", undefined, "routing-target-row");
      if (typeof projection.decision_model === "string") {
        extras.append(element("span", "decision model", "routing-role"), targetChip(data, policy, projection.decision_model));
        if (decisionTargets.length) {
          extras.append(element("span", `judges between ${decisionTargets.length} target(s)`, "routing-role"));
          for (const target of decisionTargets) extras.append(targetChip(data, policy, target));
        }
        if (Number.isSafeInteger(projection.decision_timeout_seconds)) {
          extras.append(element("span", `judge timeout ${projection.decision_timeout_seconds}s`, "routing-role"));
        }
        if (typeof projection.decision_prompt_sha256 === "string") {
          extras.append(element("span", `judge prompt ${projection.decision_prompt_sha256.slice(0, 8)}`, "routing-role"));
        }
      }
      if (typeof projection.default_target === "string") {
        extras.append(element("span", "default target", "routing-role"), targetChip(data, policy, projection.default_target));
      }
      if (extras.childElementCount) item.append(extras);

      // Simulate the deterministic part of rule evaluation locally; the router
      // is never called and the policy regex stays server-side.
      const preview = routingPreviews.get(name);
      const controls = element("div", undefined, "routing-sim");
      const classSelect = element("select");
      classSelect.setAttribute("aria-label", `Credential class for ${name} simulation`);
      const classes = Array.isArray(policy.credential_classes) ? policy.credential_classes.filter((c) => typeof c === "string") : [];
      const unknownOption = element("option");
      unknownOption.value = "";
      unknownOption.textContent = "no class";
      classSelect.append(unknownOption);
      for (const cls of classes) {
        const option = element("option", cls);
        option.value = cls;
        classSelect.append(option);
      }
      if (preview && classes.includes(preview.credentialClass)) classSelect.value = preview.credentialClass;
      const endpointSelect = element("select");
      endpointSelect.setAttribute("aria-label", `Endpoint for ${name} simulation`);
      for (const endpoint of ["chat", "responses"]) {
        const option = element("option", endpoint);
        option.value = endpoint;
        endpointSelect.append(option);
      }
      if (preview) endpointSelect.value = preview.endpoint;
      const bytesInput = element("input");
      bytesInput.type = "number";
      bytesInput.min = "0";
      bytesInput.value = preview?.bytes ?? "1024";
      bytesInput.setAttribute("aria-label", `Input size in bytes for ${name} simulation`);
      const makeToggle = (label, initial) => {
        const labelNode = element("label", undefined, "routing-sim-toggle");
        const box = element("input");
        box.type = "checkbox";
        box.checked = initial;
        labelNode.append(box, document.createTextNode(` ${label} for ${name} simulation`));
        return { labelNode, box };
      };
      const stream = makeToggle("streaming", preview?.stream ?? false);
      const tools = makeToggle("tools", preview?.tools ?? false);
      const image = makeToggle("image", preview?.image ?? false);
      const result = element("p", "Set a shape to preview rule evaluation.", "routing-sim-result");
      const rerun = () => {
        clear(result);
        const shape = {
          credentialClass: classSelect.value || "__none__",
          endpoint: endpointSelect.value === "responses" ? "responses" : "chat",
          stream: stream.box.checked,
          tools: tools.box.checked,
          image: image.box.checked,
          inputBytes: Number.isSafeInteger(Number(bytesInput.value)) && Number(bytesInput.value) >= 0 ? Number(bytesInput.value) : 0,
        };
        routingPreviews.set(name, {
          credentialClass: classSelect.value, endpoint: shape.endpoint, bytes: bytesInput.value,
          stream: shape.stream, tools: shape.tools, image: shape.image,
        });
        const outcome = simulateRouting(projection, shape);
        const shadow = projection.mode === "shadow";
        if (shadow) {
          result.append(element("span", `Configured shadow default: ${projection.default_target || "none"}`, "routing-sim-verdict"));
          result.append(element("span", outcome.ruleId === null ? "No advisory rule matched."
            : `${outcome.needsUserText ? "Advisory match indeterminate" : "Advisory match"}: ${outcome.ruleId} → ${outcome.target}`, "routing-sim-caveat"));
        } else if (outcome.needsUserText) {
          result.append(element("span", `Indeterminate: first potential rule ${outcome.ruleId} → ${outcome.target}`, "routing-sim-verdict"));
        } else {
          result.append(element("span", outcome.ruleId !== null ? `Rule ${outcome.ruleId} matches → ${value(outcome.target)}` : "No rule matched.", "routing-sim-verdict"));
        }
        if (outcome.needsUserText) result.append(element("span", "The router evaluates the private user-text predicate.", "routing-sim-caveat"));
        if (outcome.decision) result.append(element("span", `unmatched requests go to the decision model ${value(outcome.target)}`, "routing-sim-caveat"));
        const target = shadow ? projection.default_target : outcome.needsUserText ? null : outcome.target;
        for (const route of targetRoutes(policy, target)) {
          const state = value(data.routes?.[route]?.state);
          result.append(element("span", `${route}: ${state.replaceAll("_", " ")}`, "route-dot"));
        }
        if (!targetRoutes(policy, target).length && target) {
          result.append(element("span", "no concrete endpoints resolved for this target", "routing-sim-caveat"));
        }
      };
      for (const node of [classSelect, endpointSelect, bytesInput, stream.box, tools.box, image.box]) {
        node.addEventListener("change", rerun);
      }
      bytesInput.addEventListener("input", rerun);
      controls.append(element("span", "Preview rule evaluation", "routing-sim-heading"), classSelect, endpointSelect, bytesInput, stream.labelNode, tools.labelNode, image.labelNode);
      controls.append(result);
      item.append(controls);
      if (preview) rerun();

      // Alias grants alone do not establish target or endpoint reachability.
      const grants = policy.credential_grants && typeof policy.credential_grants === "object" && !Array.isArray(policy.credential_grants) ? policy.credential_grants : {};
      const grantEntries = Object.entries(grants).filter(([, aliases]) => Array.isArray(aliases)).sort(([a], [b]) => a.localeCompare(b));
      if (grantEntries.length) {
        const table = element("table", undefined, "routing-credential");
        const head = element("tr");
        for (const label of ["Credential", "Policy alias grant"]) {
          const th = element("th", label);
          th.scope = "col";
          head.append(th);
        }
        table.append(head);
        for (const [credential, aliases] of grantEntries) {
          const row = element("tr");
          row.append(element("td", credential));
          const granted = aliases.includes(name);
          row.append(element("td", granted ? "granted" : "not granted"));

          table.append(row);
        }
        item.append(table);
      }

      routingNode.append(item);
    }
  }

  function safeNumber(value) {
    return Number.isSafeInteger(value) && value >= 0 ? value : null;
  }

  function safeToken(value, allowed) {
    return allowed.has(value) ? value : null;
  }

  function safeProbe(probe) {
    if (!probe || typeof probe !== "object") return null;
    const httpStatus = safeNumber(probe.http_status);
    return {
      stage: safeToken(probe.stage, probeStages),
      outcome: safeToken(probe.outcome, probeOutcomes),
      http_status: httpStatus !== null && httpStatus >= 100 && httpStatus <= 599 ? httpStatus : null,
      latency_ms: safeNumber(probe.latency_ms),
      age_seconds: safeNumber(probe.age_seconds),
    };
  }

  function safeDiagnostics(data) {
    const routes = data.routes && typeof data.routes === "object" && !Array.isArray(data.routes)
      ? Object.values(data.routes)
      : [];
    return {
      schema_version: 1,
      generated_at: new Date().toISOString(),
      scope: "Redacted route health, capacity, and probe metadata; configuration and identifiers omitted.",
      routes: routes.map((route, index) => {
        const active = route && typeof route === "object" ? safeNumber(route.active) : null;
        const limit = route && typeof route === "object" ? safeNumber(route.limit) : null;
        return {
          id: `Route ${index + 1}`,
          health: route && typeof route === "object" ? safeToken(route.state, healthLabels) : null,
          eligibility: routeEligibility(route),
          model_present: route && typeof route.model_present === "boolean" ? route.model_present : null,
          capacity: {
            active,
            limit,
            available: active !== null && limit !== null ? Math.max(0, limit - active) : null,
          },
          probes: {
            latest: route && typeof route === "object" ? safeProbe(route.last_probe) : null,
            last_failed: route && typeof route === "object" ? safeProbe(route.last_failed_probe) : null,
          },
        };
      }),
    };
  }

  function downloadDiagnostics() {
    if (!payload) return;
    const body = `${JSON.stringify(safeDiagnostics(payload), null, 2)}\n`;
    const url = URL.createObjectURL(new Blob([body], { type: "application/json" }));
    const link = element("a", "");
    link.href = url;
    link.download = "model-router-safe-diagnostics.json";
    document.body.append(link);
    link.click();
    link.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 0);
    setNotice("Downloaded redacted diagnostics. Route names, models, endpoints, aliases, credentials, policy identities, and server metrics are omitted.");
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
    renderRouteDetail(data);
    renderProbes(data);
    renderPolicy(data);
    renderRoutingPolicies(data);
    renderAliasCatalog(data);
  }

  function signOut(message) {
    generation += 1;
    bearerKey = null;
    keyInput.value = "";
    filter.value = "";
    eligibilityFilter.value = "all";
    routingFilter.value = "";
    if (activeController) activeController.abort();
    activeController = null;
    setActions(false);
    setConnection("Not connected", "muted");
    clearData(message || "Signed out. Status data was cleared.");
    keyInput.focus();
  }

  async function loadStatus() {
    if (!sessionMode && !bearerKey) return;
    generation += 1;
    const ownGeneration = generation;
    if (activeController) activeController.abort();
    const controller = new AbortController();
    activeController = controller;
    setNotice("Loading current router status…", "pending");
    setConnection("Loading", "muted");
    try {
      const response = await fetch(sessionMode ? "/dashboard/status" : "/status", {
        method: "GET",
        cache: "no-store",
        credentials: sessionMode ? "same-origin" : "omit",
        redirect: "error",
        headers: sessionMode ? {} : { Authorization: `Bearer ${bearerKey}` },
        signal: controller.signal,
      });
      if (ownGeneration !== generation || (!sessionMode && !bearerKey)) return;
      if (sessionMode && response.status === 401) {
        window.location.replace("/dashboard");
        return;
      }
      if (response.status === 401 || response.status === 403) {
        signOut("Operator authentication failed. Status data was cleared.");
        return;
      }
      if (!response.ok) throw new Error("status request failed");
      const data = await response.json();
      if (ownGeneration !== generation || (!sessionMode && !bearerKey)) return;
      payload = data;
      render(payload);
      setActions(true);
      refreshButton.textContent = "Refresh";
      setConnection("Connected", "serving");
      lastUpdated.textContent = `Updated ${new Date().toLocaleTimeString()}`;
      setNotice("Current status loaded. Refresh is read-only.");
    } catch (error) {
      if (error.name === "AbortError" || ownGeneration !== generation || (!sessionMode && !bearerKey)) return;
      if (sessionMode) {
        // A temporary status failure doesn't invalidate the account session.
        setActions(true);
        refreshButton.textContent = "Retry";
        setConnection("Status unavailable", "muted");
        setNotice(payload
          ? "Could not refresh router status. Showing the last successful snapshot. Select Retry to try again."
          : "Could not load router status. Select Retry to try again.", "error");
        return;
      }
      signOut();
      setNotice("Status request failed. Status data and the operator key were cleared.", "error");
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
  signoutButton.addEventListener("click", async () => {
    if (!sessionMode) {
      signOut();
      return;
    }
    signoutButton.disabled = true;
    try {
      const response = await fetch("/dashboard/logout", {
        method: "POST", credentials: "same-origin", cache: "no-store", redirect: "error",
      });
      if (response.status !== 204) throw new Error("Sign-out failed");
      window.location.replace("/dashboard");
    } catch {
      signoutButton.disabled = false;
      byId("notice").textContent = "Could not sign out. Try again.";
    }
  });
  filter.addEventListener("input", () => {
    if (payload) {
      renderRoutes(payload);
      renderRouteDetail(payload);
    }
  });
  eligibilityFilter.addEventListener("change", () => {
    if (payload) {
      renderRoutes(payload);
      renderRouteDetail(payload);
    }
  });
  downloadButton.addEventListener("click", downloadDiagnostics);
  aliasFilter.addEventListener("input", () => { if (payload) renderAliasCatalog(payload); });
  routingFilter.addEventListener("input", () => { if (payload) renderRoutingPolicies(payload); });
  clearData();
  keyInput.disabled = false;
  byId("connect-button").disabled = false;
  window.addEventListener("pagehide", () => signOut());
  window.addEventListener("hashchange", syncNavigation);
  syncNavigation();
  if (sessionMode) {
    byId("access-heading").textContent = "Operator session";
    byId("access-heading").nextElementSibling.textContent = "Signed in to the local operator console.";
    signoutButton.disabled = false;
    void loadStatus();
    window.addEventListener("pageshow", (event) => {
      if (event.persisted) window.location.reload();
    });
  }
})();
