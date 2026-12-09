import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const [origin] = process.argv.slice(2);
const code = readFileSync(0, "utf8").trim();
const modulePath = process.env.SOULSTEADS_PLAYWRIGHT_MODULE;
const { chromium } = await import(modulePath ? pathToFileURL(modulePath) : "playwright");
const browser = await chromium.launch({ headless: true });
try {
  const page = await browser.newPage();
  const errors = [];
  page.on("pageerror", () => errors.push("page error"));
  await page.goto(`${origin}/dashboard`);
  await page.getByLabel("One-time setup code").fill(code);
  assert.equal(await page.getByLabel("Username", { exact: true }).isVisible(), false);
  await page.getByRole("button", { name: "Complete setup" }).click();
  const reveal = page.getByLabel("Generated operator key");
  await reveal.waitFor();
  const key = await reveal.inputValue();
  assert.ok(/^[A-Za-z0-9_-]{43}$/.test(key), "setup returned an unexpected key format");
  await page.getByRole("button", { name: "I saved my key" }).click();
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
    await page.waitForTimeout(500); // Setup and login share the same attempt limit.
    status = await login();
  }
  assert.equal(status, 204, "browser key login failed");
  await page.getByRole("button", { name: "Sign out" }).waitFor();
  assert.equal(await page.evaluate(async () => (await fetch('/dashboard/status')).status), 200);
  assert.equal(errors.length, 0);
  process.stdout.write(key);
} finally {
  await browser.close();
}
