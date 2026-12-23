import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const [origin] = process.argv.slice(2);
const code = readFileSync(0, "utf8").trim();
const modulePath = process.env.SOULSTEADS_PLAYWRIGHT_MODULE;
const { chromium } = await import(modulePath ? pathToFileURL(modulePath) : "playwright");
const browser = await chromium.launch({ headless: true, executablePath: process.env.SOULSTEADS_CHROMIUM, chromiumSandbox: process.env.SOULSTEADS_CHROMIUM_SANDBOX === "1" });
try {
  const page = await browser.newPage();
  const errors = [];
  page.on("pageerror", () => errors.push("page error"));
  await page.goto(`${origin}/dashboard`);
  const reveal = page.getByLabel("Generated operator key");
  const prepare = async () => {
    assert.equal(await page.locator('#setup-code').evaluate(code => !!(code.compareDocumentPosition(document.querySelector('#operator-method')) & Node.DOCUMENT_POSITION_FOLLOWING)), true);
    await page.getByLabel("One-time enrollment code").fill(code);
    assert.equal(await page.getByLabel("Username", { exact: true }).isVisible(), false);
    await page.getByRole("button", { name: "Complete setup" }).click();
    await reveal.waitFor();
    const key = await reveal.inputValue();
    assert.ok(/^[A-Za-z0-9_-]{43}$/.test(key), "setup returned an unexpected key format");
    return key;
  };
  let registrations = 0;
  const endpoint = `${origin}/dashboard/setup/key`;
  page.on("request", (r) => { if (r.url() === endpoint && r.method() === "POST") registrations++; });
  await prepare();
  assert.equal(registrations, 0, "browser must not register a key before the operator saves it");
  // Closing or refreshing before saving must leave the original setup code usable.
  await page.reload();
  const key = await prepare();
  assert.equal(registrations, 0);
  await page.route(endpoint, async (route) => {
    const data = route.request().postDataJSON();
    assert.deepEqual(Object.keys(data).sort(), ["code", "verifier"]);
    assert.deepEqual(data.verifier, [...createHash("sha256").update(key).digest()]);
    const response = await route.fetch();
    assert.equal(response.status(), 201);
    assert.equal((await response.text()).includes(key), false);
    // Lose the response after the server committed. The already-saved key must work.
    await route.abort();
  });
  const lost = page.waitForEvent("requestfailed", {
    predicate: (r) => r.url() === endpoint && r.method() === "POST", timeout: 5000,
  });
  await page.getByRole("button", { name: "I saved my key" }).click();
  await lost;
  assert.equal(registrations, 1);
  await page.reload();
  await page.getByRole("heading", { name: "Sign in", exact: true }).waitFor();
  assert.equal(await reveal.isVisible(), false);
  await page.getByLabel("Operator key", { exact: true }).fill(key);
  const login = async () => {
    const response = page.waitForResponse((r) => r.url() === `${origin}/dashboard/login/key` && r.request().method() === "POST");
    await page.getByRole("button", { name: "Sign in", exact: true }).click();
    return (await response).status();
  };
  let status = await login();
  if (status === 429) {
    await page.waitForTimeout(500);
    status = await login();
  }
  assert.equal(status, 204, "browser key login failed");
  await page.getByRole("button", { name: "Sign out" }).waitFor();
  assert.equal(await page.evaluate(async () => (await fetch('/dashboard/status')).status), 200);
  await page.getByRole("button", { name: "Sign out", exact: true }).click();
  await page.getByRole("heading", { name: "Sign in", exact: true }).waitFor();
  assert.equal(await page.getByLabel("One-time enrollment code").isVisible(), false);
  assert.equal(await page.evaluate(async () => (await fetch('/dashboard/status')).status), 401);
  await page.getByLabel("Operator key", { exact: true }).fill(key);
  await page.waitForTimeout(500);
  status = await login();
  if (status === 429) {
    await page.waitForTimeout(500);
    status = await login();
  }
  assert.equal(status, 204);
  await page.getByRole("button", { name: "Sign out" }).waitFor();
  assert.equal(errors.length, 0);
  process.stdout.write(key);
} finally {
  await browser.close();
}
