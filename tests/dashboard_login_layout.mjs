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
const browser = await chromium.launch({ headless: true, executablePath: process.env.SOULSTEADS_CHROMIUM });
const authOptions = `${base}/dashboard/auth-options`;
const fallback = 'JavaScript is required to sign in.';
const startupHelp = 'If sign-in does not load, try reloading this page.';

async function newFixtureContext(options) {
  const context = await browser.newContext(options);
  await context.route(`${base}/**`, async route => {
    const asset = assets.get(new URL(route.request().url()).pathname);
    if (!asset) return route.fulfill({ status: 404 });
    const [file, contentType] = asset;
    const body = await readFile(new URL(`../assets/${file}`, import.meta.url), 'utf8');
    return route.fulfill({ body, contentType, headers: { 'content-security-policy': csp } });
  });
  return context;
}

async function openPendingSignIn(page) {
  // Hold the response so initialization cannot clear a warning before the check.
  let respond;
  const heldOptions = new Promise(resolve => { respond = resolve; });
  await page.route(authOptions, respond, { times: 1 });
  const [optionsRoute] = await Promise.all([
    heldOptions,
    page.waitForRequest(authOptions, { timeout: 5_000 }),
    page.goto(`${base}/dashboard`),
  ]);
  return optionsRoute;
}

try {
  const context = await newFixtureContext();
  for (const width of [2525, 390]) {
    const page = await context.newPage();
    await page.setViewportSize({ width, height: 900 });
    const optionsRoute = await openPendingSignIn(page);
    const warning = page.getByText(fallback, { exact: true });
    assert.equal(await page.locator('#operator-submit').isDisabled(), true, 'Sign-in is still initializing');
    assert.equal(await warning.isVisible(), false, 'No JavaScript warning while sign-in options load');
    assert.equal(await page.getByText(startupHelp, { exact: true }).isVisible(), false,
      'Startup guidance is cleared as soon as the script runs');
    await optionsRoute.fulfill({ json: { key: true, password: true } });
    await page.locator('#operator-fields:enabled').waitFor();
    assert.equal(await warning.isVisible(), false, 'No JavaScript warning when sign-in is ready');

    const card = await page.locator('.operator-card').boundingBox();
    assert.ok(card, 'Sign-in card is visible');
    const centered = Math.abs(card.x + card.width / 2 - width / 2) <= 2;
    console.log(`${width}px: card width ${Math.round(card.width)}, centered: ${centered}`);
    assert.ok(centered && card.width >= 280 && card.width <= width, 'Sign-in card is centered and usable');
    await page.getByLabel('Sign-in method').selectOption('password');
    assert.ok(await page.getByLabel('Password', { exact: true }).isVisible(), 'Password sign-in remains available');
    await page.close();
  }

  const failed = await context.newPage();
  const failedOptions = await openPendingSignIn(failed);
  const cdp = await context.newCDPSession(failed);
  const { root } = await cdp.send('DOM.getDocument');
  const { nodeId } = await cdp.send('DOM.querySelector', { nodeId: root.nodeId, selector: '#operator-notice' });
  const { nodes } = await cdp.send('Accessibility.getPartialAXTree', { nodeId, fetchRelatives: false });
  assert.ok(nodes.some(node => !node.ignored && node.role?.value === 'status'),
    'The empty sign-in status is exposed to assistive technology before an error');
  await cdp.detach();
  await failedOptions.fulfill({ status: 503 });
  await failed.getByRole('status').getByText('Could not load the sign-in options. Reload to try again.',
    { exact: true }).waitFor();
  assert.equal(await failed.locator('#operator-submit').isDisabled(), true);
  await failed.close();

  const blocked = await context.newPage();
  await blocked.route(`${base}/assets/dashboard-login.js`, route => route.abort());
  await blocked.goto(`${base}/dashboard`);
  assert.equal(await blocked.getByText(startupHelp, { exact: true }).isVisible(), true,
    'Show recovery guidance if the login script fails to load');
  assert.equal(await blocked.getByText(fallback, { exact: true }).isVisible(), false);
  assert.equal(await blocked.locator('#operator-submit').isDisabled(), true);
  await blocked.close();

  const noScript = await newFixtureContext({ javaScriptEnabled: false });
  const page = await noScript.newPage();
  await page.goto(`${base}/dashboard`);
  assert.equal(await page.getByText(fallback, { exact: true }).isVisible(), true,
    'The JavaScript warning is visible when scripting is disabled');
  assert.equal(await page.getByText(startupHelp, { exact: true }).isVisible(), false);
  assert.equal(await page.locator('#operator-submit').isDisabled(), true);
  console.log('JavaScript fallback visibility checks passed');
} finally {
  await browser.close();
}
