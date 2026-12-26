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
  const telemetryFilter = byId("telemetry-filter");
  const draftMount = byId("routing-draft");
  const newDraft = byId("new-routing-draft");
  const navigation = [...byId("operator-nav").querySelectorAll("a[href]")];

  function syncNavigation() {
    const active = navigation.find((link) => !link.hidden && link.hash === location.hash) ?? navigation[0];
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
  let refreshDraft = null;
  const routingPreviews = new Map();
  const routingDisclosures = new Map();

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
    if (connection.textContent !== label) connection.textContent = label;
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
    telemetryFilter.disabled = !connected || !Array.isArray(payload?.realtime_telemetry?.events);
  }

  function empty(node, message) {
    clear(node);
    node.append(element("p", message, "empty"));
  }

  function clearData(message) {
    payload = null;
    clear(byId("reload-host"));
    document.querySelector(".masthead .subtitle").textContent = "Read-only operator dashboard";
    routingPreviews.clear();
    routingDisclosures.clear();
    closeRoutingDraft();
    newDraft.hidden = true;
    empty(summary, "No router status loaded."); empty(byId("realtime-telemetry"), "No telemetry loaded.");
    empty(routesNode, "No route data loaded.");
    empty(probesNode, "No probe data loaded.");
    empty(policyNode, "No policy context loaded.");
    empty(aliasNode, "No alias data loaded.");
    aliasFilter.value = "";
    empty(routingNode, "No routing policy data loaded.");
    routingFilter.value = "";
    telemetryFilter.value = "";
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

  function renderTelemetry(data) {
    const node = byId("realtime-telemetry"); clear(node);
    const telemetry = data.realtime_telemetry;
    if (!Array.isArray(telemetry?.events)) return empty(node, "Request telemetry is unavailable in this status snapshot.");
    if (!telemetry.events.length) return empty(node, "No request lifecycle events yet.");
    node.append(element("p", `Repetition detected: ${number(telemetry.repetition_detected_total)} · Agent loops: ${number(telemetry.agent_loop_detected_total)} · retained events: ${number(telemetry.retained)}`, "section-note"));
    const query = telemetryFilter.value.trim().toLowerCase();
    const matching = telemetry.events.filter(event => !query || [event.request_id, event.stage, event.alias, event.route]
      .some(field => typeof field === "string" && field.toLowerCase().includes(query)));
    const shown = matching.slice(0, 30);
    node.append(element("p", `Showing ${shown.length} of ${matching.length} ${query ? "matching events" : "recent events"} in this snapshot.`, "section-note"));
    if (!shown.length) {
      node.append(element("p", "No events in this snapshot match your search.", "empty"));
      return;
    }
    const list = element("ol", undefined, "telemetry-events");
    for (const event of shown) {
      const item = element("li");
      item.append(element("strong", `${value(event.stage).replaceAll("_", " ")} · ${number(event.elapsed_ms)} ms`));
      const routing = [event.alias && `Alias: ${event.alias}`, event.route && `Route: ${event.route}`].filter(Boolean);
      if (routing.length) item.append(element("span", routing.join(" · ")));
      if (event.detail) item.append(element("span", event.detail));
      if (event.request_id) {
        const identity = element("span", "Request ID: ");
        identity.append(element("code", event.request_id)); item.append(identity);
      }
      list.append(item);
    }
    node.append(list);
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

  function configuredText(input) {
    return typeof input === "string" && input.trim() ? input : null;
  }

  function namedEntry(entries, name) {
    return entries && typeof entries === "object" && !Array.isArray(entries) && Object.hasOwn(entries, name)
      ? entries[name] : null;
  }

  function endpointText(input) {
    if (typeof input !== "string" || !/^http:\/\/[^\s@?#\\]+$/.test(input)) return null;
    try {
      const url = new URL(input);
      return url.hostname && url.pathname.endsWith("/v1") ? input : null;
    } catch {
      return null;
    }
  }

  function routeMapping(data, name) {
    const route = namedEntry(data.routes, name);
    const model = configuredText(route?.model);
    const physical = configuredText(route?.physical_route);
    const endpoint = endpointText(route?.base_url);
    const physicalEndpoint = physical ? endpointText(namedEntry(data.routes, physical)?.base_url) : endpoint;
    const fields = [["Upstream model", model || "Unavailable"]];
    if (physical) fields.push(["Proxy endpoint", endpoint || "Unavailable"], ["Physical route", physical]);
    fields.push(["Physical endpoint", physicalEndpoint || "Unavailable"]);
    return { route, model, fields, searchable: [name, model, physical, endpoint, physicalEndpoint] };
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
    const previous = routeDetail.querySelector(".route-observation");
    const expanded = previous?.dataset.route === selectedRoute && previous.open;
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
      element("h4", "Configured backend mapping"),
      backendFields(routeMapping(data, name).fields),
      definitionList([
        ["Eligibility (snapshot)", eligibilityLabel(routeEligibility(route))],
        ["Model presence", route.model_present === true ? "Present" : route.model_present === false ? "Missing" : "Unavailable"],
        ["Capacity", capacity],
        ["Last checked", age(route.last_checked_age_seconds)],
        ["Last qualified", age(route.last_qualified_age_seconds)],
        ["Last successful qualification", age(route.last_successful_qualification_age_seconds)],
      ]),
    );
    routeDetail.append(renderRouteObservation(name, route.recent_request, expanded));
    const probes = element("div", undefined, "route-detail-probes");
    if (route.last_probe) probes.append(probeItem(selectedRoute, "Latest probe", route.last_probe));
    if (route.last_failed_probe) probes.append(probeItem(selectedRoute, "Last failed probe", route.last_failed_probe));
    if (!probes.childElementCount) probes.append(element("p", "No probe diagnostics are available.", "empty"));
    routeDetail.append(probes);
    routeDetail.append(renderBackendTelemetry(route.server_metrics));
    return heading;
  }

  function renderRouteObservation(route, request, expanded) {
    const details = element("details", undefined, "route-observation");
    details.dataset.route = route;
    details.open = expanded;
    details.append(element("summary", "Why this model?"));
    if (!request) {
      details.append(element("p", "No recent managed request ended on this route.", "section-note"));
      return details;
    }

    const label = (table, value) => namedEntry(table, value) || "Unavailable";
    const reasons = {
      only_eligible: "Only eligible route",
      occupancy_rank: "Capacity ranking",
      affinity_tie: "Existing affinity broke the tie",
      priority_tie: "Configured priority broke the tie",
      rotation_tie: "Rotation broke the tie",
    };
    const policy = {
      rule: "Matched a policy rule",
      default: "Used the policy default",
      decision: "Selected by the policy decision model",
      pin: "Reused the pinned policy target",
      shadow: "Served the shadow policy baseline",
    };
    const outcome = {
      success_first_attempt: "Completed",
      recovered_after_retry: "Completed after retry",
      failed: "Failed",
      failed_after_retry: "Failed after retry",
      overload: "Capacity unavailable",
      rejected: "Rejected",
      cancelled: "Cancelled",
    };
    const fallback = {
      existing_affinity: "Existing affinity kept the fallback route eligible",
      no_eligible_primary: "No eligible primary route",
    };
    const previousOutcome = {
      status: "Upstream HTTP error",
      transport: "Upstream transport error",
      timeout: "Upstream timeout",
      first_output_timeout: "Upstream first-output timeout",
      invalid_body: "Invalid upstream response",
    };
    const backend = { complete: "Complete", failed: "Failed", incomplete: "Incomplete" };
    const ms = (value) => safeNumber(value) === null ? "Unavailable" : `${number(value)} ms`;
    const snapshotAge = safeNumber(request.age_seconds);
    const entries = [
      ["Request ID", configuredText(request.request_id) || "Unavailable"],
      ["Age at snapshot", snapshotAge === null ? "Unavailable" : `${number(snapshotAge)} s`],
      ["Requested alias", configuredText(request.requested_alias) || "Unavailable"],
      ["Selected alias", configuredText(request.selected_alias) || "Unavailable"],
      ["Route selection", label(reasons, request.selection_reason)],
      ["Result", label(outcome, request.outcome)],
      ["Backend result", label(backend, request.backend_outcome)],
      ["Route health at dispatch", configuredText(request.route_status_at_attempt)?.replaceAll("_", " ") || "Unavailable"],
      ["Configured first hop", label({ loopback: "Loopback", tailnet: "Tailnet" }, request.endpoint_address_scope)],
      ["Validated upstream model", configuredText(request.validated_upstream_model) || "Unavailable"],
      ["Attempts", number(request.attempts)],
      ["Request duration", ms(request.elapsed_ms)],
      ["First streamed output", ms(request.first_output_ms)],
      ["Reported input tokens", number(request.usage?.input_tokens)],
      ["Reported output tokens", number(request.usage?.output_tokens)],
    ];
    if (request.policy_reason) entries.splice(3, 0, ["Policy decision", label(policy, request.policy_reason)]);
    if (request.fallback_reason) entries.push(["Fallback route", label(fallback, request.fallback_reason)]);
    if (request.prior_attempt_outcome) entries.push(["Prior attempt", label(previousOutcome, request.prior_attempt_outcome)]);
    details.append(
      element("p", "Most recent observed request in this snapshot. Refresh to check for a newer receipt.", "section-note"),
      definitionList(entries),
    );
    return details;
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

  function backendFields(fields) {
    const list = definitionList(fields);
    list.classList.add("backend-fields");
    return list;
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
      if (!alias) continue;
      const mappings = (Array.isArray(alias.routes) ? alias.routes : [])
        .filter((entry) => configuredText(entry?.name))
        .map((entry) => [entry, routeMapping(data, entry.name)]);
      if (query && !name.toLowerCase().includes(query) && !mappings.some(([, mapping]) =>
        mapping.searchable.some((part) => part?.toLowerCase().includes(query)))) continue;
      const item = element("article", undefined, "item model-mapping");
      item.append(element("h3", name), definitionList([
        ["Router API", value(alias.endpoint)],
        ["Context limit", number(alias.context_limit)],
      ]));
      const list = element("ul", undefined, "mapping-routes");
      list.setAttribute("role", "list");
      for (const [route, mapping] of mappings) {
        const mode = route.enabled === false ? "Disabled for alias" : route.fallback_only ? "Fallback only" : "Primary";
        const routeState = eligibilityLabel(routeEligibility(mapping.route));
        const row = element("li");
        const header = element("div", undefined, "mapping-route-heading");
        header.append(element("strong", route.name), element("span", mode, "mapping-role"));
        row.append(header, element("p", `Priority ${number(route.priority)} · ${routeState}`, "route-meta"), backendFields(mapping.fields));
        list.append(row);
      }
      item.append(list.childElementCount ? list : element("p", "No routes in this alias.", "empty"));
      aliasNode.append(item);
    }
    if (!aliasNode.childElementCount) empty(aliasNode, entries.length ? "No aliases match your search." : "No static aliases are configured.");
  }

  const routingEndpoints = new Set(["chat", "responses"]);
  const routingProviders = {
    local: "Local", cloud: "Cloud · OpenAI", mixed: "Mixed · local and cloud",
    codex: "Cloud · Codex", copilot: "Cloud · Copilot",
  };
  const managedRoutingKinds = new Set(["local", "cloud", "mixed"]);
  const cloudRoutingKinds = new Set(["cloud", "codex", "copilot"]);

  function targetChip(data, policy, name) {
    const target = policy.targets && typeof policy.targets === "object" ? policy.targets[name] : undefined;
    const kind = Object.hasOwn(routingProviders, target?.kind) ? target.kind : "unknown";
    const node = element("span", undefined, `routing-target ${kind}`);
    node.append(element("strong", value(name)), element("span", routingProviders[kind] || "Unreported provider", "target-kind"));
    const routes = Array.isArray(target?.routes) ? target.routes.filter((route) => typeof route === "string") : [];
    if (routes.length) {
      for (const route of routes) {
        const status = namedEntry(data.routes, route);
        const model = configuredText(status?.model);
        node.append(element("span", `${route} (${value(status?.state).replaceAll("_", " ")})${model ? ` · ${model}` : ""}`, "target-routes"));
      }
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
      return { target: rule.target, ruleId: value(rule.id), rule, needsUserText };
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

  function draftTargets(data = payload) {
    const targets = data?.routing_authoring?.targets;
    return sessionMode && targets && typeof targets === "object" && !Array.isArray(targets) ? targets : null;
  }

  function selectionTargets(data, catalog) {
    return Object.fromEntries(Object.entries(catalog).map(([name, kind]) => {
      const routes = namedEntry(data.alias_catalog, name)?.routes;
      const enabled = managedRoutingKinds.has(kind) && Array.isArray(routes) ? routes.filter((entry) =>
        entry?.enabled === true && namedEntry(data.routes, entry.name)?.enabled === true).map((entry) => entry.name) : [];
      return [name, { kind, routes: enabled }];
    }));
  }

  function closeRoutingDraft() {
    clear(draftMount);
    refreshDraft = null;
  }

  function draftButton(text, action) {
    const button = element("button", text, "secondary");
    button.type = "button";
    button.addEventListener("click", action);
    return button;
  }

  let draftFieldSequence = 0;
  function draftField(parent, title, tag = "input", properties = {}) {
    const field = element("div", undefined, "draft-field");
    const label = element("label", title);
    const control = Object.assign(element(tag), properties);
    control.id = `draft-field-${++draftFieldSequence}`;
    label.htmlFor = control.id;
    field.append(label, control);
    parent.append(field);
    return control;
  }

  function options(control, entries) {
    for (const [key, label] of entries) control.add(new Option(label, key));
    return control;
  }

  // The observable projection intentionally omits text matchers and guidance.
  // Prefill only rules we can represent without silently changing semantics.
  const emptyGuidanceHash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
  function editableProjection(data, name, catalog) {
    const entry = namedEntry(data?.routing_policies, name);
    const projection = entry?.projection;
    if (!/^[a-f0-9]{64}$/.test(entry?.policy_sha256 ?? "") || !projection || !catalog || !["active", "shadow"].includes(projection.mode)
      || projection.decision_prompt_sha256 !== emptyGuidanceHash || !Array.isArray(projection.rules)
      || projection.rules.length > 128) return null;
    const policyFields = new Set(["mode", "version", "rules", "decision_model", "decision_targets", "decision_timeout_seconds", "decision_prompt_sha256", "default_target"]);
    if (Object.keys(projection).some(key => !policyFields.has(key))
      || (projection.version != null && (typeof projection.version !== "string" || projection.version.length > 64))) return null;
    const targetExists = key => typeof key === "string" && Object.hasOwn(catalog, key);
    if (projection.default_target != null && !targetExists(projection.default_target)) return null;
    if (projection.decision_model != null) {
      if (!targetExists(projection.decision_model) || catalog[projection.decision_model] !== "local"
        || !Array.isArray(projection.decision_targets)
        || !projection.decision_targets.every(targetExists)
        || JSON.stringify(Object.keys(catalog).filter(key => projection.decision_targets.includes(key))) !== JSON.stringify(projection.decision_targets)
        || !Number.isSafeInteger(projection.decision_timeout_seconds)
        || projection.decision_timeout_seconds < 1 || projection.decision_timeout_seconds > 30) return null;
    } else if (projection.decision_targets?.length || projection.decision_timeout_seconds !== 10) return null;
    const permittedPredicates = new Set(["user_text", "credential_classes", "endpoints", "stream", "tools", "image", "min_input_bytes", "max_input_bytes"]);
    for (const rule of projection.rules) {
      if (!rule || typeof rule !== "object") return null;
      const { id, target, when } = rule;
      if (typeof id !== "string" || !id || id.length > 64 || !targetExists(target) || !when || when.user_text != null
        || Object.keys(when).some(key => !permittedPredicates.has(key))
        || !Array.isArray(when.endpoints) || when.endpoints.length > 1
        || when.endpoints.some(endpoint => !routingEndpoints.has(endpoint))
        || !Array.isArray(when.credential_classes)
        || when.credential_classes.some(cls => typeof cls !== "string" || !cls || /[\r\n]/.test(cls))
        || ["stream", "tools", "image"].some(key => when[key] != null && typeof when[key] !== "boolean")
        || ["min_input_bytes", "max_input_bytes"].some(key => when[key] != null && (!Number.isSafeInteger(when[key]) || when[key] < 0 || when[key] > 8388608))) return null;
    }
    return projection;
  }

  function openRoutingDraft(replacement, opener) {
    let catalog = draftTargets();
    if (!catalog) return;
    if (draftMount.firstElementChild) {
      draftMount.querySelector("h3").focus();
      return;
    }
    let configIdentity = payload.audit.policy_sha256;
    const initialPolicy = replacement ? editableProjection(payload, replacement, catalog) : null;
    const copiedIdentity = initialPolicy ? namedEntry(payload.routing_policies, replacement)?.policy_sha256 : null;
    let copiedPolicyStale = false;
    const targetControls = new Map();
    const knownProviders = new Map(Object.entries(catalog));
    const providerChanges = new Map();
    const providerLabel = (kind) => {
      if (kind === "codex" || kind === "copilot") return `Cloud / ${kind}`;
      return Object.hasOwn(routingProviders, kind) ? routingProviders[kind] : "Unreported provider";
    };
    function fillTargets(control, placeholder, localOnly) {
      const selected = new Set([...control.selectedOptions].map((option) => option.value).filter(Boolean));
      const entries = Object.entries(catalog).filter(([, kind]) => !localOnly || kind === "local");
      const choices = entries.map(([name, kind]) => [name, `${name} · ${providerLabel(kind)}`]);
      const missing = [...selected].filter((name) => !entries.some(([alias]) => alias === name));
      clear(control);
      if (placeholder) options(control, [["", placeholder]]);
      options(control, [...choices, ...missing.map((name) => [name, `${name} · no longer configured`])]);
      if (control.multiple) {
        for (const option of control.options) option.selected = selected.has(option.value);
      } else {
        control.value = [...selected][0] ?? "";
      }
      targetControls.set(control, [placeholder, localOnly]);
      return control;
    }
    const section = element("section", undefined, "routing-draft");
    section.setAttribute("aria-labelledby", "routing-draft-heading");
    const heading = element("h3", "Routing policy draft");
    heading.id = "routing-draft-heading";
    heading.tabIndex = -1;
    section.append(heading, element("p", replacement
      ? initialPolicy
        ? `Draft copied from the current visible configuration for ${replacement}. Review it before staging; the active router has not changed.`
        : `Full replacement draft for ${replacement}. Current rules and private guidance are not copied. Re-enter everything you want to keep.`
      : "Create a virtual alias using existing model aliases. This does not edit the router or grant model access.", "section-note"));
    const editor = element("form", undefined, "draft-form");
    editor.autocomplete = "off";
    const basics = element("div", undefined, "draft-grid");
    const draftFlow = element("div", undefined, "draft-flow-host");
    editor.append(basics, draftFlow);
    const alias = draftField(basics, "Virtual alias", "input", { value: replacement, readOnly: Boolean(replacement), required: true, maxLength: 64 });
    const mode = options(draftField(basics, "Mode", "select"), [["active", "Active · serves selected target"], ["shadow", "Shadow · serves default only"]]);
    const version = draftField(basics, "Version (optional)", "input", { maxLength: 64 });
    const fallback = fillTargets(draftField(basics, "Default target", "select"), "No default", false);
    editor.append(element("p", "In Active mode, a rule miss goes to the configured judge, not the default. A failed decision never escalates or falls back. Shadow mode keeps the judge settings but never calls the judge.", "section-note"));
    const rows = element("div", undefined, "draft-rules");
    const rules = [];
    const add = draftButton("Add rule", () => addRule());
    editor.append(rows, add);

    const useJudge = draftField(editor, "Configure local decision model", "input", { type: "checkbox" });
    useJudge.parentElement.classList.add("draft-checkbox");
    const judgeFields = element("fieldset", undefined, "draft-grid");
    judgeFields.append(element("legend", "Decision settings"));
    const judge = fillTargets(draftField(judgeFields, "Decision model", "select", { required: true }), "Choose local model", true);
    const candidates = fillTargets(draftField(judgeFields, "Decision candidates", "select", { multiple: true, required: true, size: 4 }), null, false);
    const timeout = draftField(judgeFields, "Timeout (seconds)", "input", { type: "number", min: "1", max: "30", value: "10", required: true });
    const guidance = draftField(judgeFields, "Operator guidance", "textarea", { rows: 3, maxLength: 4096 });
    editor.append(judgeFields);
    const actions = element("div", undefined, "draft-actions");
    const validate = element("button", "Validate draft");
    validate.type = "submit";
    const draftPreview = element("div");
    const download = draftButton("Download YAML", () => {
      if (validatedYaml) downloadFile(validatedYaml, "application/yaml", "routing-policy.yaml");
    });
    download.hidden = true;
    actions.append(draftButton("Preview draft", showPreview), validate, download, draftButton("Discard draft", () => {
      closeRoutingDraft();
      (opener?.isConnected ? opener : newDraft).focus();
    }));
    const feedback = element("p", "", "draft-feedback");
    feedback.setAttribute("role", "status");
    const changes = element("p", undefined, "draft-feedback");
    changes.setAttribute("role", "status");
    const confirm = draftButton("Confirm updated providers", () => {
      providerChanges.clear();
      syncProviders();
      if (!validate.disabled) validate.focus();
    });
    confirm.hidden = true;
    editor.append(actions, feedback, changes, confirm);
    const output = draftField(editor, "Validated config fragment", "textarea", { rows: 12, readOnly: true, spellcheck: false });
    output.parentElement.hidden = true;
    section.append(editor, draftPreview);
    draftMount.append(section);

    let revision = 0;
    let validatedYaml = "";
    let validating = false;
    function syncProviders() {
      validate.disabled = validating || copiedPolicyStale || providerChanges.size > 0;
      confirm.hidden = !providerChanges.size;
      changes.textContent = copiedPolicyStale ? "This policy changed after you copied it. Discard this draft and open a fresh one before validating." : providerChanges.size ? `Review changed providers: ${[...providerChanges].map(([name, kind]) =>
        `${name} → ${providerLabel(kind)}`).join("; ")}. Confirm before validating the draft.` : "";
    }
    function invalidate() {
      revision += 1;
      validatedYaml = "";
      download.hidden = true;
      output.value = "";
      output.parentElement.hidden = true;
      feedback.textContent = "";
    }
    function invalidateEdit() {
      if (draftPreview.childElementCount) clear(draftPreview);
      invalidate();
      redrawFlow();
    }
    function syncJudge() {
      useJudge.disabled = !useJudge.checked && !Object.values(catalog).includes("local");
      judgeFields.disabled = judgeFields.hidden = !useJudge.checked;
      fallback.required = mode.value === "shadow";
    }
    function syncRows() {
      rules.forEach((row, index) => {
        row.legend.textContent = `Rule ${index + 1}`;
        row.up.disabled = index === 0;
        row.down.disabled = index === rules.length - 1;
      });
      add.disabled = rules.length >= 128;
    }
    function move(row, delta) {
      const index = rules.indexOf(row);
      const next = index + delta;
      if (next < 0 || next >= rules.length) return;
      const adjacent = rules[next].node;
      rules.splice(index, 1);
      rules.splice(next, 0, row);
      rows.insertBefore(row.node, delta < 0 ? adjacent : adjacent.nextSibling);
      syncRows();
      (delta < 0 ? row.down : row.up).focus();
      invalidateEdit();
    }
    function addRule(initial = null) {
      const node = element("fieldset", undefined, "draft-rule");
      const legend = element("legend");
      const grid = element("div", undefined, "draft-grid");
      node.append(legend, grid);
      const id = draftField(grid, "Rule ID", "input", { required: true, maxLength: 64 });
      const target = fillTargets(draftField(grid, "Target", "select", { required: true }), "Choose target", false);
      const classes = draftField(grid, "Credential classes (one per line)", "textarea", { rows: 2 });
      const endpoint = options(draftField(grid, "Endpoint", "select"), [["", "Either endpoint"], ["chat", "Chat Completions"], ["responses", "Responses"]]);
      const flags = ["stream", "tools", "image"].map((key) => [key, options(draftField(grid, key[0].toUpperCase() + key.slice(1), "select"), [["", "Any"], ["true", "Required"], ["false", "Absent"]])]);
      const low = draftField(grid, "Minimum request bytes", "input", { type: "number", min: "0", max: "8388608" });
      const high = draftField(grid, "Maximum request bytes", "input", { type: "number", min: "0", max: "8388608" });
      const textMode = options(draftField(grid, "Latest user text", "select"), [["", "Do not match text"], ["keywords", "Literal keywords"], ["regex", "Regex"]]);
      const matchText = draftField(grid, "Pattern or keywords (one keyword per line)", "textarea", { rows: 2 });
      const sensitive = draftField(grid, "Case sensitive", "input", { type: "checkbox" });
      sensitive.parentElement.classList.add("draft-checkbox");
      function syncText() {
        matchText.required = Boolean(textMode.value);
        matchText.disabled = sensitive.disabled = !textMode.value;
      }
      textMode.addEventListener("change", syncText);
      syncText();
      if (initial) {
        id.value = initial.id;
        target.value = initial.target;
        classes.value = initial.when.credential_classes.join("\n");
        endpoint.value = initial.when.endpoints[0] || "";
        for (const [key, control] of flags) if (initial.when[key] != null) control.value = String(initial.when[key]);
        if (initial.when.min_input_bytes != null) low.value = String(initial.when.min_input_bytes);
        if (initial.when.max_input_bytes != null) high.value = String(initial.when.max_input_bytes);
      }
      const lines = (control) => control.value.split("\n").filter((part) => part !== "");
      const row = { node, legend, id, target, toPolicy() {
        const when = {};
        if (classes.value) when.credential_classes = lines(classes);
        if (endpoint.value) when.endpoints = [endpoint.value];
        for (const [key, control] of flags) if (control.value) when[key] = control.value === "true";
        if (low.value) when.min_input_bytes = low.valueAsNumber;
        if (high.value) when.max_input_bytes = high.valueAsNumber;
        if (textMode.value) when.user_text = {
          case_sensitive: sensitive.checked,
          [textMode.value]: textMode.value === "regex" ? matchText.value : lines(matchText),
        };
        return { id: id.value, target: target.value, when };
      } };
      const controls = element("div", undefined, "draft-actions");
      row.up = draftButton("Move rule up", () => move(row, -1));
      row.down = draftButton("Move rule down", () => move(row, 1));
      row.remove = draftButton("Remove rule", () => {
        rules.splice(rules.indexOf(row), 1);
        targetControls.delete(target);
        node.remove();
        syncRows();
        add.focus();
        invalidateEdit();
      });
      controls.append(row.up, row.down, row.remove);
      node.append(controls);
      rules.push(row);
      rows.append(node);
      syncRows();
      if (!initial) { id.focus(); invalidateEdit(); }
    }

    function readPolicy() {
      const policy = { mode: mode.value, rules: rules.map((row) => row.toPolicy()) };
      if (version.value) policy.version = version.value;
      if (fallback.value) policy.default_target = fallback.value;
      if (useJudge.checked) {
        policy.decision_model = judge.value;
        policy.decision_targets = [...candidates.selectedOptions].map((option) => option.value);
        policy.decision_timeout_seconds = timeout.valueAsNumber;
        if (guidance.value) policy.decision_prompt = guidance.value;
      }
      return policy;
    }

    function draftProjection() {
      const { decision_prompt: _guidance, ...projection } = readPolicy();
      projection.rules = projection.rules.map((rule) => {
        const text = rule.when.user_text;
        return { ...rule, when: { ...rule.when, user_text: text ? {
          keyword_count: text.keywords?.length ?? 0,
          has_regex: Boolean(text.regex), case_sensitive: text.case_sensitive,
        } : null } };
      });
      return projection;
    }

    function redrawFlow(focusKey = null) {
      const projection = draftProjection();
      const targets = selectionTargets(payload, catalog);
      const button = (text, action, key) => {
        const control = draftButton(text, action);
        if (key) control.dataset.flowControl = key;
        return control;
      };
      const group = (label) => {
        const node = element("div", undefined, "flow-edit-controls");
        node.setAttribute("role", "group");
        node.setAttribute("aria-label", label);
        return node;
      };
      // The controls in the diagram mirror the existing canonical form.
      function visualSelect(source, labelText, ariaLabel, key, update) {
        const label = element("label", labelText, "flow-target-editor");
        const select = element("select");
        select.setAttribute("aria-label", ariaLabel);
        select.dataset.flowControl = key;
        for (const option of source.options) select.add(new Option(option.text, option.value));
        select.value = source.value;
        select.addEventListener("change", event => {
          event.stopPropagation();
          source.value = select.value;
          if (update) update();
          invalidateEdit();
          redrawFlow(key);
        });
        label.append(select);
        return label;
      }
      const controls = {
        modeControl: () => visualSelect(mode, "Routing mode", "Visual routing mode", "mode", syncJudge),
        add: () => {
          const control = button("Add route rule", () => addRule(), "add");
          control.disabled = rules.length >= 128;
          return control;
        },
        defaultControl: () => visualSelect(fallback, "Change default target", "Visual default target", "default"),
        judgeControl: () => button("Edit decision settings", () => useJudge.disabled ? mode.focus() : useJudge.focus()),
        ruleControls(index) {
          const row = rules[index];
          const node = group(`Visual rule ${index + 1} controls`);
          node.append(button("Edit conditions", () => row.id.focus()));
          for (const [delta, label, key] of [[-1, "Earlier", "up"], [1, "Later", "down"]]) {
            const control = button(label, () => {
              move(row, delta);
              redrawFlow(`${row.id.id}-${delta < 0 ? "down" : "up"}`);
            }, `${row.id.id}-${key}`);
            control.disabled = delta < 0 ? index === 0 : index === rules.length - 1;
            node.append(control);
          }
          node.append(button("Remove rule", () => { row.remove.click(); redrawFlow("add"); }));
          return node;
        },
        ruleTarget(index) {
          const row = rules[index];
          return visualSelect(row.target, "Change rule destination", `Visual target for rule ${index + 1}`, `${row.id.id}-destination`);
        },
      };
      const graph = routingFlow(payload, alias.value, {projection, targets}, projection, projection.mode, controls).graph;
      const title = element("h4", "Visual routing editor · draft only");
      const help = element("p", "Change destinations and reorder rules here, or select Edit conditions for detailed fields. Validate and export the draft before staging a change.", "section-note");
      draftFlow.replaceChildren(title, help, graph);
      if (focusKey) [...draftFlow.querySelectorAll("[data-flow-control]")].find(node => node.dataset.flowControl === focusKey)?.focus();
    }

    function showPreview() {
      if (!editor.reportValidity()) return;
      const projection = draftProjection();
      const targets = selectionTargets(payload, catalog);
      const classes = projection.rules.flatMap((rule) => rule.when.credential_classes || []);
      const draft = { projection, targets, credential_classes: [...new Set(classes)].sort() };
      clear(draftPreview);
      const heading = element("h4", "Draft preview · not validated");
      heading.tabIndex = -1;
      const selection = selectionMap(payload, alias.value, draft, projection, projection.mode);
      draftPreview.append(heading, element("p", "Preview a request shape without running a model or checking access. Route health reflects the status snapshot at preview time.", "section-note"), selection.map);
      appendRoutingPreview(draftPreview, payload, alias.value, draft, selection, false);
      heading.focus();
    }

    refreshDraft = (nextCatalog, nextIdentity) => {
      const stale = initialPolicy && namedEntry(payload.routing_policies, replacement)?.policy_sha256 !== copiedIdentity;
      const newlyStale = stale && !copiedPolicyStale;
      if (stale) copiedPolicyStale = true;
      if (!newlyStale && nextIdentity === configIdentity && JSON.stringify(nextCatalog) === JSON.stringify(catalog)) {
        // Health and capacity can change without a policy digest change.
        redrawFlow();
        return;
      }
      for (const control of targetControls.keys()) {
        for (const { value: name } of control.selectedOptions) {
          const kind = namedEntry(nextCatalog, name);
          if (kind && knownProviders.has(name) && knownProviders.get(name) !== kind) providerChanges.set(name, kind);
        }
      }
      for (const [name, kind] of Object.entries(nextCatalog)) knownProviders.set(name, kind);
      catalog = nextCatalog;
      configIdentity = nextIdentity;
      for (const [control, [placeholder, localOnly]] of targetControls) fillTargets(control, placeholder, localOnly);
      syncJudge();
      invalidateEdit();
      syncProviders();
      feedback.textContent = "Router configuration changed. Review the target choices and validate the draft again.";
    };
    if (initialPolicy) {
      mode.value = initialPolicy.mode;
      version.value = initialPolicy.version ?? "";
      fallback.value = initialPolicy.default_target ?? "";
      if (initialPolicy.decision_model) {
        useJudge.checked = true;
        judge.value = initialPolicy.decision_model;
        const selected = new Set(initialPolicy.decision_targets);
        for (const option of candidates.options) option.selected = selected.has(option.value);
        timeout.value = String(initialPolicy.decision_timeout_seconds);
      }
      initialPolicy.rules.forEach(rule => addRule(rule));
    }
    syncJudge();
    editor.addEventListener("input", event => {
      if (draftFlow.contains(event.target)) return;
      // A text field's change event fires on blur, during a pointer click.
      // Redrawing then would replace the flow control before it receives the click.
      syncJudge();
      invalidateEdit();
    });
    redrawFlow();
    editor.addEventListener("submit", async (event) => {
      event.preventDefault();
      if (validate.disabled) return;
      invalidate();
      const ownRevision = revision;
      const draftAlias = alias.value;
      const policy = readPolicy();
      validating = true;
      syncProviders();
      feedback.textContent = "Validating against the current router configuration…";
      const current = () => draftMount.contains(editor) && revision === ownRevision;
      try {
        const response = await fetch("/dashboard/routing/validate", {
          method: "POST", credentials: "same-origin", cache: "no-store", redirect: "error",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ intent: replacement ? "replace" : "create", alias: draftAlias, policy }),
        });
        if (!current()) return;
        if (response.status === 401) {
          closeRoutingDraft();
          window.location.replace("/dashboard");
          return;
        }
        const result = await response.json();
        if (!current()) return;
        if (!response.ok || result.valid !== true) {
          feedback.textContent = typeof result.error === "string" ? result.error : "Draft validation was not available.";
          return;
        }
        if (result.policy_sha256 !== configIdentity) {
          feedback.textContent = "Router configuration changed. Refresh status and validate the draft again.";
          return;
        }
        output.value = JSON.stringify({ routing_policies: { [draftAlias]: policy } }, null, 2);
        const yamlQuote = (input) => JSON.stringify(input).replace(/[\u007f-\u009f\u2028\u2029\ufeff]/g,
          (character) => `\\u${character.charCodeAt(0).toString(16).padStart(4, "0")}`);
        validatedYaml = `routing_policies:\n  ${yamlQuote(draftAlias)}: ${yamlQuote(policy)}\n`;
        download.hidden = false;
        output.parentElement.hidden = false;
        feedback.textContent = "Draft validated. Nothing was applied.";
      } catch {
        if (current()) feedback.textContent = "Could not validate the draft. No configuration was changed.";
      } finally {
        validating = false;
        syncProviders();
      }
    });
    heading.focus();
  }

  // An explicit topology of configured paths; this is neither a reservation
  // nor a report of a live request. Keep the detailed rule table alongside it.
  function routingFlow(data, name, policy, projection, mode, edit = null) {
    const graph = element("section", undefined, "routing-flow");
    graph.setAttribute("aria-label", edit ? "Visual routing editor" : `Routing flow for ${name}`);
    const shadow = mode === "shadow";
    const known = mode === "active" || shadow;
    const hasJudge = typeof projection.decision_model === "string";
    const source = element("div", undefined, "flow-source");
    source.append(element("span", "Incoming request", "flow-kicker"),
      element("strong", name || "New virtual alias"), element("span", shadow ? "Shadow · serves default only" : known ? "Active · first match wins" : "Unreported mode", "flow-caption"));
    graph.append(source);
    const branches = element("div", undefined, "flow-branches");
    graph.append(branches);
    const arrow = () => {
      const node = element("span", "→", "flow-arrow");
      node.setAttribute("aria-hidden", "true");
      return node;
    };
    const rulePaths = new Map();
    let judgePath, baseline;
    function path(label, title, note, target) {
      const row = element("div", undefined, "flow-path");
      const condition = element("div", undefined, "flow-condition");
      condition.append(element("span", label, "flow-kicker"), element("strong", title));
      if (note) condition.append(element("p", note, "flow-caption"));
      const destination = element("div", undefined, "flow-destination");
      destination.append(element("span", "Target alias / configured routes", "flow-kicker"));
      if (target) destination.append(targetChip(data, policy, target));
      else destination.append(element("span", "No target selected", "flow-caption"));
      row.append(condition, arrow(), destination);
      branches.append(row);
      return { row, condition, destination };
    }
    function terminal() {
      const ignored = !shadow && hasJudge;
      const {row, condition, destination} = path(shadow ? "Serving path" : "Rule miss",
        shadow ? "Shadow baseline" : ignored ? "Unused default" : "Default target",
        shadow ? "All requests use this target." : ignored ? "Not a fallback after a judge failure." :
          "Used only when no rule matches and the judge is off.",
        projection.default_target);
      if (!projection.default_target && !ignored) destination.append(element("span",
        edit ? "Choose a default in the draft if needed." : "Unmatched requests are refused.", "flow-caption"));
      if (ignored) row.classList.add("flow-inactive");
      baseline = row;
      if (edit) condition.append(edit.defaultControl());
    }
    if (edit && edit.modeControl) source.append(edit.modeControl());
    if (shadow) terminal();
    const rules = Array.isArray(projection.rules) ? projection.rules.filter(rule => rule && typeof rule === "object") : [];
    rules.forEach((rule, i) => {
      const {row, condition, destination} = path(
        shadow ? `Advisory rule ${i + 1}` : `Rule ${i + 1} · on match`,
        rule.id || "Untitled rule", shadow ? "Never changes serving target." : "Evaluated in this order.", rule.target);
      const predicates = element("div", undefined, "flow-predicates");
      predicates.append(...predicateChips(rule.when));
      condition.append(predicates);
      if (shadow) row.classList.add("flow-advisory");
      if (edit) {
        condition.append(edit.ruleControls(i));
        destination.append(edit.ruleTarget(i));
      }
      rulePaths.set(rule, row);
    });
    if (!rules.length) branches.append(element("p", "No ordered rules configured.", "flow-caption"));
    if (edit) branches.append(edit.add());
    if (hasJudge) {
      const {row, condition, destination} = path(shadow ? "Advisory · off" : "Rule miss", "Local decision model",
        shadow ? "Never invoked in shadow mode." : "A failed decision refuses the request; no default or escalation.", projection.decision_model);
      judgePath = row;
      if (shadow) row.classList.add("flow-inactive");
      const candidates = element("div", undefined, "flow-candidates");
      candidates.append(element("span", "Decision candidates (not selected yet)", "flow-kicker"));
      const names = Array.isArray(projection.decision_targets) ? projection.decision_targets.filter(x => typeof x === "string") : [];
      for (const candidate of names) candidates.append(targetChip(data, policy, candidate));
      if (!names.length) candidates.append(element("span", "None selected", "flow-caption"));
      destination.append(candidates);
      if (edit) condition.append(edit.judgeControl());
    } else if (edit) {
      const off = path("Rule miss", "Decision model off", "Unmatched requests skip this step.", null);
      off.condition.append(edit.judgeControl());
    }
    if (!shadow) terminal();
    graph.append(element("p", "Configured topology · not a live request decision. Health is a status snapshot; grants, request fit and backend availability still matter.", "flow-footnote"));
    return { graph, highlight(outcome) {
      const chosen = !outcome || !known ? null : shadow ? baseline : outcome.needsUserText ? null :
        outcome.rule ? rulePaths.get(outcome.rule) : outcome.decision ? judgePath : baseline;
      for (const row of branches.querySelectorAll(".flow-path")) {
        row.classList.toggle("flow-preview-match", row === chosen);
        if (row === chosen) row.setAttribute("aria-current", "step");
        else row.removeAttribute("aria-current");
      }
    } };
  }

  function selectionMap(data, name, policy, projection, mode) {
    const map = element("ol", undefined, `selection-map ${mode}`);
    map.setAttribute("role", "list");
    map.setAttribute("aria-label", `Selection order for ${name}`);
    function step(title, note) {
      const node = element("li", undefined, "selection-step");
      node.append(element("h4", title), element("p", note, "section-note"));
      map.append(node);
      return node;
    }
    const hasJudge = typeof projection.decision_model === "string";
    const shadow = mode === "shadow";
    const paths = new Map();
    let baseline;
    function defaultStep() {
      const node = step("Default target", shadow
        ? "Shadow mode serves only this baseline."
        : hasJudge ? "Configured but not used when a decision model is set. A failed decision never uses the default."
          : "Used if no rule matches. Without a default, an unmatched request is refused.");
      if (typeof projection.default_target === "string") node.append(targetChip(data, policy, projection.default_target));
      else node.append(element("p", "No default configured.", "section-note"));
      baseline = node;
    }
    if (shadow) defaultStep();
    const rules = (Array.isArray(projection.rules) ? projection.rules : []).filter((rule) => rule && typeof rule === "object");
    const ruleStep = step("Ordered rules", shadow ? "First match is advisory only; it never changes the serving target." : "First match wins. Next step runs only if no rule matches.");
    if (!rules.length) ruleStep.append(element("p", "No rules configured.", "section-note"));
    const list = element("table", undefined, "routing-rules");
    list.setAttribute("role", "table");
    list.setAttribute("aria-label", `Ordered rules for ${name}`);
    const thead = element("thead");
    thead.setAttribute("role", "rowgroup");
    const header = element("tr");
    header.setAttribute("role", "row");
    for (const title of ["Rule", "Match conditions", "Target"]) {
      const th = element("th", title);
      th.scope = "col";
      th.setAttribute("role", "columnheader");
      header.append(th);
    }
    thead.append(header);
    const body = element("tbody");
    body.setAttribute("role", "rowgroup");
    rules.forEach((rule, index) => {
      const row = element("tr");
      row.setAttribute("role", "row");
      const label = element("td", undefined, "rule-name");
      const match = element("td", undefined, "rule-match");
      const destination = element("td", undefined, "rule-target");
      for (const cell of [label, match, destination]) cell.setAttribute("role", "cell");
      label.append(element("span", `#${index + 1}`, "rule-order"), document.createTextNode(" "), element("strong", value(rule.id)));
      match.append(...predicateChips(rule.when));
      destination.append(targetChip(data, policy, rule.target));
      row.append(label, match, destination);
      body.append(row);
      paths.set(rule, row);
    });
    list.append(thead, body);
    if (rules.length) ruleStep.append(list);
    const decisionStep = step("Local decision model", shadow ? "Never invoked in shadow mode."
      : hasJudge ? "On a rule miss, the local judge chooses only among eligible candidates. It cannot grant cloud access."
        : "Off. Unmatched requests skip this step.");
    if (hasJudge) {
      const candidates = Array.isArray(projection.decision_targets) ? projection.decision_targets.filter((t) => typeof t === "string") : [];
      const judge = element("div", undefined, "judge-summary");
      judge.append(targetChip(data, policy, projection.decision_model));
      if (Number.isSafeInteger(projection.decision_timeout_seconds)) {
        judge.append(chip(`Timeout ${projection.decision_timeout_seconds}s`));
      }
      decisionStep.append(judge);
      const lane = (label, matchesKind) => {
        const node = element("div", undefined, "candidate-lane");
        const aliases = candidates.filter((target) => {
          const kind = policy.targets?.[target]?.kind;
          return matchesKind(kind);
        });
        node.append(element("h5", label));
        if (!aliases.length) node.append(element("p", "None configured", "section-note"));
        for (const target of aliases) node.append(targetChip(data, policy, target));
        return node;
      };
      const lanes = element("div", undefined, "candidate-lanes");
      lanes.append(lane("Local candidates", (kind) => kind === "local"),
        lane("Cloud candidates", (kind) => cloudRoutingKinds.has(kind)));
      if (candidates.some((target) => policy.targets?.[target]?.kind === "mixed")) {
        lanes.append(lane("Mixed candidates", (kind) => kind === "mixed"));
      }
      decisionStep.append(lanes);
      for (const target of candidates) {
        if (!Object.hasOwn(routingProviders, policy.targets?.[target]?.kind)) {
          decisionStep.append(targetChip(data, policy, target));
        }
      }
    }
    if (!shadow) defaultStep();
    let highlighted;
    return { map, highlight(outcome) {
      highlighted?.removeAttribute("aria-current");
      highlighted = !outcome ? null : shadow ? baseline : outcome.needsUserText ? null
        : outcome.rule ? paths.get(outcome.rule) : outcome.decision ? decisionStep : baseline;
      highlighted?.setAttribute("aria-current", "step");
    } };
  }

  function policyDisclosure(name, key, title, hint) {
    const state = routingDisclosures.get(name) || {};
    routingDisclosures.set(name, state);
    const details = element("details", undefined, "policy-disclosure");
    const summary = element("summary");
    summary.append(element("span", title), element("span", hint, "disclosure-hint"));
    details.append(summary);
    details.open = Boolean(state[key]);
    details.addEventListener("toggle", () => {
      if (details.isConnected) state[key] = details.open;
    });
    return details;
  }

  function appendRoutingPreview(item, data, name, policy, selection, persistent = true) {
    // Simulate the deterministic part of rule evaluation locally; the router
    // is never called and the policy regex stays server-side.
    const projection = policy.projection;
    const preview = persistent ? routingPreviews.get(name) : null;
    const controls = element("div", undefined, "routing-sim");
    const previewPanel = persistent ? policyDisclosure(name, "preview", "Preview a request", "Local simulation · no inference") : controls;
    const classSelect = element("select");
    classSelect.setAttribute("aria-label", `Credential class for ${name} simulation`);
    const classes = Array.isArray(policy.credential_classes) ? policy.credential_classes.filter((c) => typeof c === "string") : [];
    const unknownOption = element("option");
    unknownOption.value = "";
    unknownOption.textContent = "No class selected";
    classSelect.append(unknownOption);
    for (const cls of classes) {
      const option = element("option", cls);
      option.value = cls;
      classSelect.append(option);
    }
    if (preview && classes.includes(preview.credentialClass)) classSelect.value = preview.credentialClass;
    const endpointSelect = element("select");
    endpointSelect.setAttribute("aria-label", `Endpoint for ${name} simulation`);
    for (const [endpoint, title] of [["chat", "Chat Completions"], ["responses", "Responses"]]) {
      const option = element("option", title);
      option.value = endpoint;
      endpointSelect.append(option);
    }
    if (preview) endpointSelect.value = preview.endpoint;
    const bytesInput = element("input");
    bytesInput.type = "number";
    bytesInput.min = "0";
    bytesInput.value = preview?.bytes ?? "1024";
    bytesInput.setAttribute("aria-label", `Input size in bytes for ${name} simulation`);
    const field = (label, input) => {
      const wrapper = element("label", label, "routing-sim-field");
      wrapper.append(input);
      return wrapper;
    };
    const makeToggle = (label, initial) => {
      const labelNode = element("label", undefined, "routing-sim-toggle");
      const box = element("input");
      box.type = "checkbox";
      box.checked = initial;
      box.setAttribute("aria-label", `${label} for ${name} simulation`);
      labelNode.append(box, document.createTextNode(` ${label}`));
      return { labelNode, box };
    };
    const stream = makeToggle("Streaming", preview?.stream ?? false);
    const tools = makeToggle("Tools", preview?.tools ?? false);
    const image = makeToggle("Image", preview?.image ?? false);
    const result = element("p", undefined, "routing-sim-result");
    result.setAttribute("role", "status");
    const rerun = () => {
      clear(result);
      const shape = {
        credentialClass: classSelect.value || null,
        endpoint: endpointSelect.value === "responses" ? "responses" : "chat",
        stream: stream.box.checked,
        tools: tools.box.checked,
        image: image.box.checked,
        inputBytes: Number.isSafeInteger(Number(bytesInput.value)) && Number(bytesInput.value) >= 0 ? Number(bytesInput.value) : 0,
      };
      if (persistent) routingPreviews.set(name, {
        credentialClass: classSelect.value, endpoint: shape.endpoint, bytes: bytesInput.value,
        stream: shape.stream, tools: shape.tools, image: shape.image,
      });
      const outcome = simulateRouting(projection, shape);
      const shadow = projection.mode === "shadow";
      selection.highlight(!persistent || previewPanel.open ? outcome : null);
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
      if (!shadow && outcome.ruleId === null && !outcome.target) {
        result.append(element("span", "No default is configured; an unmatched request is rejected.", "routing-sim-caveat"));
      }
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
    const fields = element("div", undefined, "routing-sim-fields");
    fields.append(field("Credential class", classSelect), field("Endpoint", endpointSelect), field("Request size (bytes)", bytesInput));
    const features = element("fieldset", undefined, "routing-sim-features");
    features.append(element("legend", "Request features"), stream.labelNode, tools.labelNode, image.labelNode);
    controls.append(fields, features, result);
    if (persistent) {
      previewPanel.append(controls);
      previewPanel.addEventListener("toggle", rerun);
    }
    item.append(previewPanel);
    rerun();
  }

  function renderReload(data) {
    const host = byId("reload-host");
    clear(host);
    const enabled = sessionMode && data.routing_reload_enabled === true;
    document.querySelector(".masthead .subtitle").textContent = enabled
      ? "Operator dashboard · Routing reload enabled" : "Read-only operator dashboard";
    if (!enabled) return;
    const panel = element("article", undefined, "routing-policy");
    const review = element("button", "Review staged changes");
    const notice = element("p", "", "notice");
    notice.setAttribute("role", "status");
    const details = element("div");
    panel.append(element("h3", "Reload routing policies"),
      element("p", "Reads the router’s config file, not the draft above. Back it up and stage only routing policy changes on the host. To roll back, stage the backup and review again.", "section-note"),
      review, notice, details);
    host.append(panel);

    async function submit(body) {
      const response = await fetch("/dashboard/routing/reload", {
        method: "POST", credentials: "same-origin", cache: "no-store", redirect: "error",
        headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
      });
      if (response.status === 401) window.location.replace("/dashboard");
      if (!response.ok) throw Error();
      return response.json();
    }
    review.addEventListener("click", async () => {
      clear(details);
      review.disabled = true;
      notice.textContent = "Validating the staged configuration…";
      try {
        const result = await submit({ action: "preview" });
        if (!panel.isConnected) return;
        if (result.generation !== data.audit.policy_generation) {
          notice.textContent = "The active generation changed. Refresh before reviewing.";
          return;
        }
        const catalog = draftTargets(data);
        if (!catalog) {
          notice.textContent = "The routing target catalog is unavailable. Refresh before reviewing.";
          return;
        }
        const targets = selectionTargets(data, catalog);
        for (const [name, next] of Object.entries(result.changes)) {
          const old = namedEntry(data.routing_policies, name);
          details.append(element("h4", `${next ? old ? "Change" : "Add" : "Remove"} · ${name}`));
          for (const [label, policy] of [["Active", old], ["Staged", next]]) {
            if (!policy) continue;
            const projection = policy.projection;
            details.append(element("p", `${label} · ${projection.mode} · version ${value(projection.version)} · ${policy.policy_sha256}`, "route-meta"),
              selectionMap(data, `${label}: ${name}`, { ...policy, targets }, projection, projection.mode).map);
          }
        }
        notice.textContent = `Validated against generation ${result.generation}. Check private text and model guidance in the file. Activation changes new requests, not grants. Review expires in two minutes.`;
        const activate = element("button", "Activate reviewed changes");
        const cancel = element("button", "Dismiss review");
        cancel.addEventListener("click", () => { clear(details); notice.textContent = "Review dismissed. The file is still staged."; });
        activate.addEventListener("click", async () => {
          review.disabled = activate.disabled = cancel.disabled = true;
          notice.textContent = "Activating and checking live status…";
          const unknown = "Activation not verified. Refresh and check the live generation before retrying.";
          try {
            const receipt = await submit({ action: "activate", ticket: result.ticket });
            const active = await loadStatus();
            if (!active) throw Error();
            const feedback = host.querySelector('[role="status"]');
            if (feedback) feedback.textContent = active.audit.policy_generation === receipt.generation
              && receipt.generation === result.generation + 1 && active.audit.policy_sha256 === result.sha256 && receipt.sha256 === result.sha256
              ? `Verified active generation ${receipt.generation}.` : unknown;
          } catch {
            clear(details);
            notice.textContent = unknown;
            review.disabled = false;
          }
        });
        details.append(activate, cancel);
      } catch {
        clear(details);
        notice.textContent = "No valid routing-only change to review. Check the file with --check-config and refresh.";
      } finally {
        review.disabled = false;
      }
    });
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
      const header = element("header", undefined, "policy-header");
      const identity = element("div", undefined, "policy-header-identity");
      const meta = element("p", undefined, "policy-meta");
      const count = Array.isArray(projection.rules) ? projection.rules.length : 0;
      meta.append(element("span", `${mode} mode`, `badge ${mode}`), element("span", `Version ${value(projection.version)}`), element("span", `${number(count)} ${count === 1 ? "rule" : "rules"}`));
      identity.append(element("p", "Virtual alias", "policy-kicker"), element("h3", name), meta);
      header.append(identity);
      const authoringTargets = draftTargets();
      if (authoringTargets) header.append(draftButton(
        editableProjection(data, name, authoringTargets) ? "Edit visual draft" : "Start replacement draft",
        (event) => openRoutingDraft(name, event.currentTarget)));
      item.append(header);
      const selection = selectionMap(data, name, policy, projection, mode);
      const flow = routingFlow(data, name, policy, projection, mode);
      const detailed = policyDisclosure(name, "selection", "Detailed selection order", "Rule table · decision candidates · default");
      detailed.append(selection.map);
      item.append(flow.graph, detailed);
      const highlight = selection.highlight;
      selection.highlight = (outcome) => { highlight(outcome); flow.highlight(outcome); };
      appendRoutingPreview(item, data, name, policy, selection);

      // Alias grants alone do not establish target or endpoint reachability.
      const grants = policy.credential_grants && typeof policy.credential_grants === "object" && !Array.isArray(policy.credential_grants) ? policy.credential_grants : {};
      const grantEntries = Object.entries(grants).filter(([, aliases]) => Array.isArray(aliases)).sort(([a], [b]) => a.localeCompare(b));
      const access = policyDisclosure(name, "access", "Access & policy details", "Alias grants · policy identity");
      const detail = element("div", undefined, "policy-access");
      const digest = element("p", "Policy identity ", "policy-digest");
      digest.append(element("code", value(policy.policy_sha256)));
      detail.append(digest, element("p", "Alias grants allow a credential to request this policy. They do not establish access to a particular target or endpoint.", "section-note"));
      if (grantEntries.length) {
        const table = element("table", undefined, "routing-credential");
        table.setAttribute("aria-label", "Policy alias grants");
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
          const cell = element("td");
          cell.append(element("span", granted ? "granted" : "not granted", `badge ${granted ? "serving" : "muted"}`));
          row.append(cell);

          table.append(row);
        }
        detail.append(table);
      } else detail.append(element("p", "No credential grants were reported.", "section-note"));
      access.append(detail);
      item.append(access);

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
    downloadFile(body, "application/json", "model-router-safe-diagnostics.json");
    setNotice("Downloaded redacted diagnostics. Route names, models, endpoints, aliases, credentials, policy identities, and server metrics are omitted.");
  }

  function downloadFile(body, type, filename) {
    const url = URL.createObjectURL(new Blob([body], { type }));
    const link = element("a", "");
    link.href = url;
    link.download = filename;
    document.body.append(link);
    link.click();
    link.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 0);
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
    renderSummary(data); renderTelemetry(data);
    renderRoutes(data);
    renderRouteDetail(data);
    renderProbes(data);
    renderPolicy(data);
    const catalog = draftTargets(data);
    newDraft.hidden = !catalog;
    if (!catalog) closeRoutingDraft();
    else refreshDraft?.(catalog, data.audit.policy_sha256);
    renderRoutingPolicies(data);
    renderReload(data);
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

  async function loadStatus(background = false) {
    if ((!sessionMode && !bearerKey) || (background && activeController)) return;
    generation += 1;
    const ownGeneration = generation;
    if (activeController) activeController.abort();
    const controller = new AbortController();
    activeController = controller;
    const deadline = window.setTimeout(() => controller.abort(new DOMException("Status request timed out", "TimeoutError")), 15000);
    if (!background) {
      setNotice("Loading current router status…", "pending");
      setConnection("Loading", "muted");
    }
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
      if (!background || notice.classList.contains("error")) setNotice("Current status loaded. Refresh is read-only.");
      return data;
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
      window.clearTimeout(deadline);
      if (ownGeneration === generation) activeController = null;
    }
  }

  function setupFirstEndpoint() {
    const panel = byId("first-endpoint"), form = byId("first-endpoint-form");
    const fields = byId("first-endpoint-fields"), modelFields = byId("first-endpoint-model-fields");
    const message = byId("first-endpoint-status"), activation = byId("first-endpoint-activation");
    const discoveryMessage = byId("first-endpoint-discovery-status");
    const list = byId("first-endpoint-list"), refresh = byId("first-endpoint-refresh");
    const discover = byId("first-endpoint-discover"), probe = byId("first-endpoint-probe");
    const submit = byId("first-endpoint-submit"), model = byId("first-endpoint-model");
    const provider = byId("first-endpoint-provider"), url = byId("first-endpoint-url");
    const apiKey = byId("first-endpoint-api-key"), alias = byId("first-endpoint-alias");
    const lanes = byId("first-endpoint-lanes"), context = byId("first-endpoint-context");
    const path = "/dashboard/setup/endpoints";
    const options = { credentials: "same-origin", cache: "no-store", redirect: "error" };
    const restart = "Restart Router to apply the saved configuration.";
    let phase = null, snapshot = null, needsReview = false, localUrl = "", suggestion = "";
    const laneDraft = { local: "1", openai: "4" };
    const openai = () => provider.value === "openai";

    function syncControls() {
      fields.disabled = !snapshot?.can_save || needsReview || phase === "write" || phase === "read";
      discover.disabled = phase !== null;
      model.disabled = modelFields.hidden || phase === "probe";
      submit.disabled = phase !== null || !model.value;
      probe.disabled = phase !== null || !model.value;
      refresh.disabled = phase !== null;
      for (const remove of list.querySelectorAll("button")) remove.disabled = !snapshot?.can_save || needsReview || phase !== null;
    }

    function placeholder(label) {
      const option = element("option", label);
      option.value = "";
      return option;
    }

    function clearDiscovery() {
      modelFields.hidden = true;
      model.replaceChildren(placeholder("Check live models first"));
      context.value = "";
      if (alias.value === suggestion) alias.value = "";
      suggestion = "";
      syncControls();
    }

    function syncProvider() {
      byId("first-endpoint-openai-key-wrap").hidden = !openai();
      byId("first-endpoint-cloud-help").hidden = !openai();
      byId("first-endpoint-local-help").hidden = openai();
      byId("first-endpoint-url-help").hidden = openai();
      apiKey.required = openai();
      apiKey.disabled = !openai();
      if (!openai()) apiKey.value = "";
      url.readOnly = openai();
      url.value = openai() ? "https://api.openai.com/v1" : localUrl;
      lanes.value = laneDraft[provider.value];
      clearDiscovery();
    }

    function endpointChanged() {
      clearDiscovery();
      discoveryMessage.textContent = "Endpoint changed. Check live models again.";
    }
    provider.addEventListener("change", () => { syncProvider(); endpointChanged(); });
    url.addEventListener("input", () => { localUrl = url.value; endpointChanged(); });
    apiKey.addEventListener("input", endpointChanged);
    lanes.addEventListener("input", () => { laneDraft[provider.value] = lanes.value; });
    model.addEventListener("change", () => {
      const option = model.selectedOptions[0];
      const limit = option?.dataset.context;
      context.value = limit || "";
      if (model.value && (!alias.value || alias.value === suggestion)) {
        suggestion = model.value.toLowerCase().replace(/[^a-z0-9_-]+/g, "-").replace(/^[^a-z0-9]+/, "").slice(0, 58) || "local-chat";
        alias.value = suggestion;
      }
      discoveryMessage.textContent = model.value && !limit
        ? "The server did not report a context limit. Enter a limit you have tested."
        : "Review the alias and limits before saving. Probing capabilities is optional.";
      syncControls();
    });

    function request(method, body, suffix = "") {
      return fetch(path + suffix, { ...options, method, headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
        // The server can run four sequential 30-second probes after discovery.
        signal: AbortSignal.timeout(body.probe ? 135000 : 20000) });
    }
    async function readConfig() {
      const response = await fetch(path, { ...options, signal: AbortSignal.timeout(10000) });
      if (!response.ok) throw new Error("Endpoint list unavailable");
      const result = await response.json();
      if (typeof result.can_save !== "boolean" || !Array.isArray(result.endpoints)) throw new Error("Invalid endpoint list");
      snapshot = result;
      form.hidden = !result.can_save;
      activation.textContent = !result.can_save
        ? "This config is no longer managed by endpoint setup. Review config.yaml; this form will not overwrite it."
        : result.pending_restart === true ? `Restart required. ${restart}`
          : result.pending_restart === false ? "Saved endpoints match the running configuration. See Routes for current health."
            : "Could not compare saved endpoints with the running configuration.";
      list.replaceChildren();
      for (const endpoint of result.endpoints) {
        const row = element("div", undefined, "endpoint-row");
        const detail = element("div");
        detail.append(element("strong", endpoint.alias), element("span", `${endpoint.provider === "openai" ? "OpenAI cloud" : "Local"} · ${endpoint.model}`),
          element("small", `${endpoint.base_url} · ${number(endpoint.context_limit)} tokens · ${number(endpoint.lanes)} concurrent`));
        const remove = element("button", `Remove ${endpoint.alias}`);
        remove.type = "button";
        remove.addEventListener("click", () => {
          if (phase !== null || needsReview || !snapshot?.can_save) return;
          if (window.confirm(`Remove ${endpoint.alias} from the saved configuration? The running Router needs a restart to apply the change.`)) {
            void mutate("DELETE", { alias: endpoint.alias });
          }
        });
        row.append(detail, remove); list.append(row);
      }
      if (result.can_save && !result.endpoints.length) list.append(element("p", "No saved endpoints yet.", "empty"));
      return result;
    }

    async function reloadEndpoints() {
      if (phase !== null) return;
      phase = "read"; syncControls();
      message.textContent = "Checking saved endpoints…";
      try {
        await readConfig();
        needsReview = false;
        message.textContent = "";
      } catch {
        snapshot = null;
        activation.textContent = "Saved configuration unavailable.";
        message.textContent = "Could not check saved endpoints. Select Refresh endpoints to try again.";
      } finally { phase = null; syncControls(); }
    }

    async function runDiscovery(isProbe) {
      if (phase !== null || needsReview || !snapshot?.can_save || (isProbe && !model.value)) return;
      if (!url.reportValidity() || (openai() && !apiKey.reportValidity())) return;
      const selected = model.value;
      const input = { base_url: url.value.trim(), provider: provider.value, api_key: openai() ? apiKey.value.trim() : null };
      if (isProbe) Object.assign(input, { model: selected, probe: true });
      phase = isProbe ? "probe" : "discover";
      if (!isProbe) clearDiscovery();
      for (const control of [url, provider]) control.disabled = true;
      if (openai()) apiKey.disabled = true;
      syncControls();
      discoveryMessage.textContent = isProbe ? "Probing the upstream model for text, tools, structured output, and streaming…" : "Checking live models…";
      try {
        const response = await request("POST", input, "/discover");
        const result = await response.json();
        if (!response.ok) throw new Error(typeof result.error === "string" ? result.error : "Model check failed.");
        const models = result.live && Array.isArray(result.models) ? result.models : [];
        if (isProbe) {
          if (!models.some(item => item.id === selected)) {
            clearDiscovery();
            discoveryMessage.textContent = "No live model to probe. Check live models first.";
          } else {
            const c = result.capabilities;
            const verdict = value => value === true ? "yes" : value === false ? "no" : "inconclusive";
            discoveryMessage.textContent = c
              ? `Upstream capability check for ${selected}: text ${verdict(c.text)}, tools ${verdict(c.tools)}, structured output ${verdict(c.structured_output)}, streaming ${verdict(c.streaming)}. This check does not change what the saved alias supports.`
              : "The model is listed, but the capability check did not finish. Try the probe again if needed.";
          }
          return;
        }
        if (!models.length) {
          discoveryMessage.textContent = result.healthy ? "The model list is reachable but has no selectable chat models."
            : openai() ? "OpenAI did not return a model list. Check your API key, network access, and project permissions."
              : "Could not check this server. Confirm the URL and that /health and /v1/models respond from the Router host.";
          return;
        }
        model.replaceChildren(placeholder("Choose a live model"));
        for (const entry of models) {
          const option = element("option", entry.context_limit ? `${entry.id} · ${number(entry.context_limit)} tokens` : entry.id);
          option.value = entry.id;
          if (entry.context_limit) option.dataset.context = entry.context_limit;
          model.append(option);
        }
        modelFields.hidden = false;
        if (models.length === 1) {
          model.value = models[0].id;
          model.dispatchEvent(new Event("change"));
        }
        discoveryMessage.textContent = models.length === 1
          ? `1 live model found. ${context.value ? "Confirm the settings before saving." : "Enter a context limit you have tested."}`
          : `${number(models.length)} live models found. Choose a model to continue.`;
      } catch (error) {
        discoveryMessage.textContent = error instanceof TypeError || error instanceof SyntaxError
          ? "Could not complete the model check. Try again." : error.message;
      } finally {
        url.disabled = false; provider.disabled = false; apiKey.disabled = !openai();
        phase = null; syncControls();
      }
    }

    async function mutate(method, endpoint) {
      const adding = method === "POST";
      const label = adding ? "save" : "removal";
      phase = "write"; syncControls();
      message.textContent = adding ? "Saving endpoint…" : "Removing endpoint…";
      let confirmed = false, refusal = "";
      try {
        const response = await request(method, endpoint);
        confirmed = response.status === (adding ? 201 : 204);
        if (!confirmed && response.status >= 400 && response.status < 500) {
          const body = await response.json().catch(() => ({}));
          refusal = typeof body.error === "string" ? body.error : `Endpoint ${label} was rejected. Check your session and settings.`;
        }
      } catch { /* Reconcile an unknown outcome by reading config, never by replaying. */ }
      if (adding && confirmed) {
        form.reset();
        provider.value = endpoint.provider;
        syncProvider();
        discoveryMessage.textContent = "";
      }
      const unconfirmed = `Could not confirm the ${label}.`;
      const review = "Select Refresh endpoints to check before making another change.";
      needsReview = !confirmed && !refusal;
      try {
        const result = await readConfig();
        const row = result.endpoints.find(item => item.alias === endpoint.alias);
        if (refusal) {
          message.textContent = refusal;
        } else if (confirmed) {
          message.textContent = `${endpoint.alias} ${adding ? "saved" : "removed"}. ${result.pending_restart === true ? restart : "Review the current saved configuration above."}`;
        } else {
          const observed = !result.can_save ? "The config is no longer managed."
            : row ? `The latest read shows ${endpoint.alias} is ${adding ? "listed" : "still saved"}.`
              : `The latest read does not list ${endpoint.alias}.`;
          message.textContent = `${unconfirmed} ${observed} ${review}`;
        }
      } catch {
        snapshot = null;
        activation.textContent = "Saved configuration unavailable.";
        message.textContent = refusal || (confirmed
          ? `Endpoint ${adding ? "saved" : "removed"}, but the list could not refresh. Select Refresh endpoints before making another change.`
          : `Could not confirm the ${label}. Select Refresh endpoints to check before trying again.`);
      } finally {
        phase = null; syncControls();
        message.focus();
      }
    }

    form.addEventListener("submit", event => {
      event.preventDefault();
      if (submit.disabled || phase !== null || needsReview || !snapshot?.can_save || !form.reportValidity()) return;
      const endpoint = Object.fromEntries(new FormData(form));
      endpoint.context_limit = Number(endpoint.context_limit);
      endpoint.lanes = Number(endpoint.lanes);
      endpoint.base_url = endpoint.base_url.trim();
      if (openai()) endpoint.api_key = apiKey.value.trim();
      void mutate("POST", endpoint);
    });
    discover.addEventListener("click", () => void runDiscovery(false));
    probe.addEventListener("click", () => void runDiscovery(true));
    refresh.addEventListener("click", () => void reloadEndpoints());
    panel.hidden = false;
    navigation.find(link => link.hash === "#first-endpoint-heading").hidden = false;
    document.querySelector(".masthead .subtitle").textContent = "Operator dashboard · endpoint setup enabled";
    syncNavigation();
    syncProvider();
    void reloadEndpoints();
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
  refreshButton.addEventListener("click", () => void loadStatus());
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
  telemetryFilter.addEventListener("input", () => { if (payload) renderTelemetry(payload); });
  routingFilter.addEventListener("input", () => { if (payload) renderRoutingPolicies(payload); });
  newDraft.addEventListener("click", () => openRoutingDraft("", newDraft));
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
    void loadStatus(); window.setInterval(() => { if (!document.hidden) void loadStatus(true); }, 5000);
    if (document.body.hasAttribute("data-first-endpoint")) setupFirstEndpoint();
    window.addEventListener("pageshow", (event) => {
      if (event.persisted) window.location.reload();
    });
  }

})();
