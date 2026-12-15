import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const [origin] = process.argv.slice(2);
const fixture = JSON.parse(readFileSync(0, "utf8"));
const playwrightModule = process.env.SOULSTEADS_PLAYWRIGHT_MODULE;
const { chromium } = await import(playwrightModule ? pathToFileURL(playwrightModule).href : "playwright");
const browser = await chromium.launch({ executablePath: process.env.SOULSTEADS_CHROMIUM });

try {
  const context = await browser.newContext({ viewport: { width: 375, height: 800 } });
  const page = await context.newPage();
  const errors = [];
  page.on("pageerror", (error) => errors.push(String(error)));
  await page.goto(`${origin}/dashboard`);
  await page.getByRole("heading", { name: "Create the operator account" }).waitFor();
  await page.getByLabel("One-time setup code").fill(fixture.code);
  await page.getByLabel("Sign-in method").selectOption("password");
  await page.getByLabel("Username").fill(fixture.username);
  await page.getByLabel("Password", { exact: true }).fill(fixture.password);
  await page.getByRole("button", { name: "Create account" }).click();
  await page.getByRole("heading", { name: "Operator session" }).waitFor();
  await page.getByText("Connected", { exact: true }).waitFor();
  assert.equal(await page.getByLabel("Bearer key").isVisible(), false);
  const session = (await context.cookies()).find((cookie) => cookie.name === "soulsteads_router_dashboard");
  assert.ok(session?.httpOnly && session.sameSite === "Strict" && session.path === "/dashboard");
  assert.equal(await page.evaluate(() => document.cookie.includes("soulsteads_router_dashboard")), false);

  const status = `${origin}/dashboard/status`;
  const filter = page.getByLabel("Search routes");
  await filter.fill("local");
  const lastUpdated = await page.locator("#last-updated").textContent();
  await page.route(status, (route) => route.fulfill({ status: 503 }), { times: 1 });
  await page.getByRole("button", { name: "Refresh" }).click();
  await page.getByText(/Showing the last successful snapshot/).waitFor();
  assert.equal(await filter.inputValue(), "local");
  assert.equal(await page.locator("#last-updated").textContent(), lastUpdated);
  await page.getByRole("button", { name: "Retry" }).click();
  await page.getByText("Connected", { exact: true }).waitFor();
  assert.equal(await filter.inputValue(), "local", "Recovered status keeps the route filter");

  await page.route(status, (route) => route.fulfill({ status: 503 }), { times: 1 });
  await page.reload();
  await page.getByText("Could not load router status. Select Retry to try again.", { exact: true }).waitFor();
  assert.equal(await filter.isDisabled(), true, "An initial failure has no snapshot to filter");
  await page.getByRole("button", { name: "Retry" }).click();
  await page.getByText("Connected", { exact: true }).waitFor();
  await page.reload();
  await page.getByText("Connected", { exact: true }).waitFor();
  await page.getByRole("button", { name: "Sign out" }).click();
  await page.getByRole("heading", { name: "Sign in" }).waitFor();
  assert.equal(await page.getByLabel("One-time setup code").isVisible(), false);
  assert.equal((await context.cookies(`${origin}/dashboard`)).length, 0);
  await page.getByLabel("Sign-in method").selectOption("password");
  await page.getByLabel("Username").fill(fixture.username);
  await page.getByLabel("Password", { exact: true }).fill(fixture.password);
  await page.getByRole("button", { name: "Sign in" }).click();
  await page.getByText("Connected", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => Boolean(localStorage.length || sessionStorage.length)), false);
  assert.deepEqual(errors, []);
  console.log("dashboard first-run setup and username/password sign-in passed in Chromium");
} finally {
  await browser.close();
}
