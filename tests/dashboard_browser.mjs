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
    "Overview", "Routes", "Routing policies", "Model aliases", "Recent probes", "Policy & affinity",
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
  const liveMap = live.getByRole("group", { name: "Route map for smart-chat" });
  assert.equal(await liveMap.count(), 1, "each configured policy needs a branch map");
  assert.match(await liveMap.innerText(), /large-tools[\s\S]*Local[\s\S]*local \(serving\)/i);
  assert.match(await liveMap.innerText(), /No match[\s\S]*decision model[\s\S]*local-chat[\s\S]*smart-large[\s\S]*smart-small/i);
  await live.getByLabel(/Credential class for smart-chat simulation/i).selectOption("test");
  await live.getByLabel(/Tools for smart-chat simulation/i).check();
  assert.match(await liveMap.locator('[aria-current="step"]').innerText(), /large-tools/);
  const draft = live.locator("#policy-builder");
  assert.equal(await draft.count(), 1, "operator can draft a policy in the browser");
  const edits = [];
  const track = request => edits.push(request.method());
  live.on("request", track);
  await draft.locator("summary").first().click();
  const field = name => draft.getByLabel(name, { exact: true });
  const pick = name => draft.getByRole("combobox", { name, exact: true });
  const action = name => draft.getByRole("button", { name, exact: true });
  const yaml = field("Policy YAML");
  await field("Virtual alias").fill("smart-chat");
  await pick("Default target").selectOption("smart-small");
  assert.match(await draft.innerText(), /already in use/);
  assert.equal(await yaml.inputValue(), "");
  await field("Virtual alias").fill("my-router");
  assert.match(await yaml.inputValue(), /default_target: "smart-small"/);
  assert.doesNotMatch(await yaml.inputValue(), /decision_/);
  await action("Add rule").click();
  const first = draft.getByRole("group", { name: "Rule 1", exact: true });
  await first.getByLabel("Rule ID").fill("use-tools");
  await first.getByLabel("Target").selectOption("smart-large");
  assert.equal(await yaml.inputValue(), "", "an empty predicate cannot catch all requests");
  await first.getByLabel("Tools").selectOption("true");
  await action("Add rule").click();
  const second = draft.getByRole("group", { name: "Rule 2", exact: true });
  await second.getByLabel("Rule ID").fill("small");
  await second.getByLabel("Target").selectOption("smart-small");
  await second.getByLabel("Max bytes").fill("1024");
  await second.getByRole("button", { name: "Move up" }).click();
  const draftMap = draft.getByRole("group", { name: "Route map for my-router" });
  assert.match(await draftMap.innerText(), /#1 small[\s\S]*#2 use-tools/);
  assert.match(await yaml.inputValue(), /small[\s\S]*use-tools/);
  await first.getByRole("button", { name: "Remove" }).click();
  assert.doesNotMatch(await yaml.inputValue(), /max_input_bytes/);
  await pick("Unmatched requests").selectOption("judge");
  assert.equal(await yaml.inputValue(), "");
  assert.doesNotMatch(await pick("Decision model").innerText(), /cloud-chat|smart-chat/);
  await pick("Decision model").selectOption("local-chat");
  await field("Local · smart-small").check();
  await field("Cloud · copilot · cloud-chat").check();
  await field("Timeout (seconds)").fill("31");
  assert.equal(await yaml.inputValue(), "");
  await field("Timeout (seconds)").fill("7");
  await field("Decision guidance").fill('Keep simple work local.\nUse "cloud-chat" for complex reasoning.');
  const output = await yaml.inputValue();
  assert.match(output, /decision_model: "local-chat"/);
  assert.match(output, /decision_timeout_seconds: 7/);
  assert.match(output, /decision_targets: .*cloud-chat/);
  assert.doesNotMatch(output, /default_target|cloud_allowed|allowed_routes/);
  assert.match(await draftMap.innerText(), /Cloud · copilot/i);
  assert.match(await draft.innerText(), /cloud_allowed/);
  await draft.getByLabel(/Tools for draft simulation/i).check();
  assert.match(await draftMap.locator('[aria-current="step"]').innerText(), /use-tools/);
  await draft.getByLabel(/Tools for draft simulation/i).uncheck();
  assert.match(await draftMap.locator('[aria-current="step"]').innerText(), /decision model/i);
  await pick("Mode").selectOption("shadow");
  assert.match(await yaml.inputValue(), /default_target: "smart-small"/);
  assert.doesNotMatch(await yaml.inputValue(), /decision_/);
  await pick("Mode").selectOption("active");
  await pick("Unmatched requests").selectOption("reject");
  assert.match(await draftMap.innerText(), /No match · Reject/);
  assert.doesNotMatch(await yaml.inputValue(), /default_target|decision_/);
  await pick("Unmatched requests").selectOption("judge");
  assert.equal(await yaml.inputValue(), output);
  const downloaded = live.waitForEvent("download");
  await action("Download YAML").click();
  const file = await downloaded;
  await file.saveAs("draft.yaml");
  assert.equal(await readFile("draft.yaml", "utf8"), output);
  assert.deepEqual(edits, [], "drafts, scenarios and downloads stay in the browser");
  live.off("request", track);
  await live.setViewportSize({ width: 320, height: 800 });
  assert.ok(await draft.evaluate(node => node.scrollWidth <= node.clientWidth + 1 && node.getBoundingClientRect().right <= innerWidth));
  await live.setViewportSize({ width: 1280, height: 800 });
  const search = live.getByRole("searchbox", { name: "Search aliases" });
  await search.fill("UNASSIGNED");
  assert.match(await live.locator("#alias-catalog").innerText(), /unassigned-chat[\s\S]*Context limit\s+768[\s\S]*Fallback only/);
  assert.doesNotMatch(await live.locator("#alias-catalog").innerText(), /local-chat/);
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
  assert.equal(await yaml.inputValue(), output, "refresh retains the draft");
  // A familiar name must not silently switch an existing selection to cloud.
  await live.route(`${base}/status`, async route => {
    const response = await route.fetch();
    const body = await response.json();
    body.routing_targets["smart-small"] = "codex";
    await route.fulfill({ response, json: body });
  });
  await live.locator("#refresh-button").click();
  await assertStatus(live, "Connected");
  assert.equal(await yaml.inputValue(), "", "provider drift invalidates export");
  assert.equal(await action("Download YAML").isDisabled(), true);
  assert.equal(await field("Virtual alias").inputValue(), "my-router");
  assert.match(await draft.innerText(), /smart-small: local → codex/);
  await action("Confirm updated providers").click();
  assert.match(await draftMap.innerText(), /Cloud · codex/i);
  assert.equal(await yaml.inputValue(), output);
  assert.equal(await search.inputValue(), "UNASSIGNED");
  assert.match(await live.locator("#alias-catalog").innerText(), /unassigned-chat[\s\S]*768/);
  await search.fill("not-in-catalog");
  assert.match(await live.locator("#alias-catalog").innerText(), /No aliases match/);
  await live.locator("#signout-button").click();
  assert.equal(await search.inputValue(), "");
  assert.equal(await search.isDisabled(), true);
  assert.equal(await yaml.count(), 0, "sign-out clears the draft");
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
        base_url: "http://private-backend.invalid/v1", physical_route: "private-route-id",
        model: "healthy-model", enabled: true, state: "serving", model_present: true,
        active: 1, limit: 4, attempts_total: 17, attempts_5m: 3,
        traffic_percent_total: 50, traffic_percent_5m: 60,
        last_checked_age_seconds: 1, last_qualified_age_seconds: 2,
        last_probe: { stage: "serving", outcome: "success", http_status: 200, latency_ms: 14, age_seconds: 1 },
        last_failed_probe: { stage: "discovery", outcome: "http_error", http_status: 503, latency_ms: 40, age_seconds: 42 },
        server_metrics: { status: "partial", source: "llamacpp_slots", age_seconds: 5, slots_total: 4, requests_running: 1, private_metric_label: "private-backend-metric" },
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
        model: "unobserved-model", enabled: true, state: "unknown", model_present: false, active: 0, limit: 2,
      },
    },
    alias_catalog: {
      "fixture-catalog-alias": { endpoint: "chat", context_limit: 4096, routes: [
        { name: "alpha-healthy", priority: 1, fallback_only: false, enabled: true },
        { name: "beta-full", priority: 2, fallback_only: true, enabled: true },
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
          ],
          decision_model: "target-judge",
          decision_targets: ["target-large", "target-small"],
          decision_timeout_seconds: 10,
          decision_prompt_sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
          default_target: null,
        },
        policy_sha256: "fixture-policy-sha",
        targets: {
          "target-large": { kind: "local", endpoints: ["chat"], routes: ["alpha-healthy"] },
          "target-small": { kind: "local", endpoints: ["chat"], routes: ["beta-full"] },
          "target-judge": { kind: "local", endpoints: ["chat"], routes: ["gamma-degraded"] },
        },
        credential_grants: { "fixture-credential": ["fixture-routing-alias", "target-large"], "other-credential": [] },
        credential_classes: ["fixture-class"],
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
  assert.match(await page.locator("#route-result-count").innerText(), /6 routes/);
  assert.match(await page.locator("#summary").innerText(), /Eligible now/);
  assert.match(await page.locator("#alias-catalog").innerText(), /fixture-catalog-alias[\s\S]*Context limit[\s\S]*4,096[\s\S]*beta-full[\s\S]*Fallback only/);
  assert.doesNotMatch(await page.locator("#alias-catalog").innerText(), /private-alias|private-operator-name/);
  const routingText = await page.locator("#routing-policies").innerText();
  assert.match(routingText, /fixture-routing-alias[\s\S]*active mode[\s\S]*version fixture-1/i);
  assert.match(routingText, /#2 route-large → target-large[\s\S]*class: fixture-class[\s\S]*tools required/);
  assert.match(routingText, /#3 route-small → target-small[\s\S]*no streaming[\s\S]*no tools/);
  assert.match(routingText, /decision model[\s\S]*target-judge[\s\S]*gamma-degraded \(unreachable\)/i);
  assert.match(routingText, /routes: alpha-healthy \(serving\)/);
  assert.match(routingText, /fixture-credential[\s\S]*granted/);
  assert.doesNotMatch(routingText, /Reachable endpoints|no reachable enabled endpoints/i);
  assert.match(routingText, /other-credential[\s\S]*not granted/);
  assert.doesNotMatch(routingText, /0123456789abcdef0123456789abcdef/);
  const routingSearch = page.getByRole("searchbox", { name: "Search policies" });
  await routingSearch.fill("route-large");
  assert.match(await page.locator("#routing-policies").innerText(), /fixture-routing-alias/);
  await routingSearch.fill("not-a-routing-fixture");
  assert.match(await page.locator("#routing-policies").innerText(), /No routing policies match/i);
  await routingSearch.fill("");
  assert.match(await page.locator("#routing-policies").innerText(), /fixture-routing-alias/);
  const sim = page.locator(".routing-sim-result").first();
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
  const activePreview = page.locator(".routing-policy").filter({ has: page.getByRole("heading", { name: /fixture-routing-alias/ }) }).locator(".routing-sim");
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
  const shadowMap = page.getByRole("group", { name: "Route map for fixture-shadow" });
  assert.match(await shadowMap.innerText(), /Advisory[\s\S]*Baseline[\s\S]*target-small/i);
  assert.doesNotMatch(await shadowMap.innerText(), /target-judge/);
  const shadow = page.locator(".routing-sim-result").last();
  await page.getByLabel(/Credential class for fixture-shadow simulation/i).selectOption("fixture-class");
  await page.getByLabel(/Tools for fixture-shadow simulation/i).check();
  assert.match(await shadow.innerText(), /Configured shadow default: target-small[\s\S]*Advisory match: route-large → target-large/);
  assert.doesNotMatch(await shadow.innerText(), /alpha-healthy|decision model/);
  await page.getByLabel(/Image for fixture-shadow simulation/i).check();
  assert.match(await shadow.innerText(), /Configured shadow default: target-small[\s\S]*Advisory match indeterminate: text-first → target-large/);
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
  assert.doesNotMatch(details, /private-backend|private-route-id/);
  await page.getByRole("button", { name: "Inspect beta-full route" }).click();
  assert.match(await page.locator("#route-detail").innerText(), /Native backend telemetry[\s\S]*Stale/);
  assert.doesNotMatch(await page.locator("#route-detail").innerText(), /Backend slots\s+12/);
  const diagnosticsPromise = page.waitForEvent("download");
  await page.locator("#download-diagnostics").click();
  const diagnosticsDownload = await diagnosticsPromise;
  assert.equal(diagnosticsDownload.suggestedFilename(), "model-router-safe-diagnostics.json");
  const diagnosticsText = await readFile(await diagnosticsDownload.path(), "utf8");
  const diagnostics = JSON.parse(diagnosticsText);
  assert.equal(diagnostics.routes.length, 6);
  assert.deepEqual(Object.keys(diagnostics).sort(), ["generated_at", "routes", "schema_version", "scope"]);
  assert.deepEqual(Object.keys(diagnostics.routes[0]).sort(), ["capacity", "eligibility", "health", "id", "model_present", "probes"]);
  assert.deepEqual(Object.keys(diagnostics.routes[0].capacity).sort(), ["active", "available", "limit"]);
  assert.deepEqual(Object.keys(diagnostics.routes[0].probes).sort(), ["last_failed", "latest"]);
  assert.deepEqual(diagnostics.routes.map((route) => route.id).sort(), ["Route 1", "Route 2", "Route 3", "Route 4", "Route 5", "Route 6"]);
  const unknown = diagnostics.routes.find((route) => route.eligibility === "unknown" && route.probes.latest);
  assert.equal(unknown.probes.latest.stage, null, "export must omit unrecognized diagnostic labels");
  assert.equal(unknown.probes.latest.outcome, null);
  assert.match(JSON.stringify(diagnostics), /eligible/);
  for (const privateValue of ["alpha-healthy", "healthy-model", "private-backend", "private-route-id", "private-backend-metric", "private-operator-name", "private-alias", "private-policy-digest", "fixture-catalog-alias", operatorKey]) {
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
