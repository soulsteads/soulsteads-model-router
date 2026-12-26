import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const [origin, phase] = process.argv.slice(2);
const fixture = JSON.parse(readFileSync(0, "utf8"));
const modulePath = process.env.SOULSTEADS_PLAYWRIGHT_MODULE;
const { chromium } = await import(modulePath ? pathToFileURL(modulePath).href : "playwright");
const browser = await chromium.launch({ executablePath: process.env.SOULSTEADS_CHROMIUM });

try {
  const page = await browser.newPage();
  page.setDefaultTimeout(8000);
  const errors = [];
  page.on("pageerror", (error) => errors.push(String(error)));
  await page.goto(`${origin}/dashboard`);
  if (phase === "save") {
    await page.getByLabel("One-time enrollment code").fill(fixture.code);
  }
  await page.getByLabel("Sign-in method").selectOption("password");
  await page.getByLabel("Username").fill(fixture.username);
  await page.getByLabel("Password", { exact: true }).fill(fixture.password);
  await page.getByRole("button", { name: phase === "save" ? "Create account" : "Sign in", exact: true }).click();

  const panel = page.getByRole("region", { name: "Model endpoints" });
  if (phase === "save") {
    await panel.getByText(/Local discovery checks/).waitFor();
    const endpoint = fixture.endpoint;
    await panel.getByLabel("Model alias").fill(endpoint.alias);
    await panel.getByLabel("Server URL").fill(endpoint.base_url);
    await panel.getByRole("button", { name: "Check live models", exact: true }).click();
    await panel.getByText(/live model\(s\) found/).waitFor();
    const liveModel = panel.getByLabel("Live model");
    await liveModel.selectOption(endpoint.model);
    await panel.getByLabel("Server URL").fill(`${endpoint.base_url}/changed`);
    assert.equal(await liveModel.inputValue(), "", "editing the URL invalidates the selected model");
    assert.ok(await panel.getByRole("button", { name: "Save endpoint", exact: true }).isDisabled());
    await panel.getByLabel("Server URL").fill(endpoint.base_url);
    await panel.getByRole("button", { name: "Check live models", exact: true }).click();
    await panel.getByText(/live model\(s\) found/).waitFor();
    await liveModel.selectOption(endpoint.model);
    const discoveryPath = `${origin}/dashboard/setup/endpoints/discover`;
    let releaseProbe, observeProbe, earlySaves = 0;
    const hold = new Promise(resolve => { releaseProbe = resolve; });
    const probeSent = new Promise(resolve => { observeProbe = resolve; });
    const savePath = `${origin}/dashboard/setup/endpoints`;
    await page.route(savePath, route => {
      if (route.request().method() !== "POST") return route.continue();
      earlySaves++;
      return route.fulfill({ status: 409, json: { error: "unexpected save during probe" } });
    });
    await page.route(discoveryPath, async route => {
      if (!route.request().postDataJSON().probe) return route.continue();
      observeProbe();
      await hold;
      await route.fulfill({ json: { healthy: false, live: false, models: [], capabilities: null } });
    });
    await panel.getByLabel("Tested context limit").fill(String(endpoint.context_limit));
    await panel.getByRole("button", { name: "Probe capabilities", exact: true }).click();
    await probeSent;
    try {
      const save = panel.getByRole("button", { name: "Save endpoint", exact: true });
      await save.evaluate(button => button.click());
      assert.ok(await save.isDisabled(), "saving must wait for the in-flight readiness probe");
    } finally {
      releaseProbe();
    }
    await panel.getByText(/No live model to probe/).waitFor();
    assert.equal(earlySaves, 0);
    assert.equal(await liveModel.inputValue(), "", "a failed readiness recheck invalidates the model");
    assert.equal(await panel.getByLabel("Tested context limit").inputValue(), "");
    assert.ok(await panel.getByRole("button", { name: "Save endpoint", exact: true }).isDisabled());
    await page.unroute(discoveryPath);
    await page.unroute(savePath);
    await panel.getByRole("button", { name: "Check live models", exact: true }).click();
    await panel.getByText(/live model\(s\) found/).waitFor();
    await liveModel.selectOption(endpoint.model);
    await panel.getByLabel("Tested context limit").fill(String(endpoint.context_limit));
    const [response] = await Promise.all([
      page.waitForResponse(r => r.url() === `${origin}/dashboard/setup/endpoints` && r.request().method() === "POST"),
      panel.getByRole("button", { name: "Save endpoint", exact: true }).click(),
    ]);
    assert.equal(response.status(), 201);
    assert.deepEqual(response.request().postDataJSON(), { ...endpoint, provider: "local", lanes: 1 });
    await panel.getByText(/^Endpoint saved\. Restart Router/).waitFor();
    await page.reload();
    await panel.getByRole("button", { name: "Remove", exact: true }).waitFor();
  } else {
    assert.equal(phase, "active");
    await page.getByText("Connected", { exact: true }).waitFor();
    await page.getByText(fixture.endpoint.alias, { exact: true }).first().waitFor();
    await panel.getByRole("button", { name: "Remove", exact: true }).waitFor();
  }
  assert.deepEqual(errors, []);
} finally {
  await browser.close();
}
