import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const [origin, phase] = process.argv.slice(2);
const fixture = JSON.parse(readFileSync(0, "utf8"));
const modulePath = process.env.SOULSTEADS_PLAYWRIGHT_MODULE;
const { chromium } = await import(modulePath ? pathToFileURL(modulePath).href : "playwright");
const browser = await chromium.launch({ executablePath: process.env.SOULSTEADS_CHROMIUM });
const path = `${origin}/dashboard/setup/endpoints`;
const discovery = `${path}/discover`;
const endpoint = fixture.endpoint;

try {
  const page = await browser.newPage({ viewport: { width: 390, height: 740 } });
  page.setDefaultTimeout(7000);
  const errors = [];
  page.on("pageerror", error => errors.push(String(error)));
  await page.goto(`${origin}/dashboard`);
  if (phase === "save") await page.getByLabel("One-time enrollment code").fill(fixture.code);
  await page.getByLabel("Sign-in method").selectOption("password");
  await page.getByLabel("Username").fill(fixture.username);
  await page.getByLabel("Password", { exact: true }).fill(fixture.password);
  await page.getByRole("button", { name: phase === "save" ? "Create account" : "Sign in", exact: true }).click();

  const panel = page.getByRole("region", { name: "Model endpoints" });
  const button = name => panel.getByRole("button", { name, exact: true });
  const model = panel.getByRole("combobox", { name: "Live model", exact: true });
  const provider = panel.getByRole("combobox", { name: "Provider", exact: true });
  const url = panel.getByLabel("Server URL"), context = panel.getByLabel("Context limit (tokens)");
  const status = panel.locator("#first-endpoint-status");
  const checkStatus = panel.locator("#first-endpoint-discovery-status");
  const remove = button(`Remove ${endpoint.alias}`);
  if (phase === "save") {
    await panel.getByText(/Local discovery checks/).waitFor();
    const link = page.getByRole("navigation", { name: "Dashboard sections" }).getByRole("link", { name: "Model endpoints", exact: true });
    assert.equal(await link.count(), 1, "endpoint setup needs a sidebar destination");
    await link.click();
    await page.waitForFunction(() => location.hash === "#first-endpoint-heading"
      && document.querySelector('#operator-nav [aria-current="location"]')?.hash === location.hash);
    assert.equal(await link.getAttribute("aria-current"), "location");
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 390);

    await button("Check live models").click();
    await page.waitForFunction(() => document.activeElement?.id === "first-endpoint-url");
    await url.fill(endpoint.base_url);
    await provider.selectOption("openai");
    await panel.getByLabel("OpenAI API key").fill("fixture-only-not-an-api-key");
    await provider.selectOption("local");
    assert.equal(await url.inputValue(), endpoint.base_url, "keep the local URL when switching provider and back");
    assert.equal(await panel.locator("#first-endpoint-api-key").inputValue(), "", "clear the cloud key when switching away");
    await panel.getByText(/local aliases.*non-streaming text chat/i).waitFor();

    const second = "z-other-fixture";
    await page.route(discovery, route => route.fulfill({ json: { live: true, healthy: true,
      models: [{ id: endpoint.model, context_limit: endpoint.context_limit }, { id: second }] } }));
    await button("Check live models").click();
    await model.locator(`option[value="${second}"]`).waitFor({ state: "attached" });
    assert.equal(await model.inputValue(), "", "multiple models require an explicit choice");
    assert.ok(await button("Save endpoint").isDisabled());
    await model.selectOption(second);
    assert.equal(await context.inputValue(), "");
    await model.selectOption(endpoint.model);
    assert.equal(await context.inputValue(), String(endpoint.context_limit));
    await page.unroute(discovery);
    await url.fill(`${endpoint.base_url}/changed`);
    assert.equal(await panel.locator("#first-endpoint-model").inputValue(), "", "editing the URL invalidates the selection");
    assert.ok(await button("Save endpoint").isHidden());
    await url.fill(endpoint.base_url);
    const discover = async () => {
      await button("Check live models").click();
      await checkStatus.getByText(/1 live model found/).waitFor();
      await model.selectOption(endpoint.model);
      await context.fill(String(endpoint.context_limit));
    };
    await discover();

    let releaseProbe, observeProbe;
    const holdProbe = new Promise(resolve => { releaseProbe = resolve; });
    const probeSent = new Promise(resolve => { observeProbe = resolve; });
    await page.route(discovery, async route => {
      observeProbe();
      await holdProbe;
      await route.fulfill({ json: { healthy: false, live: false, models: [], capabilities: null } });
    });
    await button("Probe capabilities").click();
    await probeSent;
    try {
      assert.ok(await button("Save endpoint").isDisabled());
      assert.ok(await button("Check live models").isDisabled());
    } finally { releaseProbe(); }
    await checkStatus.getByText(/No live model to probe/).waitFor();
    assert.equal(await panel.locator("#first-endpoint-model").inputValue(), "");
    assert.equal(await context.inputValue(), "");
    await page.unroute(discovery);
    await discover();
    await panel.getByLabel("Model alias").fill(endpoint.alias);

    // Drop only the save acknowledgement, after the real config write.
    let written, posts = 0;
    await page.route(path, async route => {
      if (route.request().method() !== "POST") return route.continue();
      posts++;
      assert.deepEqual(route.request().postDataJSON(), { ...endpoint, provider: "local", lanes: 1 });
      assert.ok(await url.isDisabled(), "edit controls must be locked during save");
      written = (await route.fetch()).status();
      await route.abort();
    });
    await button("Save endpoint").click();
    await status.getByText(/Could not confirm the save.*latest read shows.*listed/i).waitFor();
    assert.equal(written, 201);
    assert.equal(posts, 1);
    await page.unroute(path);
    await page.reload();
    await panel.getByText(/restart required/i).waitFor();

    let deletes = 0;
    await page.route(path, route => {
      if (route.request().method() !== "DELETE") return route.continue();
      deletes++;
      return route.abort(); // write never reaches the server
    });
    page.once("dialog", dialog => dialog.dismiss());
    await remove.click();
    assert.equal(deletes, 0);
    page.once("dialog", dialog => dialog.accept());
    await remove.click();
    await status.getByText(/still saved/i).waitFor();
    assert.equal(deletes, 1);
    assert.ok(await remove.isDisabled());
    await button("Refresh endpoints").click();
    await page.waitForFunction(() => !document.querySelector("#first-endpoint-list button")?.disabled);
    assert.ok(await remove.isEnabled());
    await page.unroute(path);
  } else {
    assert.equal(phase, "active");
    await page.getByText("Connected", { exact: true }).waitFor();
    await page.getByText(endpoint.alias, { exact: true }).first().waitFor();
    await remove.waitFor();
    await panel.getByText(/match the running configuration/i).waitFor();
    assert.equal(await panel.getByText(/restart required/i).count(), 0);
    const search = page.getByRole("searchbox", { name: "Search recent events" });
    const telemetry = page.getByRole("region", { name: "Live request telemetry" });
    await search.fill("no-such-request-fixture");
    await telemetry.getByText(/No events .* match your search/).waitFor();
    await search.fill(fixture.request_id);
    const events = telemetry.getByRole("listitem");
    await events.filter({ hasText: "terminal" }).waitFor();
    assert.ok(await events.count() > 1);
    for (const event of await events.all()) assert.equal(await event.locator("code").innerText(), fixture.request_id);

    let releasePoll, observePoll, reads = 0;
    const holdPoll = new Promise(resolve => { releasePoll = resolve; });
    const firstPoll = new Promise(resolve => { observePoll = resolve; });
    await page.route(`${origin}/dashboard/status`, async route => {
      reads++;
      observePoll();
      await holdPoll;
      await route.continue();
    });
    await firstPoll;
    try {
      await page.waitForTimeout(5200); // cross a second real poll tick
      assert.equal(reads, 1, "a read still in flight must not be replaced by another poll");
      assert.equal(await page.getByText("Connected", { exact: true }).count(), 1, "background reads must not flash Loading");
    } finally {
      releasePoll();
      await page.unrouteAll({ behavior: "wait" });
    }
  }
  assert.deepEqual(errors, []);
} finally {
  await browser.close();
}
