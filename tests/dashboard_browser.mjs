import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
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

  const page = await context.newPage();
  const pageErrors = [];
  page.on("pageerror", (error) => pageErrors.push(error.message));
  page.on("request", (request) => seen.push({ url: new URL(request.url()), method: request.method() }));
  await page.setViewportSize({ width: 320, height: 800 });
  await page.goto(`${base}/dashboard`, { waitUntil: "networkidle" });
  const icon = page.locator('link[rel="icon"]');
  assert.equal(await icon.getAttribute("href"), "/favicon.svg");
  assert.equal(await icon.evaluate(async (link) => {
    const image = new Image();
    image.src = link.href;
    await image.decode();
    return image.naturalWidth === 32 && image.naturalHeight === 32;
  }), true, "dashboard favicon must decode at 32 × 32");
  assert(!seen.some(({ url }) => url.pathname === "/status"), "dashboard requested status before form submission");
  assert.equal(await page.locator("#operator-key").getAttribute("type"), "password");
  assert.equal(await page.locator("#connect-button").isEnabled(), true);

  await page.locator("#operator-key").fill(operatorKey);
  await page.locator("#connect-button").click();
  await assertStatus(page, "Connected");
  assert.match(await page.locator("#routes").innerText(), /local/);
  assert.match(await page.locator("#routes").innerText(), /Attempts, lifetime/);
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, "mobile page overflows");
  await page.locator("#route-filter").fill("no-matching-fixture");
  assert.match(await page.locator("#routes").innerText(), /No routes match/);
  await page.locator("#route-filter").clear();
  assert.match(await page.locator("#routes").innerText(), /local/);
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
