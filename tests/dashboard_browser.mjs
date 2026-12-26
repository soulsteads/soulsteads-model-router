import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [base, operatorKey, clientKey] = process.argv.slice(2);
if (!base || !operatorKey || !clientKey) throw new Error("use dashboard_http.py --browser with synthetic keys");
const playwrightModule = process.env.SOULSTEADS_PLAYWRIGHT_MODULE;
const { chromium } = await import(playwrightModule ? pathToFileURL(playwrightModule).href : "playwright");
const chromiumPath = process.env.SOULSTEADS_CHROMIUM;
const profileRoot = await mkdtemp(path.join(process.env.TMPDIR || os.tmpdir(), "dashboard-chromium-"));
const seen = [];
let context;
try {
  context = await chromium.launchPersistentContext(profileRoot, { executablePath: chromiumPath, headless: true });
  const offline = await context.newPage();
  await offline.route(`${base}/assets/dashboard.js`, (route) => route.abort());
  await offline.goto(`${base}/dashboard`);
  assert.equal(await offline.locator("#operator-key").isDisabled(), true, "credential input must be inert without the script");
  assert.equal(await offline.locator("#operator-key").getAttribute("name"), null);
  assert.equal(await offline.locator("#connect-button").isDisabled(), true);
  await offline.close();

  // Use the real HTTP response for the integrated journey after the test host
  // has reloaded a policy. Synthetic status below exercises additional states.
  const live = await context.newPage({ viewport: { width: 1280, height: 800 } });
  const liveErrors = [];
  live.on("pageerror", (error) => liveErrors.push(error.message));
  await live.goto(`${base}/dashboard`);
  await live.getByRole("button", { name: "Connect", exact: true }).waitFor();
  const nav = live.getByRole("navigation", { name: "Dashboard sections" });
  assert.deepEqual((await nav.getByRole("link").allTextContents()).map((text) => text.trim()), [
    "Overview", "Routes", "Routing policies", "Model aliases", "Recent probes", "Request telemetry", "Policy & affinity",
  ]);
  assert.equal(await nav.locator('svg[aria-hidden="true"]').count(), 6);
  const navBounds = await nav.boundingBox();
  assert.ok(navBounds.x + navBounds.width < (await live.locator("main").boundingBox()).x);
  const overviewLink = nav.getByRole("link", { name: "Overview", exact: true });
  const aliasesLink = nav.getByRole("link", { name: "Model aliases", exact: true });
  assert.equal(await overviewLink.getAttribute("aria-current"), "location");
  await aliasesLink.press("Enter");
  await live.waitForFunction(() => document.querySelector("#operator-nav a[aria-current]")?.hash === "#alias-heading");
  await live.goBack();
  await live.waitForFunction(() => document.querySelector("#operator-nav a[aria-current]")?.hash === "#overview-heading");
  await live.locator("#operator-key").fill(operatorKey);
  await live.locator("#connect-button").click();
  await assertStatus(live, "Connected");
  const livePolicy = live.locator(".routing-policy").filter({has: live.getByRole("heading", {name: "smart-chat", exact: true})});
  await livePolicy.getByText("Detailed selection order", {exact: true}).click();
  const selectionMap = live.getByRole("list", { name: "Selection order for smart-chat" });
  const liveFlow = live.getByRole("region", { name: "Routing flow for smart-chat" });
  // Chromium includes the flow labels' CSS text-transform in innerText.
  assert.match(await liveFlow.innerText(), /Incoming request[\s\S]*smart-chat[\s\S]*Rule 1[\s\S]*large-tools[\s\S]*smart-large[\s\S]*local \(serving\)/i);
  assert.match(await liveFlow.innerText(), /Local decision model[\s\S]*Decision candidates[\s\S]*fixture-cloud/i);
  assert.match(await liveFlow.innerText(), /Unused default[\s\S]*Not a fallback after a judge failure/);
  assert.equal(await liveFlow.getByRole("button").count(), 0, "observational graph is read-only");
  assert.equal(await liveFlow.locator('[aria-current="step"]').count(), 0);

  assert.deepEqual(await selectionMap.getByRole("heading", { level: 4 }).allTextContents(), ["Ordered rules", "Local decision model", "Default target"]);
  assert.match(await selectionMap.innerText(), /A failed decision never uses the default/);
  assert.match(await selectionMap.innerText(), /Cloud candidates\s+fixture-cloud/);
  const rulesGrid = live.getByRole("table", { name: "Ordered rules for smart-chat" });
  assert.deepEqual(await rulesGrid.getByRole("columnheader").allTextContents(), ["Rule", "Match conditions", "Target"]);
  const firstRule = rulesGrid.getByRole("row", { name: /large-tools/ });
  assert.match(await firstRule.getByRole("cell", { name: /tools required/ }).innerText(), /class: test/);
  assert.match(await firstRule.getByRole("cell", { name: /smart-large/ }).innerText(), /local \(serving\) · qwen-fixture/);
  const [rulesBounds, judgeBounds] = await selectionMap.getByRole("listitem").evaluateAll((items) =>
    items.slice(0, 2).map((node) => ({ left: node.getBoundingClientRect().left, top: node.getBoundingClientRect().top })));
  assert.ok(judgeBounds.left > rulesBounds.left && judgeBounds.top === rulesBounds.top, "desktop decision path sits alongside the rules");
  assert.equal(await livePolicy.getByLabel(/Input size in bytes/).isVisible(), false);
  assert.equal(await selectionMap.locator('[aria-current="step"]').count(), 0, "closed preview does not imply a selected route");
  await livePolicy.getByText("Preview a request", { exact: true }).click();
  assert.match(await selectionMap.locator('[aria-current="step"]').innerText(), /small-simple/);
  await livePolicy.getByLabel(/Credential class for smart-chat simulation/).selectOption("test");
  await livePolicy.getByLabel(/Tools for smart-chat simulation/).check();
  assert.match(await selectionMap.locator('[aria-current="step"]').innerText(), /large-tools/);
  assert.match(await liveFlow.locator('[aria-current="step"]').innerText(), /large-tools/);
  await livePolicy.getByLabel(/Credential class for smart-chat simulation/).selectOption("");
  assert.equal(await selectionMap.locator('[aria-current="step"]').count(), 0, "an indeterminate text match must not highlight a path");
  assert.equal(await liveFlow.locator('[aria-current="step"]').count(), 0);
  assert.equal(await livePolicy.getByRole("table", { name: "Policy alias grants" }).isVisible(), false);
  assert.equal(await live.getByRole("button", { name: "New routing policy draft" }).isVisible(), false);
  const search = live.getByRole("searchbox", { name: "Search aliases" });
  await search.fill("UNASSIGNED");
  assert.match(await live.locator("#alias-catalog").innerText(), /unassigned-chat[\s\S]*Context limit\s+768[\s\S]*Fallback only/);
  assert.doesNotMatch(await live.locator("#alias-catalog").innerText(), /local-chat/);
  const directMapping = live.locator("#alias-catalog").getByRole("article").filter({ has: live.getByRole("heading", { name: "unassigned-chat", exact: true }) });
  assert.match(await directMapping.innerText(), /Upstream model\s+qwen-fixture[\s\S]*Physical endpoint\s+http:\/\/127\.0\.0\.1:\d+\/v1/);
  assert.equal(await directMapping.getByRole("link").count(), 0, "backend addresses are plain text, not navigation targets");
  await search.fill("QWEN-FIXTURE");
  assert.deepEqual((await live.locator("#alias-catalog h3").allTextContents()).sort(), ["local-chat", "smart-large", "smart-small", "unassigned-chat"]);
  await search.fill("UNASSIGNED");
  const inspectLive = live.getByRole("button", { name: "Inspect local route" });
  await inspectLive.focus();
  await live.keyboard.press("Enter");
  const liveDetails = live.locator("#route-detail-content");
  const liveHeading = liveDetails.getByRole("heading", { name: "local", exact: true });
  assert.equal(await liveHeading.evaluate((node) => {
    const rect = node.getBoundingClientRect();
    return node === document.activeElement && rect.top >= 0 && rect.bottom <= innerHeight;
  }), true, "Inspect both reveals the selected details and focuses the route heading");
  await live.keyboard.press("Tab");
  const backToRoute = live.getByRole("button", { name: "Back to selected route" });
  assert.equal(await backToRoute.evaluate((node) => node === document.activeElement), true);
  await live.keyboard.press("Enter");
  assert.equal(await inspectLive.evaluate((node) => node === document.activeElement), true,
    "The return action restores focus to the invoking route");
  assert.match(await liveDetails.innerText(), /0 active of 1 slots/);
  assert.match(await liveDetails.innerText(), /serving: success \(200\)/);
  assert.match(await liveDetails.innerText(), /Native backend telemetry[\s\S]*Partial[\s\S]*Backend slots\s+3[\s\S]*Running requests\s+1/);
  await live.locator("#refresh-button").click();
  await assertStatus(live, "Connected");
  assert.equal(await search.inputValue(), "UNASSIGNED");
  assert.match(await live.locator("#alias-catalog").innerText(), /unassigned-chat[\s\S]*768/);
  await search.fill("not-in-catalog");
  assert.match(await live.locator("#alias-catalog").innerText(), /No aliases match/);
  await live.locator("#signout-button").click();
  assert.equal(await search.inputValue(), "");
  assert.equal(await search.isDisabled(), true);
  assert.deepEqual(liveErrors, []);
  await live.close();

  const page = await context.newPage();
  const pageErrors = [];
  page.on("pageerror", (error) => pageErrors.push(error.message));
  page.on("request", (request) => seen.push({ url: new URL(request.url()), method: request.method() }));
  await page.setViewportSize({ width: 320, height: 800 });
  await page.goto(`${base}/dashboard`, { waitUntil: "networkidle" });
  const triageFixture = {
    routes: {
      "alpha-healthy": {
        base_url: "http://127.0.0.1:43901/proxy/v1", physical_route: "private-route-id",
        model: "healthy-model", enabled: true, state: "serving", model_present: true,
        active: 1, limit: 4, attempts_total: 17, attempts_5m: 3,
        traffic_percent_total: 50, traffic_percent_5m: 60,
        last_checked_age_seconds: 1, last_qualified_age_seconds: 2,
        last_probe: { stage: "serving", outcome: "success", http_status: 200, latency_ms: 14, age_seconds: 1 },
        last_failed_probe: { stage: "discovery", outcome: "http_error", http_status: 503, latency_ms: 40, age_seconds: 42 },
        server_metrics: { status: "partial", source: "llamacpp_slots", age_seconds: 5, slots_total: 4, requests_running: 1, private_metric_label: "private-backend-metric" },
        recent_request: { request_id: "0123456789abcdef0123456789abcdef", selected_alias: "private-receipt-alias" },
      },
      "beta-full": {
        base_url: "http://private-backend.invalid/v1", model: "full-model", enabled: true,
        state: "serving", model_present: true, active: 2, limit: 2,
        server_metrics: { status: "stale", source: "llamacpp_slots", age_seconds: 999, slots_total: 12, requests_running: 2 },
      },
      "gamma-degraded": {
        base_url: "http://private-backend.invalid/v1", model: "degraded-model", enabled: true,
        state: "unreachable", model_present: false, active: 0, limit: 2,
        last_probe: { stage: "readiness", outcome: "http_error", http_status: 503, latency_ms: 8, age_seconds: 5 },
      },
      "delta-disabled": {
        base_url: "http://private-backend.invalid/v1", model: "disabled-model", enabled: false,
        state: "unknown", model_present: false, active: 0, limit: 2,
      },
      "epsilon-unknown": {
        base_url: "http://private-backend.invalid/v1", model: "unknown-model", enabled: true,
        state: "serving", model_present: true, active: null, limit: 2,
        last_probe: { stage: "fixture-internal-label", outcome: "fixture-internal-label", latency_ms: 8, age_seconds: 5 },
      },
      "zeta-unobserved": {
        base_url: (() => {
          const url = new URL("http://127.0.0.1/v1");
          url.username = "fixture-user";
          url.password = "fixture-hidden-value";
          return url.href;
        })(), physical_route: "missing-physical", model: "unobserved-model", enabled: true, state: "unknown", model_present: false, active: 0, limit: 2,
      },
      "private-route-id": {
        base_url: "http://100.64.1.2:43902/fixture-physical/v1", model: "healthy-model", enabled: true,
        state: "serving", model_present: true, active: 0, limit: 2,
      },
    },
    alias_catalog: {
      "fixture-catalog-alias": { endpoint: "chat", context_limit: 4096, routes: [
        { name: "alpha-healthy", priority: 1, fallback_only: false, enabled: true },
        { name: "beta-full", priority: 2, fallback_only: true, enabled: true },
        { name: "gamma-degraded", priority: 3, fallback_only: false, enabled: false },
      ] },
      "unresolved-alias": { endpoint: "chat", context_limit: 1024, routes: [
        { name: "zeta-unobserved", priority: 1, fallback_only: false, enabled: true },
      ] },
    },
    credentials: { "private-operator-name": { class: "private-class", operator: true, aliases: { "private-alias": [] } } },
    routing_policies: {
      "fixture-routing-alias": {
        projection: {
          mode: "active",
          version: "fixture-1",
          rules: [
            { id: "route-large", target: "target-large", when: { user_text: null, credential_classes: ["fixture-class"], endpoints: [], stream: null, tools: true, image: null, min_input_bytes: null, max_input_bytes: null } },
            { id: "route-small", target: "target-small", when: { user_text: null, credential_classes: [], endpoints: [], stream: false, tools: false, image: null, min_input_bytes: null, max_input_bytes: null } },
            { id: "literal-class", target: "target-large", when: { credential_classes: ["__none__"], stream: true } },
          ],
          decision_model: "target-judge",
          decision_targets: ["target-large", "target-small", "target-openai", "target-mixed"],
          decision_timeout_seconds: 10,
          decision_prompt_sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
          default_target: null,
        },
        policy_sha256: "fixture-policy-sha",
        targets: {
          "target-large": { kind: "local", endpoints: ["chat"], routes: ["alpha-healthy"] },
          "target-small": { kind: "local", endpoints: ["chat"], routes: ["beta-full"] },
          "target-judge": { kind: "local", endpoints: ["chat"], routes: ["gamma-degraded"] },
          "target-openai": { kind: "cloud", endpoints: ["chat"], routes: ["beta-full"] },
          "target-mixed": { kind: "mixed", endpoints: ["chat"], routes: ["alpha-healthy", "beta-full"] },
        },
        credential_grants: { "fixture-credential": ["fixture-routing-alias", "target-large"], "other-credential": [] },
        credential_classes: ["fixture-class", "__none__"],
      },
    },
    audit: { policy_generation: 9, policy_sha256: "private-policy-digest", routing_policies: {} },
    leases: [], lease_ttl_seconds: 60, traffic_window_seconds: 300,
    requests_total: 100, rejects_total: 2, upstream_errors_total: 1,
  };
  const activeRouting = triageFixture.routing_policies["fixture-routing-alias"];
  activeRouting.projection.rules.unshift({ id: "text-first", target: "target-large", when: { image: true, user_text: { keyword_count: 1, has_regex: false } } });
  triageFixture.routing_policies["fixture-shadow"] = {
    ...activeRouting,
    projection: { ...activeRouting.projection, mode: "shadow", default_target: "target-small" },
  };
  await page.route(`${base}/status`, async (route) => {
    if (route.request().headers().authorization !== `Bearer ${operatorKey}`) return route.continue();
    await route.fulfill({ json: triageFixture, headers: { "cache-control": "no-store" } });
  });
  const icon = page.locator('link[rel="icon"]');
  assert.equal(await icon.getAttribute("href"), "/favicon.png");
  assert.equal(await icon.evaluate(async (link) => {
    const image = new Image();
    image.src = link.href;
    await image.decode();
    return image.naturalWidth === 96 && image.naturalHeight === 96;
  }), true, "the canonical product tile must decode");
  assert.equal(await page.locator(".sidebar-brand img").getAttribute("src"), "/favicon.png");
  assert(!seen.some(({ url }) => url.pathname === "/status"), "dashboard requested status before form submission");
  assert.equal(await page.locator("#operator-key").getAttribute("type"), "password");
  assert.equal(await page.locator("#connect-button").isEnabled(), true);

  await page.locator("#operator-key").fill(operatorKey);
  await page.locator("#connect-button").click();
  await assertStatus(page, "Connected");
  assert.match(await page.locator("#route-result-count").innerText(), /7 routes/);
  assert.match(await page.locator("#summary").innerText(), /Eligible now/);
  assert.match(await page.locator("#alias-catalog").innerText(), /fixture-catalog-alias[\s\S]*Context limit[\s\S]*4,096[\s\S]*beta-full[\s\S]*Fallback only/);
  assert.doesNotMatch(await page.locator("#alias-catalog").innerText(), /private-alias|private-operator-name/);
  const aliasCatalog = page.locator("#alias-catalog");
  const mapSearch = page.getByRole("searchbox", { name: "Search aliases" });
  await mapSearch.fill("43902");
  assert.deepEqual(await aliasCatalog.getByRole("heading", { level: 3 }).allTextContents(), ["fixture-catalog-alias"]);
  const proxyMapping = aliasCatalog.getByRole("listitem").filter({ hasText: "alpha-healthy" });
  assert.match(await proxyMapping.innerText(), /Upstream model\s+healthy-model[\s\S]*Proxy endpoint\s+http:\/\/127\.0\.0\.1:43901\/proxy\/v1[\s\S]*Physical route\s+private-route-id[\s\S]*Physical endpoint\s+http:\/\/100\.64\.1\.2:43902\/fixture-physical\/v1/);
  const disabledMapping = aliasCatalog.getByRole("listitem").filter({ hasText: "gamma-degraded" });
  assert.match(await disabledMapping.innerText(), /Disabled for alias[\s\S]*degraded-model/);
  await mapSearch.fill("missing-physical");
  assert.deepEqual(await aliasCatalog.getByRole("heading", { level: 3 }).allTextContents(), ["unresolved-alias"]);
  assert.match(await aliasCatalog.innerText(), /Proxy endpoint\s+Unavailable[\s\S]*Physical route\s+missing-physical[\s\S]*Physical endpoint\s+Unavailable/);
  assert.doesNotMatch(await aliasCatalog.innerText(), /fixture-hidden-value/);
  await mapSearch.clear();
  for (const disclosure of await page.getByText("Detailed selection order", {exact: true}).all()) await disclosure.click();
  const routingText = await page.locator("#routing-policies").innerText();
  assert.match(routingText, /fixture-routing-alias[\s\S]*active mode[\s\S]*version fixture-1/i);
  assert.match(routingText, /#2\s+route-large[\s\S]*class: fixture-class[\s\S]*tools required[\s\S]*target-large/);
  assert.match(routingText, /#3\s+route-small[\s\S]*no streaming[\s\S]*no tools[\s\S]*target-small/);
  assert.match(routingText, /decision model[\s\S]*target-judge[\s\S]*gamma-degraded \(unreachable\)/i);
  assert.match(routingText, /alpha-healthy \(serving\) · healthy-model/);
  const managedLanes = page.getByRole("list", { name: "Selection order for fixture-routing-alias" });
  assert.match(await managedLanes.innerText(), /Cloud candidates\s+target-openai\s+Cloud · OpenAI/);
  assert.match(await managedLanes.innerText(), /Mixed candidates\s+target-mixed\s+Mixed · local and cloud/);
  assert.doesNotMatch(routingText, /Reachable endpoints|no reachable enabled endpoints/i);
  assert.doesNotMatch(routingText, /fixture-credential|other-credential|fixture-policy-sha/);
  assert.doesNotMatch(routingText, /0123456789abcdef0123456789abcdef/);
  const shadowFlow = page.getByRole("region", { name: "Routing flow for fixture-shadow" });
  assert.match(await shadowFlow.innerText(), /Shadow baseline[\s\S]*All requests use this target[\s\S]*Advisory rule 1[\s\S]*Never changes serving target/i);
  const stackedPath = shadowFlow.locator(".flow-path").first();
  const [firstTop, lastTop] = await stackedPath.locator(".flow-condition, .flow-destination").evaluateAll(nodes => nodes.map(node => node.getBoundingClientRect().top));
  assert.ok(firstTop < lastTop, "flow branches stack at phone width");
  const shadowMap = page.getByRole("list", { name: "Selection order for fixture-shadow" });
  assert.deepEqual(await shadowMap.getByRole("heading", { level: 4 }).allTextContents(), ["Default target", "Ordered rules", "Local decision model"]);
  assert.match(await shadowMap.innerText(), /Never invoked in shadow mode/);
  const routingSearch = page.getByRole("searchbox", { name: "Search policies" });
  await routingSearch.fill("route-large");
  assert.match(await page.locator("#routing-policies").innerText(), /fixture-routing-alias/);
  await routingSearch.fill("not-a-routing-fixture");
  assert.match(await page.locator("#routing-policies").innerText(), /No routing policies match/i);
  await routingSearch.fill("");
  assert.match(await page.locator("#routing-policies").innerText(), /fixture-routing-alias/);
  const activeCard = page.locator(".routing-policy").filter({ has: page.getByRole("heading", { name: /fixture-routing-alias/ }) });
  const smallRules = activeCard.getByRole("table", { name: "Ordered rules for fixture-routing-alias" });
  const smallFirstRule = smallRules.getByRole("row", { name: /route-large/ });
  const [ruleTop, conditionTop, targetTop] = await smallFirstRule.getByRole("cell").evaluateAll((cells) => cells.map((node) => node.getBoundingClientRect().top));
  assert.ok(ruleTop < conditionTop && conditionTop < targetTop, "narrow rule rows stack without horizontal scrolling");
  await activeCard.getByText("Access & policy details", { exact: true }).click();
  const grants = activeCard.getByRole("table", { name: "Policy alias grants" });
  assert.equal(await grants.getByRole("row", { name: /^fixture-credential / }).getByRole("cell", { name: /^granted$/i }).count(), 1);
  assert.equal(await grants.getByRole("row", { name: /^other-credential / }).getByRole("cell", { name: /^not granted$/i }).count(), 1);
  assert.match(await activeCard.innerText(), /fixture-policy-sha/);
  const previewToggle = activeCard.locator("summary").filter({ hasText: "Preview a request" });
  await previewToggle.press("Enter");
  const sim = page.locator(".routing-sim-result").first();
  assert.match(await sim.innerText(), /Rule route-small matches → target-small/);
  assert.match(await activeCard.innerText(), /Request size \(bytes\)/);
  const previewClass = page.getByLabel(/Credential class for fixture-routing-alias simulation/i);
  const previewStream = page.getByLabel(/Streaming for fixture-routing-alias simulation/i);
  await previewStream.check();
  assert.match(await sim.innerText(), /No rule matched\.[\s\S]*decision model target-judge/, "no credential selection is not a real class");
  await previewClass.selectOption("__none__");
  assert.match(await sim.innerText(), /Rule literal-class matches → target-large/);
  await previewStream.uncheck();
  await page.getByLabel(/Credential class for fixture-routing-alias simulation/i).selectOption("fixture-class");
  await page.getByLabel(/Tools for fixture-routing-alias simulation/i).check();
  assert.match(await sim.innerText(), /Rule route-large matches → target-large/);
  assert.match(await sim.innerText(), /alpha-healthy: serving/);
  await page.getByLabel(/Tools for fixture-routing-alias simulation/i).uncheck();
  await page.getByLabel(/Streaming for fixture-routing-alias simulation/i).check();
  assert.match(await sim.innerText(), /No rule matched\.[\s\S]*decision model target-judge/);
  assert.match(await sim.innerText(), /gamma-degraded: unreachable/);
  await page.getByLabel(/Streaming for fixture-routing-alias simulation/i).uncheck();
  assert.match(await sim.innerText(), /Rule route-small matches → target-small/);
  assert.match(await sim.innerText(), /beta-full: serving/);
  await page.getByLabel(/Image for fixture-routing-alias simulation/i).check();
  assert.match(await sim.innerText(), /Indeterminate.*text-first.*target-large/);
  assert.doesNotMatch(await sim.innerText(), /matches →|alpha-healthy|beta-full|decision model/);
  const activePreview = activeCard.locator(".routing-sim");
  await activePreview.getByLabel(/^Credential class/).selectOption("fixture-class");
  await activePreview.getByLabel(/^Endpoint/).selectOption("responses");
  await activePreview.getByLabel(/^Input size/).fill("3072");
  const toggles = activePreview.getByRole("checkbox");
  assert.equal(await toggles.count(), 3);
  for (const toggle of await toggles.all()) await toggle.check();
  const readPreview = () => activePreview.locator("select, input").evaluateAll((nodes) =>
    nodes.map((node) => node.type === "checkbox" ? node.checked : node.value));
  const expectedPreview = ["fixture-class", "responses", "3072", true, true, true];
  assert.deepEqual(await readPreview(), expectedPreview);
  const verdict = await sim.innerText();
  await routingSearch.fill("fixture-routing-alia");
  assert.deepEqual(await readPreview(), expectedPreview, "matching policy search must preserve the preview inputs");
  assert.equal(await sim.innerText(), verdict, "search must recompute the same verdict");
  await routingSearch.fill("not-a-routing-fixture");
  assert.equal(await activePreview.count(), 0);
  await routingSearch.fill("fixture-routing-alias");
  assert.deepEqual(await readPreview(), expectedPreview, "temporarily hidden policies keep their previews");

  await page.locator("#refresh-button").click();
  await assertStatus(page, "Connected");
  assert.equal(await sim.isVisible(), true, "an open preview stays open on refresh");
  assert.equal(await grants.isVisible(), true, "open details stay open on refresh");
  assert.deepEqual(await readPreview(), expectedPreview, "refresh must preserve the preview inputs");
  assert.equal(await sim.innerText(), verdict, "refresh must recompute the same verdict on unchanged data");
  const originalProjection = activeRouting.projection;
  activeRouting.projection = { ...originalProjection, mode: "shadow", default_target: "target-small" };
  await page.locator("#refresh-button").click();
  await assertStatus(page, "Connected");
  assert.deepEqual(await readPreview(), expectedPreview, "policy changes must preserve compatible inputs");
  assert.match(await sim.innerText(), /Configured shadow default: target-small/, "refresh must use the updated policy");
  activeRouting.projection = originalProjection;
  await routingSearch.fill("");
  const shadowCard = page.locator(".routing-policy").filter({ has: page.getByRole("heading", { name: /fixture-shadow/ }) });
  await shadowCard.getByText("Preview a request", { exact: true }).click();
  const shadow = page.locator(".routing-sim-result").last();
  await page.getByLabel(/Credential class for fixture-shadow simulation/i).selectOption("fixture-class");
  await page.getByLabel(/Tools for fixture-shadow simulation/i).check();
  assert.match(await shadow.innerText(), /Configured shadow default: target-small[\s\S]*Advisory match: route-large → target-large/);
  assert.doesNotMatch(await shadow.innerText(), /alpha-healthy|decision model/);
  await page.getByLabel(/Image for fixture-shadow simulation/i).check();
  assert.match(await shadow.innerText(), /Configured shadow default: target-small[\s\S]*Advisory match indeterminate: text-first → target-large/);
  assert.match(await shadowMap.locator('[aria-current="step"]').innerText(), /Default target[\s\S]*target-small/);
  assert.match(await shadowFlow.locator('[aria-current="step"]').innerText(), /Shadow baseline[\s\S]*target-small/);
  assert.equal(await page.locator("#route-result-count").getAttribute("aria-live"), "polite");
  assert.equal(await page.getByLabel("Eligibility").getAttribute("id"), "route-eligibility-filter");
  await page.locator("#route-filter").focus();
  await page.keyboard.press("Tab");
  assert.equal(await page.locator("#route-eligibility-filter").evaluate((node) => document.activeElement === node && node.matches(":focus-visible") && getComputedStyle(node).outlineWidth === "3px"), true, "keyboard filter focus must be visible");
  assert.match(await page.locator("#routes").innerText(), /alpha-healthy/);
  assert.match(await page.locator("#routes").innerText(), /Attempts, lifetime/);
  await page.locator("#route-eligibility-filter").selectOption("eligible");
  assert.match(await page.locator("#routes").innerText(), /alpha-healthy/);
  assert.doesNotMatch(await page.locator("#routes").innerText(), /beta-full|gamma-degraded|delta-disabled/);
  await page.locator("#route-eligibility-filter").selectOption("full");
  assert.match(await page.locator("#routes").innerText(), /beta-full/);
  assert.doesNotMatch(await page.locator("#routes").innerText(), /alpha-healthy/);
  await page.locator("#route-eligibility-filter").selectOption("unavailable");
  assert.match(await page.locator("#routes").innerText(), /gamma-degraded/);
  await page.locator("#route-eligibility-filter").selectOption("disabled");
  assert.match(await page.locator("#routes").innerText(), /delta-disabled/);
  await page.locator("#route-eligibility-filter").selectOption("unknown");
  assert.match(await page.locator("#routes").innerText(), /epsilon-unknown/);
  assert.match(await page.locator("#routes").innerText(), /zeta-unobserved/);
  await page.locator("#route-eligibility-filter").selectOption("all");
  await page.locator("#route-filter").fill("full-model");
  assert.match(await page.locator("#routes").innerText(), /beta-full/);
  assert.doesNotMatch(await page.locator("#routes").innerText(), /alpha-healthy|gamma-degraded/);
  await page.locator("#route-filter").clear();
  await page.getByRole("button", { name: "Inspect alpha-healthy route" }).click();
  const details = await page.locator("#route-detail").innerText();
  assert.match(details, /1 active of 4 slots/);
  assert.match(details, /serving: success/);
  assert.match(details, /Last failed probe/);
  assert.match(details, /Native backend telemetry[\s\S]*Partial[\s\S]*Backend slots[\s\S]*4[\s\S]*Running requests[\s\S]*1/);
  assert.match(details, /Upstream model\s+healthy-model[\s\S]*Proxy endpoint\s+http:\/\/127\.0\.0\.1:43901\/proxy\/v1[\s\S]*Physical route\s+private-route-id[\s\S]*Physical endpoint\s+http:\/\/100\.64\.1\.2:43902\/fixture-physical\/v1/);
  await page.getByRole("button", { name: "Inspect beta-full route" }).click();
  assert.match(await page.locator("#route-detail").innerText(), /Native backend telemetry[\s\S]*Stale/);
  assert.doesNotMatch(await page.locator("#route-detail").innerText(), /Backend slots\s+12/);
  const diagnosticsPromise = page.waitForEvent("download");
  await page.locator("#download-diagnostics").click();
  const diagnosticsDownload = await diagnosticsPromise;
  assert.equal(diagnosticsDownload.suggestedFilename(), "model-router-safe-diagnostics.json");
  const diagnosticsText = await readFile(await diagnosticsDownload.path(), "utf8");
  const diagnostics = JSON.parse(diagnosticsText);
  assert.equal(diagnostics.routes.length, 7);
  assert.deepEqual(Object.keys(diagnostics).sort(), ["generated_at", "routes", "schema_version", "scope"]);
  assert.deepEqual(Object.keys(diagnostics.routes[0]).sort(), ["capacity", "eligibility", "health", "id", "model_present", "probes"]);
  assert.deepEqual(Object.keys(diagnostics.routes[0].capacity).sort(), ["active", "available", "limit"]);
  assert.deepEqual(Object.keys(diagnostics.routes[0].probes).sort(), ["last_failed", "latest"]);
  assert.deepEqual(diagnostics.routes.map((route) => route.id).sort(), ["Route 1", "Route 2", "Route 3", "Route 4", "Route 5", "Route 6", "Route 7"]);
  const unknown = diagnostics.routes.find((route) => route.eligibility === "unknown" && route.probes.latest);
  assert.equal(unknown.probes.latest.stage, null, "export must omit unrecognized diagnostic labels");
  assert.equal(unknown.probes.latest.outcome, null);
  assert.match(JSON.stringify(diagnostics), /eligible/);
  for (const privateValue of ["alpha-healthy", "healthy-model", "private-backend", "private-route-id", "43901", "43902", "fixture-hidden-value", "private-backend-metric", "private-operator-name", "private-alias", "private-policy-digest", "fixture-catalog-alias", "recent_request", "0123456789abcdef0123456789abcdef", "private-receipt-alias", operatorKey]) {
    assert.equal(diagnosticsText.includes(privateValue), false, `safe diagnostics leaked ${privateValue}`);
  }
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, "mobile page overflows");
  await page.locator("#route-eligibility-filter").selectOption("all");
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, "mobile page overflows");
  await page.locator("#route-filter").fill("no-matching-fixture");
  assert.match(await page.locator("#routes").innerText(), /No routes match/);
  await page.locator("#route-filter").clear();
  assert.match(await page.locator("#routes").innerText(), /alpha-healthy/);
  assert.equal(await page.locator("#operator-key").inputValue(), "");
  assert.equal(await page.evaluate(() => localStorage.length + sessionStorage.length), 0);
  assert.equal(await page.evaluate((key) => document.documentElement.textContent.includes(key), operatorKey), false);

  await page.locator("#operator-key").fill(clientKey);
  await page.locator("#connect-button").click();
  await page.waitForFunction(() => document.querySelector("#notice")?.textContent?.includes("authentication failed"));
  assert.match(await page.locator("#routes").innerText(), /No route data loaded/);
  assert.equal(await page.locator("#signout-button").isDisabled(), true);

  await page.locator("#operator-key").fill(operatorKey);
  await page.locator("#connect-button").click();
  await assertStatus(page, "Connected");
  assert.deepEqual(await readPreview(), ["", "chat", "1024", false, false, false], "sign-out must clear preview state");
  await page.route(`${base}/status`, (route) => route.fulfill({ status: 503, body: "temporary failure" }), { times: 1 });
  await page.locator("#refresh-button").click();
  await page.waitForFunction(() => document.querySelector("#routes")?.textContent?.includes("No route data loaded"));
  assert.equal(await page.locator("#download-diagnostics").isDisabled(), true);
  assert.equal(await page.locator("#signout-button").isDisabled(), true);
  assert.equal(await page.locator("#operator-key").inputValue(), "");
  assert.match(await page.locator("#notice").innerText(), /Status request failed/);

  await page.locator("#operator-key").fill(operatorKey);
  await page.locator("#connect-button").click();
  await assertStatus(page, "Connected");
  let releaseRefresh;
  const holdRefresh = new Promise((resolve) => { releaseRefresh = resolve; });
  let markRefreshStarted;
  const refreshStarted = new Promise((resolve) => { markRefreshStarted = resolve; });
  await page.route(`${base}/status`, async (route) => {
    markRefreshStarted();
    await holdRefresh;
    await route.continue().catch(() => {});
  });
  await page.locator("#refresh-button").click();
  await refreshStarted;
  await page.locator("#signout-button").click();
  releaseRefresh();
  await page.unrouteAll({ behavior: "wait" });
  assert.match(await page.locator("#notice").innerText(), /Signed out/);
  assert.match(await page.locator("#routes").innerText(), /No route data loaded/);
  assert.match(await page.locator("#alias-catalog").innerText(), /No alias data loaded/);
  assert.equal(await page.locator("#refresh-button").isDisabled(), true);
  assert.equal(await page.evaluate((key) => document.documentElement.textContent.includes(key), operatorKey), false);
  assert(seen.every(({ url, method }) => url.origin === base && !url.search && method === "GET"));
  assert.deepEqual(pageErrors, []);
} finally {
  await context?.close();
  await rm(profileRoot, { recursive: true, force: true });
}

async function assertStatus(page, text) {
  await page.waitForFunction((expected) => document.querySelector("#connection-state")?.textContent === expected, text);
}
