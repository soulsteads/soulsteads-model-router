import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';

const playwrightModule = process.env.SOULSTEADS_PLAYWRIGHT_MODULE;
const { chromium } = await import(playwrightModule ? pathToFileURL(playwrightModule).href : 'playwright');
const base = 'https://router-layout.test';
const assets = new Map([
  ['/dashboard', ['dashboard-login.html', 'text/html; charset=utf-8']],
  ['/assets/dashboard.css', ['dashboard.css', 'text/css; charset=utf-8']],
  ['/assets/dashboard-login.js', ['dashboard-login.js', 'application/javascript; charset=utf-8']],
]);
const csp = "default-src 'none'; base-uri 'none'; connect-src 'self'; form-action 'none'; frame-ancestors 'none'; img-src 'self'; object-src 'none'; script-src 'self'; style-src 'self'";
const browser = await chromium.launch({ executablePath: process.env.SOULSTEADS_CHROMIUM, headless: true });
const warning = 'JavaScript is required to sign in.';
async function serveAsset(route) {
  const asset = assets.get(new URL(route.request().url()).pathname);
  if (!asset) return route.fulfill({status:404});
  const [file, contentType] = asset;
  const body = await readFile(new URL(`../assets/${file}`, import.meta.url), 'utf8');
  return route.fulfill({body, contentType, headers:{'content-security-policy':csp}});
}
try {
  const noScript = await browser.newContext({ javaScriptEnabled: false });
  await noScript.route(`${base}/**`, serveAsset);
  const noScriptPage = await noScript.newPage();
  await noScriptPage.goto(`${base}/dashboard`);
  assert.ok(await noScriptPage.getByText(warning, {exact:true}).isVisible(), 'Show guidance with JavaScript disabled');
  assert.ok(await noScriptPage.locator('#operator-submit').isDisabled(), 'The form stays inert without JavaScript');
  await noScript.close();

  const context = await browser.newContext();
  await context.route(`${base}/**`, serveAsset);
  for (const width of [2525, 390]) {
    const page = await context.newPage();
    await page.setViewportSize({width,height:900});
    let releaseOptions;
    const optionsGate = new Promise(resolve => { releaseOptions = resolve; });
    await page.route(`${base}/dashboard/auth-options`, async route => {
      await optionsGate;
      return route.fulfill({json:{key:true,password:true}});
    });
    try {
      await page.goto(`${base}/dashboard`);
      assert.ok(await page.locator('#operator-submit').isDisabled(), 'Sign-in options are still pending');
      assert.equal(await page.getByText(warning, {exact:true}).isVisible(), false, 'Do not warn when JavaScript is enabled');
    } finally {
      releaseOptions();
    }
    await page.locator('#operator-fields:enabled').waitFor();
    const card = await page.locator('.operator-card').boundingBox();
    const centered = Math.abs(card.x + card.width / 2 - width / 2) <= 2;
    const notice = await page.locator('#operator-notice').textContent();
    console.log(`${width}px: card width ${Math.round(card.width)}, centered: ${centered}, notice: ${JSON.stringify(notice)}`);
    assert.ok(centered && card.width >= 280 && card.width <= width, 'Sign-in card is centered and usable');
    assert.equal(notice.trim(), '', 'No initialization warning remains after sign-in is ready');
    await page.getByLabel('Sign-in method').selectOption('password');
    assert.ok(await page.getByLabel('Password', {exact:true}).isVisible(), 'Password sign-in remains available');
    await page.close();
  }
} finally {
  await browser.close();
}
